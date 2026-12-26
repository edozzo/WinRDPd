//! The network process of the service: the RDP server without any access to the desktop.
//!
//! It runs with few rights, because it reads bytes from strangers. The service decides who may log
//! in, and gives access to the desktop only afterwards. Images come from the console
//! helper and input goes there. The helper changes with the console session, clients stay.

#![allow(unsafe_code, reason = "handles arrive as numbers from the service")]

use std::error::Error;
use std::fs::File;
use std::io;
use std::net::SocketAddr;
use std::os::windows::io::{FromRawHandle as _, RawHandle};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc as sync_mpsc};
use std::thread;
use std::time::Instant;

use ironrdp_server::Credentials;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::capture::Update;
use crate::input::{Action, Control, Held};
use crate::ipc::{
    self, ACTIONS_PER_MESSAGE, FromConsole, FromNetwork, FromSession, ToConsole, ToNetwork,
    ToSession,
};
use crate::log::{log, set_sink};
use crate::server::{self, Accounts, Clipboard, Identity, Login, Screen, Sound};
use crate::viewing::{Request, Viewing};

/// Used until the first helper reports the real size. A later image corrects it.
const FALLBACK_SIZE: (u32, u32) = (1024, 768);

pub fn run(address: SocketAddr) -> Result<(), Box<dyn Error>> {
    let (mut input, output) = crate::standard_pipes()?;
    let output = Arc::new(Mutex::new(output));
    set_sink({
        let output = Arc::clone(&output);
        move |message| {
            // Without the service this process is about to end.
            let _ = tell_service(&output, &FromNetwork::Log(ipc::shortened(message)));
        }
    });
    let ToNetwork::Settings {
        certificate,
        key,
        with_nla,
    } = ipc::receive(&mut input)?
    else {
        return Err("the service sent no settings".into());
    };

    let console = Console::default();
    let session = Session::default();
    let clipboard = Clipboard::new({
        let session = session.clone();
        move |message| session.tell(&ToSession::Share(message))
    });
    let sound = Sound::new({
        let session = session.clone();
        move |on| {
            session.tell(&ToSession::Listen(on));
        }
    });
    let (answer, answers) = mpsc::channel(1);
    thread::spawn({
        let console = console.clone();
        let (clipboard, sound) = (clipboard.clone(), sound.clone());
        move || {
            loop {
                match ipc::receive(&mut input) {
                    Ok(ToNetwork::Console { read, write }) => {
                        // SAFETY: the service duplicated both handles into this process for this message
                        // only, so each gets its single owner here.
                        let (read, write) = unsafe { (adopt(read), adopt(write)) };
                        console.attach(read, write);
                    }
                    Ok(ToNetwork::Session { read, write }) => {
                        // SAFETY: as above.
                        let (read, write) = unsafe { (adopt(read), adopt(write)) };
                        session.attach(read, write, &clipboard, &sound);
                    }
                    Ok(ToNetwork::Answer { login, admitted }) => {
                        if admitted {
                            console.state().closed = false;
                        }
                        // Fails only when the server is ending.
                        let _ = answer.blocking_send((login, admitted));
                    }
                    Ok(ToNetwork::End) => {
                        console.close();
                        session.close();
                    }
                    // An error means that the service ended.
                    Ok(ToNetwork::Settings { .. }) | Err(_) => break,
                }
            }
            std::process::exit(0);
        }
    });

    let (requests, incoming) = sync_mpsc::channel();
    thread::spawn(move || admit(&incoming));
    let screen = Screen {
        size: {
            let console = console.clone();
            move || Ok(console.state().size.unwrap_or(FALLBACK_SIZE))
        },
        capture: {
            let console = console.clone();
            move || console.capture()
        },
        resize: {
            let console = console.clone();
            Some(Arc::new(move |width, height| console.fit(width, height)))
        },
        clipboard: Some(clipboard),
        sound: Some(sound),
    };
    let accounts = ServiceAccounts {
        output: Arc::clone(&output),
        answers: AsyncMutex::new((0, answers)),
    };
    let mut attention = SecureAttention::default();
    let control = Control::new(move |actions| {
        if attention.pressed(actions) {
            // As above.
            let _ = tell_service(&output, &FromNetwork::SecureAttention);
        }
        for actions in actions.chunks(ACTIONS_PER_MESSAGE) {
            console.tell(&ToConsole::Input(actions.to_vec()));
        }
    });
    let identity = Identity { certificate, key };
    let accounts = Arc::new(accounts);
    let login = if with_nla {
        Login::Windows(accounts)
    } else {
        Login::Form(accounts)
    };
    Ok(server::run_with(
        address, login, identity, requests, screen, control,
    )?)
}

