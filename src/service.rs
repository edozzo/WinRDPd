//! The Windows service. It runs as SYSTEM, opens no network connection and starts three processes:
//! one for the network with few rights, one for the desktop in the console session, and one with
//! the rights of the user there.

#![allow(unsafe_code, reason = "service APIs are only reachable through FFI")]

mod channel;
mod event;
pub mod files;
pub mod install;
mod offer;
mod origin;
mod process;
mod registration;
mod relock;
mod rights;
mod security;
mod sessions;

use std::error::Error;
use std::fs::File;
use std::io::pipe;
use std::os::windows::io::OwnedHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR};
use windows::Win32::Security::Authentication::Identity::SendSAS;
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerW, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_STOP, SERVICE_RUNNING,
    SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE,
    SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::core::{HSTRING, PWSTR};

use ironrdp_server::Credentials;

use crate::account::{self, Account, Sid};
use crate::attempts::Door;
use crate::handover::{self, Handover};
use crate::ipc::{self, FromNetwork, ToNetwork};
use crate::log::log;
use crate::server::Identity;
use channel::Channel;
use event::Event;
use offer::{Offer, Progress};
use process::Child;
use relock::Relock;
use sessions::{Access, Desktop};

/// Whether clients must prove who they are before they see anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Nla,
    WithoutNla,
}

const NAME: &str = "WinRDPd";
pub const WITHOUT_NLA: &str = "without-nla";
const POLL: Duration = Duration::from_millis(250);
/// How long the network process may take until clients can connect, repetitions included.
const START_LIMIT: Duration = Duration::from_secs(20);
/// How long a helper may take to release the keys of the client.
const RELEASE_LIMIT: Duration = Duration::from_millis(500);
/// Keeps a process that always fails from starting in a tight loop.
const RESTART_DELAY: Duration = Duration::from_secs(5);

static STOP: AtomicBool = AtomicBool::new(false);
static UNBLOCK: AtomicBool = AtomicBool::new(false);
/// Tells the service to lift all blocks. The first number that Windows leaves to services.
const CONTROL_UNBLOCK: u32 = 128;

/// Runs until the service stops. Only the service manager can start this.
pub fn dispatch() -> windows::core::Result<()> {
    let mut name: Vec<u16> = NAME.encode_utf16().chain([0]).collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with an empty entry and outlives the call, which returns after the
    // service stopped.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
}

extern "system" fn control(code: u32) {
    match code {
        SERVICE_CONTROL_STOP => STOP.store(true, Ordering::Relaxed),
        CONTROL_UNBLOCK => UNBLOCK.store(true, Ordering::Relaxed),
        _ => {}
    }
}

extern "system" fn service_main(_count: u32, _arguments: *mut PWSTR) {
    // SAFETY: the name outlives the call and the handler has the required signature.
    let status = match unsafe { RegisterServiceCtrlHandlerW(&HSTRING::from(NAME), Some(control)) } {
        Ok(status) => status,
        Err(error) => return log(&format!("no service handler: {error}")),
    };
    report(status, SERVICE_START_PENDING, true);
    log("service started");
    let mut relock = Relock::default();
    // Only now can clients connect.
    let result = supervise(&mut relock, &|| report(status, SERVICE_RUNNING, true));
    if relock.is_pending() {
        // After this nobody would lock the desktop any more.
        log("locking the desktop before the service ends");
        report(status, SERVICE_STOP_PENDING, true);
        relock.finish();
    }
    match &result {
        Ok(()) => log("service stopped"),
        Err(error) => log(&format!("service failed: {error}")),
    }
    report(status, SERVICE_STOPPED, result.is_ok());
}

fn report(handle: SERVICE_STATUS_HANDLE, state: SERVICE_STATUS_CURRENT_STATE, good: bool) {
    let longest = match state {
        SERVICE_START_PENDING => START_LIMIT + RESTART_DELAY,
        SERVICE_STOP_PENDING => relock::LONGEST,
        _ => Duration::ZERO,
    };
    let is_pending = !longest.is_zero();
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if is_pending { 0 } else { SERVICE_ACCEPT_STOP },
        dwWin32ExitCode: if good {
            NO_ERROR.0
        } else {
            ERROR_SERVICE_SPECIFIC_ERROR.0
        },
        dwServiceSpecificExitCode: u32::from(!good),
        // One step, and how long it may take.
        dwCheckPoint: is_pending.into(),
        dwWaitHint: longest.as_millis() as u32,
    };
    // SAFETY: the handle comes from the service manager and the status is a live local.
    if let Err(error) = unsafe { SetServiceStatus(handle, &status) } {
        log(&format!("cannot report the service state: {error}"));
    }
}

