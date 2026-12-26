//! Installs and removes the service. Both need an administrator.

use std::error::Error;
use std::fs;
use std::io;
use std::path::Path;
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE};
use windows::Win32::System::Services::{
    ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    ENUM_SERVICE_TYPE, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_HANDLE,
    SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONTROL_STOP,
    SERVICE_ERROR, SERVICE_ERROR_NORMAL, SERVICE_NO_CHANGE, SERVICE_RUNNING, SERVICE_START_TYPE,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS,
    StartServiceW,
};
use windows::core::{HSTRING, Result, w};

use super::files;
use super::registration;
use super::{Mode, NAME, WITHOUT_NLA};

/// Must lie next to the program that installs.
const LIBRARY: &str = "winrdpd_login.dll";
const TIMEOUT: Duration = Duration::from_secs(15);

/// Installs the service or updates its program and mode, and starts it.
pub fn install(mode: Mode) -> std::result::Result<(), Box<dyn Error>> {
    let directory = files::installation()?;
    let executable = directory.join("winrdpd.exe");
    let library = directory.join(LIBRARY);
    let manager = Handle::manager()?;
    let existing = manager.service()?;
    if let Some(service) = &existing {
        service.stop()?;
    }
    fs::create_dir_all(&directory)?;
    let source = std::env::current_exe()?;
    // The installed program can also repair its own service.
    if source != executable {
        retry(|| fs::copy(&source, &executable))?;
        // A login screen may still use the old library. A file in use can only be renamed.
        let old = library.with_extension("old");
        if library.exists() && fs::remove_file(&library).is_err() {
            let _ = fs::remove_file(&old);
            fs::rename(&library, &old)?;
        }
        fs::copy(source.with_file_name(LIBRARY), &library)?;
    }
    files::ensure_identity(&directory)?;
    registration::add(&library)?;
    let service = match existing {
        Some(service) => {
            service.set_command(&command(&executable, mode))?;
            service
        }
        None => manager.create(&command(&executable, mode))?,
    };
    // SAFETY: the handle is open.
    unsafe { StartServiceW(service.0, None) }?;
    service.wait_for(SERVICE_RUNNING)?;
    Ok(())
}

/// Removes the service and everything it stored.
pub fn uninstall() -> std::result::Result<(), Box<dyn Error>> {
    if let Some(service) = Handle::manager()?.service()? {
        service.stop()?;
        // SAFETY: the handle is open.
        unsafe { DeleteService(service.0) }?;
    }
    registration::remove()?;
    let directory = files::installation()?;
    if directory.exists() {
        retry(|| fs::remove_dir_all(&directory))?;
    }
    Ok(())
}

/// The program of a stopped service stays in use for a moment.
fn retry<T>(action: impl Fn() -> io::Result<T>) -> io::Result<T> {
    let start = Instant::now();
    loop {
        match action() {
            Err(_) if start.elapsed() < TIMEOUT => sleep(Duration::from_millis(100)),
            result => return result,
        }
    }
}

fn command(executable: &Path, mode: Mode) -> HSTRING {
    // Quoted, because Windows would otherwise try C:\Program.exe first.
    let command = format!("\"{}\" service", executable.display());
    HSTRING::from(match mode {
        Mode::Nla => command,
        Mode::WithoutNla => format!("{command} {WITHOUT_NLA}"),
    })
}

/// An open service or service manager.
struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle is open and has no other owner.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

impl Handle {
    fn manager() -> Result<Self> {
        // SAFETY: null names mean the local computer and its default database.
        unsafe { OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS) }.map(Self)
    }

    fn service(&self) -> Result<Option<Self>> {
        // SAFETY: the handle is open and the name is terminated.
        match unsafe { OpenServiceW(self.0, &HSTRING::from(NAME), SERVICE_ALL_ACCESS) } {
            Ok(service) => Ok(Some(Self(service))),
            Err(error) if error.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn create(&self, command: &HSTRING) -> Result<Self> {
        // SAFETY: the handle is open and every string is terminated. Without an account name the
        // service runs as SYSTEM.
        unsafe {
            CreateServiceW(
                self.0,
                &HSTRING::from(NAME),
                w!("WinRDPd remote desktop server"),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                command,
                None,
                None,
                None,
                None,
                None,
            )
        }
        .map(Self)
    }

    fn set_command(&self, command: &HSTRING) -> Result<()> {
        // SAFETY: the handle is open and the command is terminated. Everything else stays.
        unsafe {
            ChangeServiceConfigW(
                self.0,
                ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                SERVICE_START_TYPE(SERVICE_NO_CHANGE),
                SERVICE_ERROR(SERVICE_NO_CHANGE),
                command,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        }
    }

    fn stop(&self) -> std::result::Result<(), Box<dyn Error>> {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: the handle is open and the out pointer is a live local.
        match unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut status) } {
            Err(error) if error.code() != ERROR_SERVICE_NOT_ACTIVE.to_hresult() => {
                Err(error.into())
            }
            _ => self.wait_for(SERVICE_STOPPED),
        }
    }

    fn wait_for(
        &self,
        state: SERVICE_STATUS_CURRENT_STATE,
    ) -> std::result::Result<(), Box<dyn Error>> {
        let start = Instant::now();
        while start.elapsed() < TIMEOUT {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: the handle is open and the out pointer is a live local.
            unsafe { QueryServiceStatus(self.0, &mut status) }?;
            if status.dwCurrentState == state {
                return Ok(());
            }
            sleep(Duration::from_millis(100));
        }
        Err("the service did not change its state in time".into())
    }
}