/// Asks the service, because this process has no right to look into accounts.
struct ServiceAccounts {
    output: Arc<Mutex<File>>,
    /// The number of the last login, and the answers of the service.
    answers: AsyncMutex<(u32, mpsc::Receiver<(u32, bool)>)>,
}

#[async_trait::async_trait]
impl Accounts for ServiceAccounts {
    async fn admit(&self, credentials: &Credentials) -> bool {
        let mut state = self.answers.lock().await;
        let (last, answers) = &mut *state;
        *last = last.wrapping_add(1);
        let asked = tell_service(
            &self.output,
            &FromNetwork::LogIn {
                login: *last,
                username: credentials.username.clone(),
                domain: credentials.domain.clone().unwrap_or_default(),
                password: credentials.password.clone(),
            },
        );
        // Nobody answers what was never sent, for example because the password is too long.
        if asked.is_err() {
            return false;
        }
        // An earlier login may have been given up before its answer came.
        while let Some((login, admitted)) = answers.recv().await {
            if login == *last {
                return admitted;
            }
        }
        false
    }

    fn left(&self) {
        // Without the service this process is about to end.
        let _ = tell_service(&self.output, &FromNetwork::Left);
    }
}

/// # Safety
///
/// The number must be an open file handle that nothing else owns.
unsafe fn adopt(handle: u64) -> File {
    // SAFETY: the caller guarantees it.
    unsafe { File::from_raw_handle(handle as usize as RawHandle) }
}

fn tell_service(output: &Mutex<File>, message: &FromNetwork) -> io::Result<()> {
    let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
    ipc::send(&mut *output, message)
}

/// Admits everybody who logged in. Unlike the program that a user starts, the service must work
/// while nobody is there to be asked.
fn admit(incoming: &sync_mpsc::Receiver<Request>) {
    let mut viewing = Viewing::new();
    while let Ok(request) = incoming.recv() {
        viewing.start(request, Instant::now());
    }
}

/// The current console helper. Clones share it.
#[derive(Clone, Default)]
struct Console(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
    size: Option<(u32, u32)>,
    /// The size of the current client, which every new helper must learn.
    wanted: Option<(u32, u32)>,
    input: Option<File>,
    /// Where updates go while a client watches.
    viewer: Option<mpsc::Sender<Update>>,
    /// Set until the next login, so that a client cannot start late.
    closed: bool,
}

impl Console {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn attach(&self, mut images: File, input: File) {
        let mut state = self.state();
        state.input = Some(input);
        if let Some((width, height)) = state.wanted {
            state.tell(&ToConsole::Fit(width, height));
        }
        if state
            .viewer
            .as_ref()
            .is_some_and(|viewer| !viewer.is_closed())
        {
            state.tell(&ToConsole::Capture(true));
        }
        drop(state);
        let console = self.clone();
        // Ends with its helper.
        thread::spawn(move || {
            while let Ok(message) = ipc::receive(&mut images) {
                match message {
                    FromConsole::Size(width, height) => {
                        console.state().size = Some((width, height))
                    }
                    FromConsole::Image(frame) => console.show(Update::Image(frame)),
                    FromConsole::Pointer(pointer) => console.show(Update::Pointer(pointer)),
                }
            }
        });
    }

    /// Waits while the viewer is busy, which slows down the helper instead of filling memory.
    fn show(&self, update: Update) {
        // Not in the condition below, which would hold the lock while waiting.
        let viewer = self.state().viewer.clone();
        if let Some(viewer) = viewer
            && viewer.blocking_send(update).is_ok()
        {
            return;
        }
        let mut state = self.state();
        // A new viewer may have arrived in the meantime.
        if state.viewer.as_ref().is_none_or(mpsc::Sender::is_closed) {
            state.viewer = None;
            state.tell(&ToConsole::Capture(false));
        }
    }

    fn fit(&self, width: u32, height: u32) {
        let mut state = self.state();
        state.wanted = Some((width, height));
        state.tell(&ToConsole::Fit(width, height));
    }

    fn capture(&self) -> mpsc::Receiver<Update> {
        let (viewer, frames) = mpsc::channel(1);
        let mut state = self.state();
        if state.closed {
            // Without a sender the session ends.
            return frames;
        }
        state.viewer = Some(viewer);
        state.tell(&ToConsole::Capture(true));
        frames
    }

