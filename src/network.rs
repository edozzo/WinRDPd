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
use std::time::{Duration, Instant};

use ironrdp_server::Credentials;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Mutex as AsyncMutex, mpsc};

use crate::capture::Update;
use crate::hardening;
use crate::input::{Action, Control, Held};
use crate::ipc::{
    self, ACTIONS_PER_MESSAGE, FromConsole, FromNetwork, FromSession, ToConsole, ToNetwork,
    ToSession,
};
use crate::log::{log, set_sink};
use crate::outbox::Outbox;
use crate::server::{self, Accounts, Clipboard, Identity, Login, Screen, Sound};
use crate::share::CONTENT_LIMIT;
use crate::viewing::{Request, Viewing};

/// Used until the first helper reports the real size. A later image corrects it.
const FALLBACK_SIZE: (u32, u32) = (1024, 768);
/// In bytes, for the service and for the console helper. Thousands of movements of the mouse.
const WAITING_ORDERS: usize = 64 * 1024;
/// How long the last messages may take to reach the service.
const LAST_WORDS: Duration = Duration::from_secs(1);
/// How long the service may take to answer a new client.
const WELCOME_LIMIT: Duration = Duration::from_secs(5);
/// How often a waiting image looks whether the client took the one before.
const VIEWER_PAUSE: Duration = Duration::from_millis(2);

pub fn run(address: SocketAddr) -> Result<(), Box<dyn Error>> {
    let (input, output) = crate::standard_pipes()?;
    let output = Arc::new(Outbox::new(output, WAITING_ORDERS));
    let _last_words = LastWords(Arc::clone(&output));
    set_sink({
        let output = Arc::clone(&output);
        move |message| {
            // Without the service this process is about to end.
            let _ = tell_service(&output, &FromNetwork::Log(ipc::shortened(message)));
        }
    });
    hardening::apply()
        .map_err(Into::into)
        .and_then(|()| serve(address, input, output))
        .inspect_err(|error| log(&format!("ended: {error}")))
}

/// Lets the service read why this process ends.
struct LastWords(Arc<Outbox>);

impl Drop for LastWords {
    fn drop(&mut self) {
        self.0.settle(LAST_WORDS);
    }
}

fn serve(address: SocketAddr, mut input: File, output: Arc<Outbox>) -> Result<(), Box<dyn Error>> {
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
    let (welcome, welcomes) = sync_mpsc::channel();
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
                    Ok(ToNetwork::Welcome { arrival, allowed }) => {
                        let _ = welcome.send((arrival, allowed));
                    }
                    Ok(ToNetwork::NoConsole) => console.detach(),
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
        welcomes: Mutex::new((0, welcomes)),
    };
    let mut attention = SecureAttention::default();
    let service = Arc::clone(&output);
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
        address,
        login,
        identity,
        requests,
        screen,
        control,
        || {
            // As above.
            let _ = tell_service(&service, &FromNetwork::Listening);
        },
    )?)
}

/// Asks the service, because this process has no right to look into accounts.
struct ServiceAccounts {
    output: Arc<Outbox>,
    /// The number of the last login, and the answers of the service.
    answers: AsyncMutex<(u32, mpsc::Receiver<(u32, bool)>)>,
    /// The same for the last client that arrived.
    welcomes: Mutex<(u32, sync_mpsc::Receiver<(u32, bool)>)>,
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

    fn arrived(&self, client: SocketAddr) -> bool {
        let SocketAddr::V4(client) = client else {
            // This server listens to nothing else.
            return false;
        };
        let mut state = self.welcomes.lock().unwrap_or_else(PoisonError::into_inner);
        let (last, welcomes) = &mut *state;
        *last = last.wrapping_add(1);
        let arrival = *last;
        if tell_service(&self.output, &FromNetwork::Arrived { arrival, client }).is_err() {
            return false;
        }
        let start = Instant::now();
        // A service that does not answer in time refuses the client.
        while let Ok((number, allowed)) =
            welcomes.recv_timeout(WELCOME_LIMIT.saturating_sub(start.elapsed()))
        {
            if number == arrival {
                return allowed;
            }
        }
        false
    }

