//! The Windows service. It runs as SYSTEM, opens no network connection and starts two processes:
//! one for the network with few rights, and one for the desktop in the console session.

#![allow(unsafe_code, reason = "service APIs are only reachable through FFI")]

pub mod files;
pub mod install;
mod process;
mod security;

use std::error::Error;
use std::fs::File;
use std::io::pipe;
use std::os::windows::io::OwnedHandle;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_SERVICE_SPECIFIC_ERROR, NO_ERROR};
use windows::Win32::Security::Authentication::Identity::SendSAS;
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerW, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_STOP, SERVICE_RUNNING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::core::{HSTRING, PWSTR};

use crate::ipc::{self, FromNetwork, ToNetwork};
use crate::log::log;
use files::Secrets;
use process::Child;

const NAME: &str = "WinRDPd";
const POLL: Duration = Duration::from_millis(250);
/// Keeps a process that always fails from starting in a tight loop.
const RESTART_DELAY: Duration = Duration::from_secs(5);
const NO_SESSION: u32 = u32::MAX;

static STOP: AtomicBool = AtomicBool::new(false);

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
    if code == SERVICE_CONTROL_STOP {
        STOP.store(true, Ordering::Relaxed);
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
    let result = supervise();
    match &result {
        Ok(()) => log("service stopped"),
        Err(error) => log(&format!("service failed: {error}")),
    }
    report(status, SERVICE_STOPPED, result.is_ok());
}

fn report(handle: SERVICE_STATUS_HANDLE, state: SERVICE_STATUS_CURRENT_STATE, good: bool) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: SERVICE_ACCEPT_STOP,
        dwWin32ExitCode: if good {
            NO_ERROR.0
        } else {
            ERROR_SERVICE_SPECIFIC_ERROR.0
        },
        dwServiceSpecificExitCode: u32::from(!good),
        ..Default::default()
    };
    // SAFETY: the handle comes from the service manager and the status is a live local.
    if let Err(error) = unsafe { SetServiceStatus(handle, &status) } {
        log(&format!("cannot report the service state: {error}"));
    }
}

fn supervise() -> Result<(), Box<dyn Error>> {
    let directory = files::own_directory()?;
    while !STOP.load(Ordering::Relaxed) {
        if let Err(error) = supervise_once(&files::read_secrets(&directory)?) {
            log(&format!("restarting the network process: {error}"));
        }
        let failed = Instant::now();
        while !STOP.load(Ordering::Relaxed) && failed.elapsed() < RESTART_DELAY {
            thread::sleep(POLL);
        }
    }
    Ok(())
}

/// Runs one network process, and one helper at a time in the session that owns the console.
fn supervise_once(secrets: &Secrets) -> Result<(), Box<dyn Error>> {
    let mut network = Network::start(secrets)?;
    let mut helper: Option<(u32, Child)> = None;
    let mut failure: Option<(u32, Instant)> = None;
    while !STOP.load(Ordering::Relaxed) {
        if !network.child.is_running() {
            return Err("it ended".into());
        }
        // SAFETY: the function has no preconditions.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        let is_current = helper
            .as_ref()
            .is_some_and(|(owner, helper)| *owner == session && helper.is_running());
        // A helper that just failed gets a pause, but a new session is served at once.
        let must_wait = failure
            .is_some_and(|(failed, since)| failed == session && since.elapsed() < RESTART_DELAY);
        if !is_current && !must_wait {
            if helper.take().is_some_and(|(owner, _)| owner == session) {
                log(&format!("the helper in session {session} ended"));
                failure = Some((session, Instant::now()));
            } else if session != NO_SESSION {
                match network.start_helper(session) {
                    Ok(new) => {
                        log(&format!("showing session {session}"));
                        helper = Some((session, new));
                    }
                    Err(error) => {
                        log(&format!("no helper in session {session}: {error}"));
                        failure = Some((session, Instant::now()));
                    }
                }
            }
        }
        thread::sleep(POLL);
    }
    Ok(())
}

struct Network {
    child: Child,
    input: File,
}

impl Network {
    fn start(secrets: &Secrets) -> Result<Self, Box<dyn Error>> {
        let (child_input, input) = pipe()?;
        let (output, child_output) = pipe()?;
        let child = Child::start_network(child_input.into(), child_output.into())?;
        let mut input = File::from(OwnedHandle::from(input));
        ipc::send(
            &mut input,
            &ToNetwork::Settings {
                password: secrets.password.clone(),
                certificate: secrets.identity.certificate.clone(),
                key: secrets.identity.key.clone(),
            },
        )?;
        // Ends with the process.
        thread::spawn(move || listen(OwnedHandle::from(output).into()));
        Ok(Self { child, input })
    }

    /// Starts a helper and connects it directly to the network process.
    fn start_helper(&mut self, session: u32) -> Result<Child, Box<dyn Error>> {
        let (helper_input, write) = pipe()?;
        let (read, helper_output) = pipe()?;
        let helper = Child::start_console(session, helper_input.into(), helper_output.into())?;
        let read = self.child.give(read.into())?;
        let write = self.child.give(write.into())?;
        ipc::send(&mut self.input, &ToNetwork::Console { read, write })?;
        Ok(helper)
    }
}

/// Obeys the network process, which may be hostile, until it ends or sends nonsense.
fn listen(mut output: File) {
    while let Ok(message) = ipc::receive(&mut output) {
        match message {
            FromNetwork::Log(text) => log(&format!("network: {text}")),
            FromNetwork::SecureAttention => {
                log("pressing Ctrl+Alt+Del");
                // Windows obeys only if the policy SoftwareSASGeneration allows it for services.
                // SAFETY: the function has no preconditions. It reports no result.
                unsafe { SendSAS(false) };
            }
        }
    }
}