    /// Ends the session of the client.
    fn close(&self) {
        let mut state = self.state();
        state.viewer = None;
        state.input = None;
        state.closed = true;
    }

    fn tell(&self, message: &ToConsole) {
        self.state().tell(message);
    }
}

impl State {
    fn tell(&mut self, message: &ToConsole) {
        if let Some(input) = &mut self.input
            && ipc::send(input, message).is_err()
        {
            // The helper ended, and the service is about to send another one.
            self.input = None;
        }
    }
}

/// The current process of the user. Clones share it.
#[derive(Clone, Default)]
struct Session(Arc<Mutex<Pipe>>);

#[derive(Default)]
struct Pipe {
    input: Option<File>,
    /// Counts the processes, so that the end of an old one does not affect the next.
    number: u32,
}

impl Session {
    fn pipe(&self) -> MutexGuard<'_, Pipe> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn attach(&self, mut messages: File, input: File, clipboard: &Clipboard, sound: &Sound) {
        let mut pipe = self.pipe();
        pipe.input = Some(input);
        pipe.number = pipe.number.wrapping_add(1);
        let number = pipe.number;
        drop(pipe);
        // What the client still expects from the process before.
        clipboard.desktop_ended();
        // Ends with its process. Must read before anything is sent below: the process sends its
        // own clipboard first, and both sides would wait forever if neither read.
        thread::spawn({
            let (session, clipboard, sound) = (self.clone(), clipboard.clone(), sound.clone());
            move || {
                while let Ok(message) = ipc::receive(&mut messages) {
                    match message {
                        FromSession::Share(message) => clipboard.receive(message),
                        FromSession::Sound(samples) => sound.receive(samples),
                        FromSession::Log(line) => log(&format!("session: {line}")),
                    }
                }
                let mut pipe = session.pipe();
                if pipe.number == number {
                    pipe.input = None;
                    drop(pipe);
                    clipboard.desktop_ended();
                }
            }
        });
        clipboard.desktop_started();
        sound.desktop_started();
    }

    /// Returns whether there is a process that gets the message.
    fn tell(&self, message: &ToSession) -> bool {
        self.pipe()
            .input
            .as_mut()
            .is_some_and(|input| ipc::send(input, message).is_ok())
    }

    fn close(&self) {
        self.pipe().input = None;
    }
}

/// Recognizes Ctrl+Alt+Del, which Windows accepts from no program but a service.
#[derive(Default)]
struct SecureAttention {
    control: bool,
    alt: bool,
}

impl SecureAttention {
    fn pressed(&mut self, actions: &[Action]) -> bool {
        let mut pressed = false;
        for action in actions {
            let (held, down) = match action {
                Action::Down(held) => (held, true),
                Action::Up(held) => (held, false),
                _ => continue,
            };
            // Either side of the keyboard counts, and so does the numeric keypad.
            match held {
                Held::Key { code: 0x1D, .. } => self.control = down,
                Held::Key { code: 0x38, .. } => self.alt = down,
                Held::Key { code: 0x53, .. } => pressed |= down && self.control && self.alt,
                _ => {}
            }
        }
        pressed
    }
}

#[cfg(test)]
mod tests {
    use std::io::pipe;
    use std::os::windows::io::OwnedHandle;

    use super::*;
    use crate::capture::Frame;
    use crate::share::Share;

    fn color(updates: &mut mpsc::Receiver<Update>) -> Vec<u8> {
        match updates.blocking_recv() {
            Some(Update::Image(frame)) => frame.pixels,
            _ => panic!("no image"),
        }
    }

    fn key(code: u8) -> Held {
        Held::Key {
            code,
            extended: false,
        }
    }

    #[test]
    fn only_the_complete_sequence_calls_for_attention() {
        let mut attention = SecureAttention::default();
        let (control, alt, delete) = (key(0x1D), key(0x38), key(0x53));
        assert!(!attention.pressed(&[Action::Down(delete), Action::Up(delete)]));
        assert!(!attention.pressed(&[Action::Down(control), Action::Down(delete)]));
        assert!(attention.pressed(&[Action::Down(alt), Action::Down(delete)]));
        assert!(!attention.pressed(&[Action::Up(delete), Action::Up(alt)]));
        assert!(!attention.pressed(&[Action::Down(delete)]));
    }

