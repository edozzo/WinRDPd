//! Installs and removes the service. Both need an administrator.

use std::error::Error;
use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_SERVICE_CANNOT_ACCEPT_CTRL, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, ENUM_SERVICE_TYPE, OpenSCManagerW, OpenServiceW,
    QueryServiceStatus, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
    SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_STOP,
    SERVICE_ERROR, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE,
    SERVICE_RUNNING, SERVICE_START_TYPE, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS, StartServiceW,
};
use windows::core::{HSTRING, Result, w};

use super::files;
use super::registration;
use super::relock;
use super::{CONTROL_UNBLOCK, Mode, NAME, START_LIMIT, WITHOUT_NLA};

/// Must lie next to the program that installs.
const LIBRARY: &str = "winrdpd_login.dll";
const TIMEOUT: Duration = Duration::from_secs(15);
const CRASH_PAUSE: Duration = Duration::from_secs(5);
/// After a day without a crash the service counts as sound again.
const CRASH_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);

/// Installs the service or updates its program and mode, and starts it.
pub fn install(mode: Mode) -> std::result::Result<(), Box<dyn Error>> {
    let directory = files::installation()?;
    refuse_link(&directory)?;
    let executable = directory.join("winrdpd.exe");
    let library = directory.join(LIBRARY);
    let manager = Handle::manager()?;
    let existing = manager.service()?;
    fs::create_dir_all(&directory)?;
    let source = std::env::current_exe()?;
    // The installed program can also repair its own service.
    let is_update = !is_same_file(&source, &executable);
    let (new_executable, new_library) = (staged(&executable), staged(&library));
    if is_update {
        // Everything that can go wrong early does so while the old service still runs.
        fs::copy(&source, &new_executable)?;
        fs::copy(source.with_file_name(LIBRARY), &new_library)
            .map_err(|error| format!("cannot copy {LIBRARY}: {error}"))?;
    }
    if let Some(service) = &existing {
        service.stop()?;
    }
    let mut update = Update::default();
    let result = (|| {
        if is_update {
            update.replace(&new_executable, &executable)?;
            update.replace(&new_library, &library)?;
        }
        files::ensure_identity(&directory)?;
        registration::add(&library)?;
        let command = command(&executable, mode);
        let new;
        let service = match &existing {
            Some(service) => {
                service.set_command(&command)?;
                service
            }
            None => {
                new = manager.create(&command)?;
                &new
            }
        };
        service.restart_after_crashes()?;
        service.start()?;
        service.wait_for(SERVICE_RUNNING, START_LIMIT + TIMEOUT)
    })();
    if let (Err(error), Some(service)) = (&result, &existing) {
        // The way in may be this very service, so the old version should run again. Both files
        // belong together.
        let undone = service
            .stop()
            .and_then(|()| Ok(update.undo()?))
            .and_then(|()| Ok(service.start()?));
        return Err(match undone {
            Ok(()) => format!("{error}. The version before runs again."),
            Err(second) => format!("{error}. The version before could not be restored: {second}"),
        }
        .into());
    }
    result
}

/// The files that an update replaced, with the names of their old versions.
#[derive(Default)]
struct Update(Vec<(PathBuf, Option<PathBuf>)>);

impl Update {
    fn replace(&mut self, new: &Path, path: &Path) -> io::Result<()> {
        let old = replace(new, path)?;
        self.0.push((path.to_owned(), old));
        Ok(())
    }

    /// Brings back all old versions.
    fn undo(&mut self) -> io::Result<()> {
        while let Some((path, old)) = self.0.pop() {
            // Not with `set_aside`, which could take the name of the old version. The name of the
            // staged file is free, and the next update overwrites it.
            let new = staged(&path);
            fs::rename(&path, &new)?;
            if let Some(old) = old {
                fs::rename(old, &path)?;
            }
            // Fails while somebody still uses it.
            let _ = fs::remove_file(new);
        }
        Ok(())
    }
}

