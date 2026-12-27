//! Starts the other processes of the service, with the rights and the session each one needs.

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::time::Duration;

use windows::Win32::Foundation::{
    DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HANDLE_FLAG_INHERIT,
    HLOCAL, LocalFree, SetHandleInformation, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::ConvertStringSidToSidW;
use windows::Win32::Security::{
    CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, DuplicateTokenEx, GetLengthSid,
    LOGON32_LOGON_SERVICE, LOGON32_PROVIDER_DEFAULT, LogonUserW, PSID, SID_AND_ATTRIBUTES,
    SecurityImpersonation, SetTokenInformation, TOKEN_ALL_ACCESS, TOKEN_MANDATORY_LABEL,
    TokenIntegrityLevel, TokenPrimary, TokenSessionId,
};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows::Win32::System::SystemServices::SE_GROUP_INTEGRITY;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CreateProcessAsUserW, GetCurrentProcess, GetProcessId,
    OpenProcessToken, PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW,
    TerminateProcess, WaitForSingleObject,
};
use windows::core::{Error, HSTRING, PWSTR, Result, w};

use super::security::with_rules;
use crate::account::Account;

/// Full access for SYSTEM and administrators, none for anybody else. Without it, every other
/// service that runs as LOCAL SERVICE could open the network process and read the password.
const PRIVATE: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)";
/// The low integrity level, which may not change most of what other programs own.
const LOW_INTEGRITY: &str = "S-1-16-4096";

/// Ends when dropped.
pub struct Child {
    process: OwnedHandle,
    /// Ends the process even if the service crashes.
    _job: OwnedHandle,
}

impl Child {
    pub fn start_network(input: OwnedHandle, output: OwnedHandle) -> Result<Self> {
        // An empty name asks for a new window station, because the token cannot open the one of
        // the service.
        start(raw(&network_token()?), "network", "", Some((input, output)))
    }

    /// The process opens the pipes with this name.
    pub fn start_console(session: u32, pipes: &str) -> Result<Self> {
        let token = console_token(session)?;
        let mode = format!("console {pipes}");
        start(raw(&token), &mode, "winsta0\\default", None)
    }

    /// Runs with the rights of the user, in the session that the token belongs to.
    pub fn start_session(user: &Account, pipes: &str) -> Result<Self> {
        let mode = format!("session {pipes}");
        start(user.token(), &mode, "winsta0\\default", None)
    }

    /// Locks the desktop of the user and ends.
    pub fn start_lock(user: &Account) -> Result<Self> {
        start(user.token(), "lock", "winsta0\\default", None)
    }

    pub fn id(&self) -> u32 {
        // SAFETY: the handle is open.
        unsafe { GetProcessId(raw(&self.process)) }
    }

    pub fn is_running(&self) -> bool {
        !self.has_ended_within(Duration::ZERO)
    }

    pub fn has_ended_within(&self, time: Duration) -> bool {
        // SAFETY: the handle is open.
        unsafe { WaitForSingleObject(raw(&self.process), time.as_millis() as u32) != WAIT_TIMEOUT }
    }

    /// Moves a handle into the process and returns its value there.
    pub fn give(&self, handle: OwnedHandle) -> Result<u64> {
        let mut given = HANDLE::default();
        // SAFETY: all handles are open and the out pointer is a live local.
        unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                raw(&handle),
                raw(&self.process),
                &mut given,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }?;
        Ok(given.0 as usize as u64)
    }

    /// Closes a handle in the process that [`Self::give`] moved there.
    pub fn take_back(&self, handle: u64) {
        // SAFETY: the process handle is open. The other one was given to the process, which was never
        // told about it and so cannot use it.
        let _ = unsafe {
            DuplicateHandle(
                raw(&self.process),
                HANDLE(handle as usize as *mut c_void),
                HANDLE::default(),
                std::ptr::null_mut(),
                0,
                false,
                DUPLICATE_CLOSE_SOURCE,
            )
        };
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        // SAFETY: the handle is open. A process that already ended cannot be harmed.
        let _ = unsafe { TerminateProcess(raw(&self.process), 1) };
    }
}

fn raw(handle: &OwnedHandle) -> HANDLE {
    HANDLE(handle.as_raw_handle())
}