    fn failed(&self) {
        let _ = tell_service(&self.output, &FromNetwork::Failed);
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

fn tell_service(output: &Outbox, message: &FromNetwork) -> io::Result<()> {
    let result = output.send(message);
    if let Err(error) = &result
        && error.kind() == io::ErrorKind::WouldBlock
    {
        // The service does not read. Losing a message could leave a desktop open, while the end of
        // this process ends every session.
        std::process::exit(1);
    }
    result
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
    input: Option<Outbox>,
    /// Counts the helpers, so that an old one shows nothing after the next came.
    helper: u32,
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
        state.input = Some(Outbox::new(input, WAITING_ORDERS));
        state.helper = state.helper.wrapping_add(1);
        let helper = state.helper;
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
                        let mut state = console.state();
                        if state.helper == helper {
                            state.size = Some((width, height));
                        }
                    }
                    FromConsole::Image(frame) => console.show(helper, Update::Image(frame)),
                    FromConsole::Pointer(pointer) => console.show(helper, Update::Pointer(pointer)),
                }
            }
        });
    }

    /// Waits while the viewer is busy, which slows down the helper instead of filling memory.
    /// Looks again and again, because the helper or the viewer may change while it waits.
    fn show(&self, helper: u32, mut update: Update) {
        loop {
            let mut state = self.state();
            if state.helper != helper {
                return;
            }
            let sent = state.viewer.as_ref().map(|viewer| viewer.try_send(update));
            update = match sent {
                Some(Ok(())) => return,
                Some(Err(TrySendError::Full(update))) => update,
                Some(Err(TrySendError::Closed(_))) | None => {
                    state.viewer = None;
                    state.tell(&ToConsole::Capture(false));
                    return;
                }
            };
            drop(state);
            thread::sleep(VIEWER_PAUSE);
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

    /// The end of its pipe makes the helper release all keys and end. The viewer stays.
    fn detach(&self) {
        self.state().input = None;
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
        if let Some(input) = &self.input
            && input.send(message).is_err()
        {
            // The helper ended, or it stands still and will end once it reads again. Then the
            // service sends another one.
            self.input = None;
        }
    }
}

/// The current process of the user. Clones share it.
#[derive(Clone, Default)]
struct Session {
    pipe: Arc<Mutex<Pipe>>,
    /// Held while a message of the process is passed on, so that a process that was replaced
    /// changes nothing any more. Always taken before all other locks.
    delivery: Arc<Mutex<()>>,
}

#[derive(Default)]
struct Pipe {
    input: Option<Outbox>,
    /// Counts the processes, so that the end of an old one does not affect the next.
    number: u32,
}

impl Session {
    fn pipe(&self) -> MutexGuard<'_, Pipe> {
        self.pipe.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns nothing if the process with this number was replaced.
    fn deliver(&self, number: u32) -> Option<MutexGuard<'_, ()>> {
        let delivery = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        (self.pipe().number == number).then_some(delivery)
    }

    fn attach(&self, mut messages: File, input: File, clipboard: &Clipboard, sound: &Sound) {
        let delivery = self.delivery.lock().unwrap_or_else(PoisonError::into_inner);
        let mut pipe = self.pipe();
        pipe.input = Some(Outbox::new(input, CONTENT_LIMIT));
        pipe.number = pipe.number.wrapping_add(1);
        let number = pipe.number;
        drop(pipe);
        // What the client still expects from the process before.
        clipboard.desktop_ended();
        drop(delivery);
        // Ends with its process. Must read before anything is sent below: the process sends its
        // own clipboard first, and both sides would wait forever if neither read.
        thread::spawn({
            let (session, clipboard, sound) = (self.clone(), clipboard.clone(), sound.clone());
            move || {
                while let Ok(message) = ipc::receive(&mut messages) {
                    let Some(delivery) = session.deliver(number) else {
                        return;
                    };
                    let sent = match message {
                        FromSession::Share(message) => clipboard.receive(message),
                        FromSession::Sound(samples) => {
                            sound.receive(samples);
                            None
                        }
                        FromSession::Log(line) => {
                            log(&format!("session: {line}"));
                            None
                        }
                    };
                    drop(delivery);
                    // A slow client slows down the process instead of filling memory. An error
                    // means that the client left.
                    if let Some(sent) = sent {
                        let _ = sent.blocking_recv();
                    }
                }
                if let Some(_delivery) = session.deliver(number) {
                    session.pipe().input = None;
                    clipboard.desktop_ended();
                }
            }
        });
        clipboard.desktop_started();
        sound.desktop_started();
    }

    /// Returns whether there is a process that gets the message.
    fn tell(&self, message: &ToSession) -> bool {
        let mut pipe = self.pipe();
        let told = pipe
            .input
            .as_ref()
            .is_some_and(|input| input.send(message).is_ok());
        if !told {
            // As for the console.
            pipe.input = None;
        }
        told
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
    fn replaced_helper_shows_nothing_more() {
        let console = Console::default();
        let (_input, mut output) = helper(&console);
        let mut frames = console.capture();
        // The second one waits, because the viewer took none.
        for value in [1, 2] {
            ipc::send(&mut output, &image(value)).unwrap();
        }
        thread::sleep(Duration::from_millis(100));
        let (_new_input, mut new_output) = helper(&console);
        assert_eq!(color(&mut frames), [1; 4]);
        ipc::send(&mut new_output, &image(3)).unwrap();
        assert_eq!(color(&mut frames), [3; 4]);
        let _ = ipc::send(&mut output, &image(4));
        ipc::send(&mut new_output, &image(5)).unwrap();
        assert_eq!(color(&mut frames), [5; 4]);
    }

    #[test]
    fn helper_that_does_not_read_delays_nobody() {
        let console = Console::default();
        let (mut input, _output) = helper(&console);
        let start = Instant::now();
        let actions = vec![Action::MoveTo(1, 1); ACTIONS_PER_MESSAGE];
        for _ in 0..1000 {
            console.tell(&ToConsole::Input(actions.clone()));
        }
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(console.state().input.is_none());
        // Its pipe ends, and with it the helper.
        while ipc::receive::<ToConsole>(&mut input).is_ok() {}
    }

    #[test]
    fn replaced_process_of_the_user_changes_nothing() {
        let session = Session::default();
        session.pipe().number = 1;
        assert!(session.deliver(1).is_some());
        session.pipe().number = 2;
        assert!(session.deliver(1).is_none());
        assert!(session.deliver(2).is_some());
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
            output: Arc::new(Outbox::new(output, WAITING_ORDERS)),
            answers: AsyncMutex::new((0, answers)),
            welcomes: Mutex::new((0, sync_mpsc::channel().1)),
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

    #[tokio::test]
    async fn only_the_answer_to_the_last_login_counts() {
        let (_service, output) = pipe().unwrap();
        let (answer, answers) = mpsc::channel(2);
        let accounts = ServiceAccounts {
            output: Arc::new(Outbox::new(output, WAITING_ORDERS)),
            answers: AsyncMutex::new((6, answers)),
            welcomes: Mutex::new((0, sync_mpsc::channel().1)),
        };
        let credentials = Credentials {
            username: "user".to_owned(),
            password: "not a real password".to_owned(),
            domain: None,
        };
        // Somebody who left before was admitted. The account of this client is not.
        answer.send((6, true)).await.unwrap();
        answer.send((7, false)).await.unwrap();
        assert!(!accounts.admit(&credentials).await);
        answer.send((8, true)).await.unwrap();
        assert!(accounts.admit(&credentials).await);
        // Without a service nobody gets in.
        drop(answer);
        assert!(!accounts.admit(&credentials).await);
    }

    #[test]
    fn only_the_answer_to_the_last_client_counts() {
        let (service, output) = pipe().unwrap();
        let (_answer, answers) = mpsc::channel(1);
        let (welcome, welcomes) = sync_mpsc::channel();
        let accounts = ServiceAccounts {
            output: Arc::new(Outbox::new(output, WAITING_ORDERS)),
            answers: AsyncMutex::new((0, answers)),
            welcomes: Mutex::new((6, welcomes)),
        };
        let client = SocketAddr::from(([192, 0, 2, 1], 50000));
        // The answer to somebody who left before.
        welcome.send((6, true)).unwrap();
        welcome.send((7, false)).unwrap();
        assert!(!accounts.arrived(client));
        welcome.send((8, true)).unwrap();
        assert!(accounts.arrived(client));
        assert!(!accounts.arrived(SocketAddr::from(([0_u16; 8], 1))));
        // Without a service nobody gets in.
        drop((service, welcome));
        assert!(!accounts.arrived(client));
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