fn supervise(relock: &mut Relock, ready: &dyn Fn()) -> Result<(), Box<dyn Error>> {
    // The installer writes the mode into the command line of the service. Anything unknown is safe.
    let mode = match std::env::args().nth(2).as_deref() {
        Some(WITHOUT_NLA) => Mode::WithoutNla,
        _ => Mode::Nla,
    };
    let directory = files::own_directory()?;
    // Outlives the network process, so that a crash lifts no block.
    let mut door = Door::default();
    let start = Instant::now();
    let mut is_ready = false;
    while !STOP.load(Ordering::Relaxed) {
        let identity = files::read_identity(&directory)?;
        let mut listening = || {
            if !std::mem::replace(&mut is_ready, true) {
                ready();
            }
        };
        let result = supervise_once(&identity, mode, relock, &mut door, &mut listening);
        if let Err(error) = result {
            if !is_ready && start.elapsed() >= START_LIMIT {
                // Whoever starts the service must learn that nobody can connect.
                return Err(error);
            }
            log(&format!("restarting the network process: {error}"));
        }
        // The end of the network process ends the connection too.
        relock.left();
        door.left();
        relock.advance();
        let failed = Instant::now();
        while !STOP.load(Ordering::Relaxed) && failed.elapsed() < RESTART_DELAY {
            thread::sleep(POLL);
            relock.advance();
        }
    }
    Ok(())
}

/// Runs one network process, and one process of each other kind in the session that owns the console.
fn supervise_once(
    identity: &Identity,
    mode: Mode,
    relock: &mut Relock,
    door: &mut Door,
    listening: &mut dyn FnMut(),
) -> Result<(), Box<dyn Error>> {
    let mut network = Network::start(identity, mode)?;
    let mut console = Follower::new("console helper");
    let result = serve(&mut network, &mut console, relock, door, listening);
    // The end of its pipes makes the helper release the keys of the client.
    drop(network);
    if let Some((_, helper)) = &console.current {
        helper.has_ended_within(RELEASE_LIMIT);
    }
    result
}

fn serve(
    network: &mut Network,
    console: &mut Follower<Child>,
    relock: &mut Relock,
    door: &mut Door,
    listening: &mut dyn FnMut(),
) -> Result<(), Box<dyn Error>> {
    let start = Instant::now();
    let mut is_listening = false;
    let mut viewer: Option<Sid> = None;
    let mut user_process = Follower::new("user process");
    let mut entry: Option<Entry> = None;
    while !STOP.load(Ordering::Relaxed) {
        if !network.child.is_running() {
            return Err("it ended".into());
        }
        if !is_listening && start.elapsed() > START_LIMIT {
            return Err("it does not listen".into());
        }
        // Nobody gets a view before a login, and nobody sees the desktop of somebody else.
        let (session, is_logged_in) = match &viewer {
            Some(user) => match sessions::open_to(user) {
                Ok(Access::Own(session)) => (Some(session), true),
                Ok(Access::LoginScreen(session)) => (Some(session), false),
                Ok(Access::Changing) => (None, false),
                Ok(Access::OtherUser) => {
                    log("another user is at the console");
                    viewer = None;
                    entry = None;
                    relock.left();
                    network.tell(ToNetwork::End)?;
                    (None, false)
                }
                Err(error) => {
                    log(&format!("cannot tell who is at the console: {error}"));
                    (None, false)
                }
            },
            None => (None, false),
        };
        if console.must_leave(session) {
            network.tell(ToNetwork::NoConsole)?;
            console.leave(RELEASE_LIMIT);
        }
        console.follow(session, |session| network.start_console(session));
        // The rights of the user exist only after the login.
        if let Some(user) = &viewer {
            user_process.follow(session.filter(|_| is_logged_in), |session| {
                network.start_session(user, session)
            });
        } else {
            user_process.follow(None, |_| Err("nobody is connected".into()));
        }
        if let Some(session) = session
            && let Some(waiting) = &mut entry
        {
            match waiting.advance(session) {
                Ok(true) => {}
                Ok(false) => entry = None,
                Err(error) => {
                    log(&format!("the login screen got no credentials: {error}"));
                    entry = None;
                }
            }
        }
        relock.advance();
        if UNBLOCK.swap(false, Ordering::Relaxed) {
            door.forget();
            event::report(Event::BlocksLifted, "an administrator lifted all blocks");
        }
        match network.messages.recv_timeout(POLL) {
            Ok(FromNetwork::Listening) => {
                is_listening = true;
                listening();
            }
            Ok(FromNetwork::Arrived { arrival, client }) => {
                // The least trusted process may say anything.
                let known = origin::is_connected(client, network.child.id(), crate::ADDRESS.port());
                let allowed = match known {
                    Ok(true) => door.arrived((*client.ip()).into(), Instant::now()),
                    Ok(false) => {
                        door.left();
                        log(&format!("there is no connection from {client}"));
                        false
                    }
                    Err(error) => {
                        door.left();
                        log(&format!("cannot check the address of a client: {error}"));
                        false
                    }
                };
                network.tell(ToNetwork::Welcome { arrival, allowed })?;
            }
            Ok(FromNetwork::Failed) => {
                door.failed(Instant::now());
                report_block(door);
            }
            Ok(FromNetwork::LogIn {
                login,
                username,
                domain,
                password,
            }) => {
                let credentials = Credentials {
                    username,
                    password,
                    domain: Some(domain),
                };
                let result = admit(&credentials, door, account::verify)
                    .and_then(|account| Entry::new(&account, credentials, relock));
                if let Err(error) = &result {
                    log(&format!("login refused: {error}"));
                    report_block(door);
                    // Whoever was admitted before no longer sees the desktop.
                    relock.left();
                }
                entry = result.ok();
                viewer = entry.as_ref().map(|entry| entry.user.clone());
                console.failure = None;
                user_process.failure = None;
                let answer = ToNetwork::Answer {
                    login,
                    admitted: viewer.is_some(),
                };
                network.tell(answer)?;
            }
            Ok(FromNetwork::Left) => {
                door.left();
                relock.left();
                viewer = None;
                entry = None;
            }
            Ok(FromNetwork::Log(text)) => log(&format!("network: {text}")),
            Ok(FromNetwork::SecureAttention) if viewer.is_some() => {
                press_secure_attention();
            }
            Ok(FromNetwork::SecureAttention) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err("it closed its pipe".into()),
        }
    }
    Ok(())
}