/// # Safety
///
/// The handle must be open and must have no other owner.
unsafe fn own(handle: HANDLE) -> OwnedHandle {
    // SAFETY: the caller guarantees it.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

/// LOCAL SERVICE without privileges and with low integrity.
fn network_token() -> Result<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: the strings are static and the out pointer is a live local. This account has no
    // password. The new handle gets its only owner.
    let account = unsafe {
        LogonUserW(
            w!("LOCAL SERVICE"),
            w!("NT AUTHORITY"),
            None,
            LOGON32_LOGON_SERVICE,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )?;
        own(token)
    };
    // SAFETY: the token is open, the out pointer is a live local, and the new handle gets its
    // only owner.
    let restricted = unsafe {
        CreateRestrictedToken(
            raw(&account),
            DISABLE_MAX_PRIVILEGE,
            None,
            None,
            None,
            &mut token,
        )?;
        own(token)
    };

    let mut sid = PSID::default();
    // SAFETY: the string is terminated, and the result is freed below.
    unsafe { ConvertStringSidToSidW(&HSTRING::from(LOW_INTEGRITY), &mut sid) }?;
    let label = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: sid,
            Attributes: SE_GROUP_INTEGRITY as u32,
        },
    };
    // SAFETY: the label and the identifier inside it are live during the call. LocalFree is the
    // documented way to free the identifier, which nothing uses afterwards.
    let result = unsafe {
        let result = SetTokenInformation(
            raw(&restricted),
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size_of_val(&label) as u32 + GetLengthSid(sid),
        );
        LocalFree(Some(HLOCAL(sid.0)));
        result
    };
    result.map(|()| restricted)
}

/// SYSTEM in another session.
///
/// WTSQueryUserToken is of no use here: before a login the session has no user.
fn console_token(session: u32) -> Result<OwnedHandle> {
    let mut token = HANDLE::default();
    // SAFETY: the out pointers are live locals, and each new handle gets its only owner.
    let copy = unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut token)?;
        let own_token = own(token);
        DuplicateTokenEx(
            raw(&own_token),
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut token,
        )?;
        own(token)
    };
    // SAFETY: this class takes a u32, and SYSTEM may change it.
    unsafe {
        SetTokenInformation(
            raw(&copy),
            TokenSessionId,
            (&raw const session).cast::<c_void>(),
            size_of::<u32>() as u32,
        )
    }?;
    Ok(copy)
}

/// Starts this executable. Only the supervising thread may call this, because the pipes can be
/// inherited for a moment. Pipes are only for a process in the same session, since Windows supports
/// no inheritance between sessions.
fn start(
    token: HANDLE,
    mode: &str,
    desktop: &str,
    pipes: Option<(OwnedHandle, OwnedHandle)>,
) -> Result<Child> {
    for handle in pipes.iter().flat_map(|(input, output)| [input, output]) {
        // SAFETY: the handle is open.
        unsafe { SetHandleInformation(raw(handle), HANDLE_FLAG_INHERIT.0, HANDLE_FLAG_INHERIT) }?;
    }
    let executable = std::env::current_exe()?;
    let wide = |text: String| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
    let mut command = wide(format!("\"{}\" {mode}", executable.display()));
    let mut desktop = wide(desktop.to_owned());
    let mut startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    if let Some((input, output)) = &pipes {
        startup.dwFlags = STARTF_USESTDHANDLES;
        startup.hStdInput = raw(input);
        startup.hStdOutput = raw(output);
    }

    let mut process = PROCESS_INFORMATION::default();
    with_rules(PRIVATE, |security| {
        // SAFETY: every string is terminated and outlives the call, and so do the attributes. The
        // command line is a writable buffer, as required.
        unsafe {
            CreateProcessAsUserW(
                Some(token),
                &HSTRING::from(executable.as_path()),
                Some(PWSTR(command.as_mut_ptr())),
                Some(security),
                Some(security),
                pipes.is_some(),
                CREATE_NO_WINDOW | CREATE_SUSPENDED,
                None,
                None,
                &startup,
                &mut process,
            )
        }
    })?;
    // SAFETY: both handles are new and get their only owners.
    let (process, main_thread) = unsafe { (own(process.hProcess), own(process.hThread)) };
    let child = Child {
        _job: job(&process).inspect_err(|_| {
            // SAFETY: the handle is open. The process never ran.
            let _ = unsafe { TerminateProcess(raw(&process), 1) };
        })?,
        process,
    };
    // SAFETY: the handle is open.
    if unsafe { ResumeThread(raw(&main_thread)) } == u32::MAX {
        return Err(Error::from_thread());
    }
    Ok(child)
}

/// Keeps the process from starting others and from outliving the service.
fn job(process: &OwnedHandle) -> Result<OwnedHandle> {
    // SAFETY: the new handle gets its only owner.
    let job = unsafe { own(CreateJobObjectW(None, None)?) };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags =
        JOB_OBJECT_LIMIT_ACTIVE_PROCESS | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    limits.BasicLimitInformation.ActiveProcessLimit = 1;
    // SAFETY: the structure matches the class and is live during the call. Both handles are open.
    unsafe {
        SetInformationJobObject(
            raw(&job),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            size_of_val(&limits) as u32,
        )?;
        AssignProcessToJobObject(raw(&job), raw(process))?;
    }
    Ok(job)
}
