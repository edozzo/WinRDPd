//! The Windows service. It runs as SYSTEM, opens no network connection and starts three processes:
//! one for the network with few rights, one for the desktop in the console session, and one with
//! the rights of the user there.

#![allow(unsafe_code, reason = "service APIs are only reachable through FFI")]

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
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP_PENDING,
    SERVICE_STOPPED, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus,
    StartServiceCtrlDispatcherW,
};
use windows::core::{HSTRING, PWSTR};

use ironrdp_server::Credentials;

use crate::account::{self, Account, Sid};
use crate::attempts::Door;
use crate::handover::{self, Handover};
use crate::ipc::{self, FromNetwork, ToNetwork};
use crate::log::log;
use crate::server::Identity;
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
    report(status, SERVICE_RUNNING, true);
    log("service started");
    let mut relock = Relock::default();
    let result = supervise(&mut relock);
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
    let is_ending = state == SERVICE_STOP_PENDING;
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if is_ending { 0 } else { SERVICE_ACCEPT_STOP },
        dwWin32ExitCode: if good {
            NO_ERROR.0
        } else {
            ERROR_SERVICE_SPECIFIC_ERROR.0
        },
        dwServiceSpecificExitCode: u32::from(!good),
        // One step, and how long it may take.
        dwCheckPoint: is_ending.into(),
        dwWaitHint: if is_ending {
            relock::LONGEST.as_millis() as u32
        } else {
            0
        },
    };
    // SAFETY: the handle comes from the service manager and the status is a live local.
    if let Err(error) = unsafe { SetServiceStatus(handle, &status) } {
        log(&format!("cannot report the service state: {error}"));
    }
}

fn supervise(relock: &mut Relock) -> Result<(), Box<dyn Error>> {
    // The installer writes the mode into the command line of the service. Anything unknown is safe.
    let mode = match std::env::args().nth(2).as_deref() {
        Some(WITHOUT_NLA) => Mode::WithoutNla,
        _ => Mode::Nla,
    };
    let directory = files::own_directory()?;
    // Outlives the network process, so that a crash lifts no block.
    let mut door = Door::default();
    while !STOP.load(Ordering::Relaxed) {
        if let Err(error) =
            supervise_once(&files::read_identity(&directory)?, mode, relock, &mut door)
        {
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
) -> Result<(), Box<dyn Error>> {
    let mut network = Network::start(identity, mode)?;
    let mut viewer: Option<Sid> = None;
    let mut console = Follower::new("console helper");
    let mut user_process = Follower::new("user process");
    let mut entry: Option<Entry> = None;
    while !STOP.load(Ordering::Relaxed) {
        if !network.child.is_running() {
            return Err("it ended".into());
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
                let result = admit(&credentials, door)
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

/// Lets Windows check the password, and decides whether the account may connect.
fn admit(credentials: &Credentials, door: &mut Door) -> Result<Account, Box<dyn Error>> {
    let domain = credentials.domain.as_deref().unwrap_or_default();
    if !door.may_try(domain, &credentials.username, Instant::now()) {
        return Err("too many failed logins from this address".into());
    }
    let account = account::verify(credentials)?;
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

/// A process that follows the console from one session to the next.
struct Follower {
    name: &'static str,
    current: Option<(u32, Child)>,
    failure: Option<(u32, Instant)>,
}

impl Follower {
    fn new(name: &'static str) -> Self {
        Self {
            name,
            current: None,
            failure: None,
        }
    }

    /// Makes sure that the process runs in this session, or nowhere.
    fn follow(
        &mut self,
        session: Option<u32>,
        start: impl FnOnce(u32) -> Result<Child, Box<dyn Error>>,
    ) {
        let is_current = match &self.current {
            Some((place, process)) => session == Some(*place) && process.is_running(),
            None => session.is_none(),
        };
        // A process that just failed gets a pause, but a new session is served at once.
        let must_wait = self.failure.is_some_and(|(failed, since)| {
            session == Some(failed) && since.elapsed() < RESTART_DELAY
        });
        if is_current || must_wait {
            return;
        }
        let previous = self.current.take().map(|(place, _)| place);
        let Some(session) = session else {
            return;
        };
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

    fn start_console(&mut self, session: u32) -> Result<Child, Box<dyn Error>> {
        self.connect(
            |input, output| Child::start_console(session, input, output),
            |read, write| ToNetwork::Console { read, write },
        )
    }

    fn start_session(&mut self, user: &Sid, session: u32) -> Result<Child, Box<dyn Error>> {
        let user = sessions::token_of(user, session)?;
        self.connect(
            |input, output| Child::start_session(&user, input, output),
            |read, write| ToNetwork::Session { read, write },
        )
    }

    /// Connects a new process directly to the network process.
    fn connect(
        &mut self,
        start: impl FnOnce(OwnedHandle, OwnedHandle) -> windows::core::Result<Child>,
        message: impl FnOnce(u64, u64) -> ToNetwork,
    ) -> Result<Child, Box<dyn Error>> {
        let (input, write) = pipe()?;
        let (read, output) = pipe()?;
        let process = start(input.into(), output.into())?;
        let read = self.child.give(read.into())?;
        let write = self.child.give(write.into())?;
        self.tell(message(read, write))?;
        Ok(process)
    }
}
