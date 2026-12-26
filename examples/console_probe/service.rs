//! Runs in session 0 and keeps one helper in the session that owns the console.

#![allow(
    unsafe_code,
    reason = "service and token APIs are only reachable through FFI"
)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, NO_ERROR, WAIT_TIMEOUT};
use windows::Win32::Security::Authentication::Identity::SendSAS;
use windows::Win32::Security::{
    DuplicateTokenEx, SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TokenPrimary,
    TokenSessionId,
};
use windows::Win32::System::RemoteDesktop::WTSGetActiveConsoleSessionId;
use windows::Win32::System::Services::{
    RegisterServiceCtrlHandlerW, SERVICE_ACCEPT_STOP, SERVICE_CONTROL_STOP, SERVICE_RUNNING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOPPED,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateProcessAsUserW, GetCurrentProcess, OpenProcessToken,
    PROCESS_INFORMATION, STARTUPINFOW, TerminateProcess, WaitForSingleObject,
};
use windows::core::{HSTRING, Owned, PWSTR, Result, w};

use crate::log;

/// The experiment must not outlive the person who watches it.
pub const LIFETIME: Duration = Duration::from_secs(20 * 60);
const NO_SESSION: u32 = u32::MAX;

static STOP: AtomicBool = AtomicBool::new(false);

pub fn dispatch() -> Result<()> {
    let mut name: Vec<u16> = "WinRDPdProbe\0".encode_utf16().collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    // SAFETY: the table ends with an empty entry and outlives the call, which returns after
    // the service stopped.
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
}

extern "system" fn control(code: u32) {
    if code == SERVICE_CONTROL_STOP {
        STOP.store(true, Ordering::Relaxed);
    }
}

extern "system" fn service_main(_count: u32, _arguments: *mut PWSTR) {
    // SAFETY: the name is static and the handler has the required signature.
    let status = match unsafe { RegisterServiceCtrlHandlerW(w!("WinRDPdProbe"), Some(control)) } {
        Ok(status) => status,
        Err(error) => return log(&format!("no service handler: {error}")),
    };
    report(status, SERVICE_RUNNING);
    let result = supervise();
    log(&format!("service ended: {result:?}"));
    report(status, SERVICE_STOPPED);
}

fn report(handle: SERVICE_STATUS_HANDLE, state: SERVICE_STATUS_CURRENT_STATE) {
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: SERVICE_ACCEPT_STOP,
        dwWin32ExitCode: NO_ERROR.0,
        ..Default::default()
    };
    // SAFETY: the handle comes from the service manager and the status is a live local.
    if let Err(error) = unsafe { SetServiceStatus(handle, &status) } {
        log(&format!("cannot report the service state: {error}"));
    }
}

fn supervise() -> Result<()> {
    let started = Instant::now();
    let mut helper: Option<(u32, Helper)> = None;
    while !STOP.load(Ordering::Relaxed) && started.elapsed() < LIFETIME {
        // SAFETY: the function has no preconditions.
        let session = unsafe { WTSGetActiveConsoleSessionId() };
        let is_current = helper
            .as_ref()
            .is_some_and(|(owner, helper)| *owner == session && helper.is_running());
        if !is_current {
            // Dropping the old helper ends it.
            helper = None;
            if session != NO_SESSION {
                match Helper::start(session) {
                    Ok(new) => {
                        log(&format!("helper started in session {session}"));
                        helper = Some((session, new));
                    }
                    Err(error) => log(&format!("no helper in session {session}: {error}")),
                }
            }
        }
        press_secure_attention_sequence();
        sleep(Duration::from_millis(250));
    }
    Ok(())
}

/// Presses Ctrl+Alt+Del when `sas.txt` appears next to the executable.
///
/// Windows obeys only if the policy `SoftwareSASGeneration` allows it for services. This program
/// never changes that policy.
fn press_secure_attention_sequence() {
    let removed = crate::directory().and_then(|path| std::fs::remove_file(path.join("sas.txt")));
    if removed.is_ok() {
        // SAFETY: the function has no preconditions. It reports no result.
        unsafe { SendSAS(false) };
        log("sent Ctrl+Alt+Del");
    }
}

struct Helper(Owned<HANDLE>);

impl Helper {
    /// Starts this executable as SYSTEM in another session.
    ///
    /// WTSQueryUserToken is of no use here: before a login the session has no user.
    fn start(session: u32) -> Result<Self> {
        let mut own = HANDLE::default();
        let mut copy = HANDLE::default();
        // SAFETY: the out pointers are live locals, and each handle gets its only owner.
        let (_own, copy) = unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut own)?;
            let own = Owned::new(own);
            DuplicateTokenEx(
                *own,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut copy,
            )?;
            (own, Owned::new(copy))
        };
        // SAFETY: this class takes a u32, and SYSTEM may change it.
        unsafe {
            SetTokenInformation(
                *copy,
                TokenSessionId,
                (&raw const session).cast::<c_void>(),
                size_of::<u32>() as u32,
            )
        }?;

        let executable = std::env::current_exe().unwrap_or_default();
        let mut command: Vec<u16> = format!("\"{}\" helper\0", executable.display())
            .encode_utf16()
            .collect();
        let mut desktop: Vec<u16> = "winsta0\\default\0".encode_utf16().collect();
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop.as_mut_ptr()),
            ..Default::default()
        };
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: every string is terminated and outlives the call. The command line is a
        // writable buffer, as required.
        unsafe {
            CreateProcessAsUserW(
                Some(*copy),
                &HSTRING::from(executable.as_path()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                None,
                &startup,
                &mut process,
            )?;
            drop(Owned::new(process.hThread));
            Ok(Self(Owned::new(process.hProcess)))
        }
    }

    fn is_running(&self) -> bool {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(*self.0, 0) == WAIT_TIMEOUT }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // SAFETY: the handle is open. A process that already ended cannot be harmed.
        let _ = unsafe { TerminateProcess(*self.0, 1) };
    }
}