fn press_secure_attention() {
    log("pressing Ctrl+Alt+Del");
    // Windows obeys only if the policy SoftwareSASGeneration allows it for services.
    // SAFETY: the function has no preconditions. It reports no result.
    unsafe { SendSAS(false) };
}

/// Tells the administrator once, because nobody can fail again while the block lasts.
fn report_block(door: &mut Door) {
    if let Some(client) = door.newly_blocked(Instant::now()) {
        let text = format!("{client} is blocked after too many failed logins");
        event::report(Event::AddressBlocked, &text);
    }
}

/// Lets Windows check the password with `verify`, and decides whether the account may connect.
fn admit(
    credentials: &Credentials,
    door: &mut Door,
    verify: impl FnOnce(&Credentials) -> windows::core::Result<Account>,
) -> Result<Account, Box<dyn Error>> {
    let domain = credentials.domain.as_deref().unwrap_or_default();
    if !door.may_try(domain, &credentials.username, Instant::now()) {
        return Err("too many failed logins from this address".into());
    }
    let account = verify(credentials)?;
    if !account.may_connect()? {
        return Err("the account is neither an administrator nor a remote desktop user".into());
    }
    // An error means that nobody knows, which must not let anybody in.
    if rights::is_remote_logon_denied(&account)? {
        return Err("a policy of Windows denies the account to log on from afar".into());
    }
    door.succeeded(domain, &credentials.username, Instant::now());
    Ok(account)
}

/// A verified user on the way to the desktop.
struct Entry {
    user: Sid,
    offer: Offer,
}

impl Entry {
    /// Brings an admitted user to the console.
    fn new(
        account: &Account,
        credentials: Credentials,
        relock: &mut Relock,
    ) -> Result<Self, Box<dyn Error>> {
        let user = account.sid()?;
        let (domain, username) = user.names()?;
        event::report(
            Event::LoginAccepted,
            &format!("login accepted: {domain}\\{username}"),
        );
        let offer = Offer::new(Handover {
            domain,
            username,
            password: credentials.password.clone(),
            expires: handover::expiry(),
        })?;
        let was_open = sessions::is_open_to(&user);
        let shown = sessions::show(&user);
        // Windows may have changed the session even if it reports an error. Only somebody else at the
        // console proves that it did not. An earlier duty to lock is then still the right one.
        if shown.is_ok() || !matches!(sessions::open_to(&user), Ok(Access::OtherUser)) {
            relock.arrived(&user, was_open);
        }
        shown?;
        Ok(Self { user, offer })
    }