    /// The far ends of the pipes, as a helper sees them.
    fn helper(console: &Console) -> (File, File) {
        let (images, helper_output) = pipe().unwrap();
        let (helper_input, input) = pipe().unwrap();
        console.attach(
            OwnedHandle::from(images).into(),
            OwnedHandle::from(input).into(),
        );
        (
            OwnedHandle::from(helper_input).into(),
            OwnedHandle::from(helper_output).into(),
        )
    }

    fn image(value: u8) -> FromConsole {
        FromConsole::Image(Frame {
            width: 1,
            height: 1,
            pixels: vec![value; 4],
        })
    }

    #[test]
    fn viewer_stays_when_the_helper_changes_and_leaving_stops_the_capture() {
        let console = Console::default();
        let (mut input, mut output) = helper(&console);
        let mut frames = console.capture();
        assert_eq!(
            ipc::receive::<ToConsole>(&mut input).unwrap(),
            ToConsole::Capture(true)
        );
        ipc::send(&mut output, &image(1)).unwrap();
        assert_eq!(color(&mut frames), [1; 4]);

        drop((input, output));
        let (mut input, mut output) = helper(&console);
        assert_eq!(
            ipc::receive::<ToConsole>(&mut input).unwrap(),
            ToConsole::Capture(true)
        );
        ipc::send(&mut output, &image(2)).unwrap();
        assert_eq!(color(&mut frames), [2; 4]);

        drop(frames);
        ipc::send(&mut output, &image(3)).unwrap();
        assert_eq!(
            ipc::receive::<ToConsole>(&mut input).unwrap(),
            ToConsole::Capture(false)
        );
    }

    #[test]
    fn every_helper_learns_the_size_of_the_client() {
        let console = Console::default();
        console.fit(800, 600);
        for size in [(800, 600), (1024, 768)] {
            let (mut input, _output) = helper(&console);
            let expected = ToConsole::Fit(size.0, size.1);
            assert_eq!(ipc::receive::<ToConsole>(&mut input).unwrap(), expected);
            console.fit(1024, 768);
            let expected = ToConsole::Fit(1024, 768);
            assert_eq!(ipc::receive::<ToConsole>(&mut input).unwrap(), expected);
        }
    }

    #[test]
    fn both_sides_can_start_with_long_lists_of_files() {
        // Far more than a pipe holds.
        let long_list = || Share::Files {
            list: 1,
            files: vec![
                crate::share::File {
                    path: "a".repeat(200),
                    kind: crate::share::Kind::Directory,
                    modified: 0,
                };
                1000
            ],
        };
        let session = Session::default();
        let clipboard = Clipboard::new({
            let session = session.clone();
            move |message| session.tell(&ToSession::Share(message))
        });
        clipboard.copy_for_test(long_list());
        let (messages, output) = pipe().unwrap();
        let (orders, input) = pipe().unwrap();
        let (done, finished) = sync_mpsc::channel();
        thread::spawn(move || {
            let mut output = File::from(OwnedHandle::from(output));
            let mut orders = File::from(OwnedHandle::from(orders));
            ipc::send(&mut output, &FromSession::Share(long_list())).unwrap();
            let _ = done.send(ipc::receive::<ToSession>(&mut orders).unwrap());
        });
        thread::spawn(move || {
            session.attach(
                OwnedHandle::from(messages).into(),
                OwnedHandle::from(input).into(),
                &clipboard,
                &Sound::new(|_| {}),
            );
        });
        let received = finished.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(received, Ok(ToSession::Share(long_list())));
    }

    #[tokio::test]
    async fn credentials_that_are_too_long_are_refused_at_once() {
        let (_service, output) = pipe().unwrap();
        // Stays open, so only the refusal to send can end the wait.
        let (_answer, answers) = mpsc::channel(1);
        let accounts = ServiceAccounts {
            output: Arc::new(Mutex::new(OwnedHandle::from(output).into())),
            answers: AsyncMutex::new((0, answers)),
        };
        let credentials = Credentials {
            username: "user".to_owned(),
            password: "p".repeat(10_000),
            domain: None,
        };
        let answer = accounts.admit(&credentials);
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), answer).await;
        assert_eq!(answer, Ok(false));
    }

    #[test]
    fn closing_ends_the_session_and_refuses_a_late_start() {
        let console = Console::default();
        let (mut input, _output) = helper(&console);
        let mut frames = console.capture();
        assert!(ipc::receive::<ToConsole>(&mut input).is_ok());
        console.close();
        assert!(frames.blocking_recv().is_none());
        assert!(console.capture().blocking_recv().is_none());
        // The helper is told nothing more.
        assert!(ipc::receive::<ToConsole>(&mut input).is_err());
    }
}