/// Everything in the directory is replaced or deleted. A link would lead somewhere else.
fn refuse_link(directory: &Path) -> io::Result<()> {
    match fs::symlink_metadata(directory) {
        Ok(data) if data.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 => {
            let text = format!("{} is a link to another place", directory.display());
            Err(io::Error::other(text))
        }
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Lets everybody try to log in again who was blocked after too many failures.
pub fn unblock() -> Result<()> {
    let service = Handle::manager()?
        .service()?
        .ok_or(ERROR_SERVICE_DOES_NOT_EXIST)?;
    let mut status = SERVICE_STATUS::default();
    // SAFETY: the handle is open and the out pointer is a live local.
    unsafe { ControlService(service.0, CONTROL_UNBLOCK, &mut status) }
}

/// Whether Windows lets a service press Ctrl+Alt+Del, which some lock screens ask for.
pub fn can_press_secure_attention() -> bool {
    registration::secure_attention_policy() & 1 != 0
}

fn is_same_file(one: &Path, other: &Path) -> bool {
    // Compares what the paths lead to, because the same path can be written in many ways.
    matches!((fs::canonicalize(one), fs::canonicalize(other)), (Ok(one), Ok(other)) if one == other)
}

fn staged(path: &Path) -> PathBuf {
    path.with_extension("new")
}

/// Puts a new file in the place of one that may be in use. Returns the new name of the old one.
fn replace(new: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    let old = set_aside(path)?;
    fs::rename(new, path).inspect_err(|_| {
        // Better the old one than none.
        if let Some(old) = &old {
            let _ = fs::rename(old, path);
        }
    })?;
    Ok(old)
}

/// Renames a file, because one in use cannot be deleted. Returns the new name if there was one.
fn set_aside(path: &Path) -> io::Result<Option<PathBuf>> {
    if !path.exists() {
        return Ok(None);
    }
    // Earlier ones may still be in use too.
    let old = (0..100)
        .map(|number| path.with_extension(format!("old{number}")))
        .find(|old| !old.exists() || fs::remove_file(old).is_ok())
        .ok_or_else(|| io::Error::other("too many old files are in use"))?;
    fs::rename(path, &old)?;
    Ok(Some(old))
}

/// Deletes a directory, but nothing behind a link. Returns false if files in use stay until the next restart.
fn remove(directory: &Path) -> io::Result<bool> {
    refuse_link(directory)?;
    let mut is_gone = true;
    // Listed first, because files get new names below.
    for entry in fs::read_dir(directory)?.collect::<io::Result<Vec<_>>>()? {
        let path = entry.path();
        if entry.file_type()?.is_dir() {
            is_gone &= remove(&path)?;
        } else if fs::remove_file(&path).is_err() {
            // Under another name, so that the restart does not delete a later installation.
            if let Some(old) = set_aside(&path)? {
                remove_at_restart(&old)?;
            }
            is_gone = false;
        }
    }
    if is_gone {
        retry(|| fs::remove_dir(directory))?;
    } else {
        // Windows leaves it alone if something new is in it by then.
        remove_at_restart(directory)?;
    }
    Ok(is_gone)
}

fn remove_at_restart(path: &Path) -> Result<()> {
    // SAFETY: the path is terminated. No target means deletion.
    unsafe { MoveFileExW(&HSTRING::from(path), None, MOVEFILE_DELAY_UNTIL_REBOOT) }
}

/// Removes the service and everything it stored. Returns false if files in use stay until the next
/// restart.
pub fn uninstall() -> std::result::Result<bool, Box<dyn Error>> {
    // Before anything is removed.
    refuse_link(&files::installation()?)?;
    if let Some(service) = Handle::manager()?.service()? {
        service.stop()?;
        // SAFETY: the handle is open.
        unsafe { DeleteService(service.0) }?;
    }
    registration::remove()?;
    let directory = files::installation()?;
    Ok(!directory.exists() || remove(&directory)?)
}

/// A deleted file stays in its directory until the last program closes it.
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

    /// Lets Windows start the service again if it crashes. A service that reports its own end stays
    /// stopped.
    fn restart_after_crashes(&self) -> Result<()> {
        let mut actions = [SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: CRASH_PAUSE.as_millis() as u32,
        }; 3];
        let failures = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: CRASH_MEMORY.as_secs() as u32,
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
            ..Default::default()
        };
        // SAFETY: the handle is open, and the structure and its actions are live during the call.
        unsafe {
            ChangeServiceConfig2W(
                self.0,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                Some((&raw const failures).cast()),
            )
        }
    }

    fn start(&self) -> Result<()> {
        // SAFETY: the handle is open.
        unsafe { StartServiceW(self.0, None) }
    }

    fn stop(&self) -> std::result::Result<(), Box<dyn Error>> {
        let start = Instant::now();
        // Before it ends, it locks a desktop that a login opened.
        let limit = relock::LONGEST + TIMEOUT;
        loop {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: the handle is open and the out pointer is a live local.
            match unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut status) } {
                Ok(()) => return self.wait_for(SERVICE_STOPPED, limit),
                Err(error) if error.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => {
                    return Ok(());
                }
                // It is just starting, or stopping already.
                Err(error)
                    if error.code() == ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult()
                        && start.elapsed() < limit =>
                {
                    sleep(Duration::from_millis(100));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    fn wait_for(
        &self,
        state: SERVICE_STATUS_CURRENT_STATE,
        limit: Duration,
    ) -> std::result::Result<(), Box<dyn Error>> {
        let start = Instant::now();
        while start.elapsed() < limit {
            let mut status = SERVICE_STATUS::default();
            // SAFETY: the handle is open and the out pointer is a live local.
            unsafe { QueryServiceStatus(self.0, &mut status) }?;
            if status.dwCurrentState == state {
                return Ok(());
            }
            if state == SERVICE_RUNNING && status.dwCurrentState == SERVICE_STOPPED {
                return Err("the service ended. Its log tells why".into());
            }
            sleep(Duration::from_millis(100));
        }
        Err("the service did not change its state in time".into())
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt as _;

    use super::*;

    const SHARE_DELETE: u32 = 4;

    fn directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("winrdpd-{name}-{}", std::process::id()));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn files_in_use_are_replaced_again_and_again() {
        let directory = directory("replace");
        let path = directory.join("a.dll");
        let mut users = Vec::new();
        for content in ["1", "2", "3"] {
            fs::write(staged(&path), content).unwrap();
            replace(&staged(&path), &path).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), content);
            // Like a loaded library: it can be renamed, and its name stays taken.
            let mut options = OpenOptions::new();
            users.push(options.read(true).share_mode(1 | SHARE_DELETE).open(&path));
        }
        // Without a new file the old one stays.
        assert!(replace(&staged(&path), &path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "3");
        drop(users);
        assert!(remove(&directory).unwrap());
        assert!(!directory.exists());
    }

    #[test]
    fn failed_update_brings_back_all_files() {
        let directory = directory("undo");
        let (one, two, new) = (
            directory.join("a.exe"),
            directory.join("b.dll"),
            directory.join("c.dll"),
        );
        for path in [&one, &two] {
            fs::write(path, "old").unwrap();
            fs::write(staged(path), "new").unwrap();
        }
        fs::write(staged(&new), "new").unwrap();
        let mut update = Update::default();
        for path in [&one, &two, &new] {
            update.replace(&staged(path), path).unwrap();
            assert_eq!(fs::read_to_string(path).unwrap(), "new");
        }
        // The next file is missing.
        let missing = directory.join("d.dll");
        assert!(update.replace(&staged(&missing), &missing).is_err());
        update.undo().unwrap();
        for path in [&one, &two] {
            assert_eq!(fs::read_to_string(path).unwrap(), "old");
        }
        assert!(!new.exists());
        assert!(remove(&directory).unwrap());
    }

    #[test]
    fn nothing_behind_a_link_is_deleted() {
        let target = directory("target");
        let precious = target.join("precious.txt");
        fs::write(&precious, "").unwrap();
        let link = target.with_extension("link");
        // Unlike a symbolic link, a junction needs no privilege.
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&link, &target])
            .output();
        assert!(made.unwrap().status.success());
        assert!(refuse_link(&link).is_err() && remove(&link).is_err());
        assert!(refuse_link(&target).is_ok());
        assert!(refuse_link(&target.join("missing")).is_ok());
        assert!(precious.exists());
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(target).unwrap();
    }

    #[test]
    fn the_same_file_is_recognized_in_any_spelling() {
        let directory = directory("spelling");
        let path = directory.join("Program.exe");
        fs::write(&path, "").unwrap();
        let other = PathBuf::from(path.to_str().unwrap().to_uppercase());
        assert!(is_same_file(&path, &other));
        assert!(!is_same_file(&path, &directory.join("missing.exe")));
        assert!(!is_same_file(
            &directory.join("missing.exe"),
            &directory.join("missing.exe")
        ));
        fs::remove_dir_all(directory).unwrap();
    }
}