    /// Passes the lock or login screen. Returns whether there is more to do.
    fn advance(&mut self, session: u32) -> Result<bool, Box<dyn Error>> {
        match sessions::desktop(session, &self.user)? {
            Desktop::Open => return Ok(false),
            Desktop::Closed => {}
            // Ctrl+Alt+Del would disturb a desktop that is open. The next look may tell more.
            Desktop::Unclear if self.offer.is_expired() => {
                return Err("Windows does not tell whether the desktop is locked".into());
            }
            Desktop::Unclear => return Ok(true),
        }
        match self.offer.advance(session)? {
            Progress::Wait => Ok(true),
            Progress::Attention => {
                press_secure_attention();
                Ok(true)
            }
            Progress::GiveUp => Err("nothing asked for them in time".into()),
        }
    }
}

/// What a [`Follower`] needs from a process. Tests replace it.
trait Process {
    fn is_running(&self) -> bool;
    fn has_ended_within(&self, time: Duration) -> bool;
}

impl Process for Child {
    fn is_running(&self) -> bool {
        self.is_running()
    }

    fn has_ended_within(&self, time: Duration) -> bool {
        self.has_ended_within(time)
    }
}

/// A process that follows the console from one session to the next.
struct Follower<P> {
    name: &'static str,
    current: Option<(u32, P)>,
    failure: Option<(u32, Instant)>,
}

impl<P: Process> Follower<P> {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            current: None,
            failure: None,
        }
    }

    /// Whether the process runs in another session than this one.
    fn must_leave(&self, session: Option<u32>) -> bool {
        self.current
            .as_ref()
            .is_some_and(|(place, process)| session != Some(*place) && process.is_running())
    }

    /// Gives the process a moment to end by itself, and then ends it.
    fn leave(&mut self, limit: Duration) {
        if let Some((_, process)) = self.current.take() {
            process.has_ended_within(limit);
        }
    }

    /// Makes sure that the process runs in this session, or nowhere.
    fn follow(
        &mut self,
        session: Option<u32>,
        start: impl FnOnce(u32) -> Result<P, Box<dyn Error>>,
    ) {
        let is_current = match &self.current {
            Some((place, process)) => session == Some(*place) && process.is_running(),
            None => session.is_none(),
        };
        if is_current {
            return;
        }
        // Before any pause, because it must not stay in a session that lost the console.
        let previous = self.current.take().map(|(place, _)| place);
        let Some(session) = session else {
            return;
        };
        // A process that just failed gets a pause, but a new session is served at once.
        if self
            .failure
            .is_some_and(|(failed, since)| session == failed && since.elapsed() < RESTART_DELAY)
        {
            return;
        }
        let name = self.name;
        if previous == Some(session) {
            log(&format!("the {name} in session {session} ended"));
            self.failure = Some((session, Instant::now()));
            return;
        }
        match start(session) {
            Ok(process) => {
                log(&format!("{name} started in session {session}"));
                self.current = Some((session, process));
            }
            Err(error) => {
                log(&format!("no {name} in session {session}: {error}"));
                self.failure = Some((session, Instant::now()));
            }
        }
    }
}

struct Network {
    child: Child,
    /// Written by a thread of its own.
    input: SyncSender<ToNetwork>,
    /// Everything here may be hostile.
    messages: Receiver<FromNetwork>,
}

impl Network {
    fn start(identity: &Identity, mode: Mode) -> Result<Self, Box<dyn Error>> {
        let (child_input, input) = pipe()?;
        let (output, child_output) = pipe()?;
        let child = Child::start_network(child_input.into(), child_output.into())?;
        let mut pipe = File::from(OwnedHandle::from(input));
        let (input, waiting) = sync_channel(16);
        // Ends with the process.
        thread::spawn(move || {
            while let Ok(message) = waiting.recv()
                && ipc::send(&mut pipe, &message).is_ok()
            {}
        });
        input.try_send(ToNetwork::Settings {
            certificate: identity.certificate.clone(),
            key: identity.key.clone(),
            with_nla: mode == Mode::Nla,
        })?;
        // Bounded, so that the process waits instead of filling memory.
        let (sender, messages) = sync_channel(16);
        // Ends with the process, or when it sends nonsense.
        thread::spawn(move || {
            let mut output = File::from(OwnedHandle::from(output));
            while let Ok(message) = ipc::receive(&mut output)
                && sender.send(message).is_ok()
            {}
        });
        Ok(Self {
            child,
            input,
            messages,
        })
    }

    /// Never waits. A process that does not read must not keep the service from its other work,
    /// above all from closing the view when another user comes.
    fn tell(&self, message: ToNetwork) -> Result<(), Box<dyn Error>> {
        self.input
            .try_send(message)
            .map_err(|_| "it does not read its messages".into())
    }

    fn start_console(&self, session: u32) -> Result<Child, Box<dyn Error>> {
        self.connect(
            None,
            |pipes| Child::start_console(session, pipes),
            |read, write| ToNetwork::Console { read, write },
        )
    }

    fn start_session(&self, user: &Sid, session: u32) -> Result<Child, Box<dyn Error>> {
        let account = sessions::token_of(user, session)?;
        self.connect(
            Some(&user.text()?),
            |pipes| Child::start_session(&account, pipes),
            |read, write| ToNetwork::Session { read, write },
        )
    }

    /// Connects a new process directly to the network process.
    fn connect(
        &self,
        account: Option<&str>,
        start: impl FnOnce(&str) -> windows::core::Result<Child>,
        message: impl FnOnce(u64, u64) -> ToNetwork,
    ) -> Result<Child, Box<dyn Error>> {
        let channel = Channel::new(account)?;
        let process = start(channel.name())?;
        let (read, write) = channel.connect(&process)?;
        let read = self.child.give(read)?;
        let write = self
            .child
            .give(write)
            .inspect_err(|_| self.child.take_back(read))?;
        self.tell(message(read, write)).inspect_err(|_| {
            self.child.take_back(read);
            self.child.take_back(write);
        })?;
        Ok(process)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    struct Fake<'a>(&'a Cell<bool>);

    impl Process for Fake<'_> {
        fn is_running(&self) -> bool {
            self.0.get()
        }

        fn has_ended_within(&self, _time: Duration) -> bool {
            !self.0.get()
        }
    }

    #[test]
    fn valid_account_without_authorization_is_refused_and_counts_as_a_failure() {
        let credentials = Credentials {
            username: "somebody".to_owned(),
            password: "not a real password".to_owned(),
            domain: None,
        };
        let client = std::net::IpAddr::from([192, 0, 2, 1]);
        let mut door = Door::default();
        assert!(door.arrived(client, Instant::now()));
        let checks = Cell::new(0);
        let try_once = |door: &mut Door| {
            let result = admit(&credentials, door, |_| {
                checks.set(checks.get() + 1);
                Ok(Account::for_test(false))
            });
            result.err().unwrap().to_string()
        };
        // Otherwise a valid account without rights could be used to try passwords without end.
        for _ in 0..5 {
            assert_eq!(door.newly_blocked(Instant::now()), None);
            let error = try_once(&mut door);
            assert!(error.contains("neither an administrator"), "{error}");
        }
        assert_eq!(door.newly_blocked(Instant::now()), Some(client));
        assert!(try_once(&mut door).contains("too many failed logins"));
        // Windows was not even asked again.
        assert_eq!(checks.get(), 5);
        assert!(!door.arrived(client, Instant::now()));
    }

    #[test]
    fn process_leaves_a_session_that_lost_the_console_even_during_a_pause() {
        let runs = Cell::new(true);
        let mut follower = Follower::new("test");
        follower.follow(Some(1), |_| Err("no".into()));
        assert!(follower.failure.is_some());
        follower.follow(Some(2), |_| Ok(Fake(&runs)));
        assert!(follower.must_leave(Some(1)) && !follower.must_leave(Some(2)));
        // Session 1 still has its pause, but the process of session 2 must go.
        follower.follow(Some(1), |_| panic!("too early"));
        assert!(follower.current.is_none());
    }

    #[test]
    fn process_that_ended_starts_again_after_a_pause() {
        let runs = Cell::new(true);
        let mut follower = Follower::new("test");
        follower.follow(Some(1), |_| Ok(Fake(&runs)));
        follower.follow(Some(1), |_| panic!("it runs"));
        runs.set(false);
        assert!(!follower.must_leave(Some(2)));
        follower.follow(Some(1), |_| panic!("too early"));
        follower.follow(Some(1), |_| panic!("too early"));
        follower.failure = None;
        runs.set(true);
        follower.follow(Some(1), |_| Ok(Fake(&runs)));
        assert!(follower.current.is_some());
        follower.follow(None, |_| panic!("nowhere"));
        assert!(follower.current.is_none());
    }
}
