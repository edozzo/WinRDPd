//! Installs and removes the service. Both need an administrator.

use std::error::Error;
use std::fs;
use std::io;
use std::os::windows::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_INVALID_DATA, ERROR_SERVICE_CANNOT_ACCEPT_CTRL, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_NOT_ACTIVE,
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, ENUM_SERVICE_TYPE, OpenSCManagerW, OpenServiceW,
    QUERY_SERVICE_CONFIGW, QueryServiceConfigW, QueryServiceStatus, SC_ACTION, SC_ACTION_RESTART,
    SC_HANDLE, SC_MANAGER_ALL_ACCESS, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
    SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_STOP, SERVICE_DISABLED, SERVICE_ERROR,
    SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE, SERVICE_RUNNING,
    SERVICE_START_TYPE, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STOP_PENDING,
    SERVICE_STOPPED, SERVICE_WIN32_OWN_PROCESS, StartServiceW,
};
use windows::core::{Error as WindowsError, HSTRING, Result, w};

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
pub fn install(mode: Mode) -> Outcome<()> {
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
    let replace_files = |update: &mut Update| {
        if is_update {
            update.replace(&new_executable, &executable)?;
            update.replace(&new_library, &library)?;
        }
        files::ensure_identity(&directory)?;
        Ok(registration::add(&library)?)
    };
    let command = command(&executable, mode);
    match &existing {
        Some(service) => change(service, command, replace_files),
        None => {
            replace_files(&mut Update::default())?;
            let service = manager.create(&command)?;
            service.restart_after_crashes()?;
            Managed::start(&service)
        }
    }
}

type Outcome<T> = std::result::Result<T, Box<dyn Error>>;

/// What an update changes about the service itself. The command line holds the mode, and so
/// whether clients need NLA.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Settings {
    command: HSTRING,
    start: SERVICE_START_TYPE,
}

/// What an update needs from the installed service. Tests replace it.
trait Managed {
    fn settings(&self) -> Outcome<Settings>;
    fn configure(&self, settings: &Settings) -> Outcome<()>;
    fn is_running(&self) -> Outcome<bool>;
    /// Returns once it stopped, also if it did not run.
    fn stop(&self) -> Outcome<()>;
    /// Returns once clients can connect.
    fn start(&self) -> Outcome<()>;
}

/// Brings files and settings of the installed service to a new version, or both back.
fn change(
    service: &impl Managed,
    command: HSTRING,
    replace_files: impl FnOnce(&mut Update) -> Outcome<()>,
) -> Outcome<()> {
    // Asked first, because nobody could restore what is not known.
    let before = service.settings()?;
    let was_running = service.is_running()?;
    let after = Settings {
        command,
        // Whoever installs wants the service to run. Any other choice of the administrator stays.
        start: if before.start == SERVICE_DISABLED {
            SERVICE_AUTO_START
        } else {
            before.start
        },
    };
    if let Err(error) = service.stop() {
        // It may have stopped after the limit.
        let second = if was_running {
            service.start().err()
        } else {
            None
        };
        return Err(match second {
            None => format!("{error}. Nothing was changed."),
            Some(second) => {
                format!("{error}. Nothing was changed. The service could not be started: {second}")
            }
        }
        .into());
    }
    let mut update = Update::default();
    let result = replace_files(&mut update)
        .and_then(|()| service.configure(&after))
        .and_then(|()| service.start());
    let Err(error) = result else {
        return Ok(());
    };
    // The way in may be this very service, so the old version should run again.
    Err(match roll_back(service, &before, &mut update) {
        Err(second) => format!("{error}. The version before could not be restored: {second}"),
        Ok(()) if !was_running => {
            format!("{error}. The version before is back, and stopped as it was.")
        }
        Ok(()) => match service.start() {
            Ok(()) => format!("{error}. The version before runs again."),
            Err(second) => {
                format!("{error}. The version before is back but does not run: {second}")
            }
        },
    }
    .into())
}

/// Restores files and settings, and leaves the service stopped. If anything fails, the service is
/// disabled: Windows would otherwise start it with the next restart, perhaps with files that do not
/// belong together, or without NLA although that was never wanted.
fn roll_back(service: &impl Managed, before: &Settings, update: &mut Update) -> Outcome<()> {
    // Each step counts for itself, so a failed one does not keep back the others.
    let steps = [
        ("stop", service.stop()),
        ("settings", service.configure(before)),
        ("files", update.undo().map_err(Into::into)),
    ];
    let mut failures: Vec<_> = steps
        .into_iter()
        .filter_map(|(step, result)| Some(format!("{step}: {}", result.err()?)))
        .collect();
    if failures.is_empty() {
        return Ok(());
    }
    let disabled = Settings {
        start: SERVICE_DISABLED,
        ..before.clone()
    };
    failures.push(match service.configure(&disabled) {
        Ok(()) => "the service is disabled until the next installation. Stop it if it still runs"
            .to_owned(),
        Err(error) => format!(
            "WARNING: the service could not be disabled and may start with the wrong mode: {error}"
        ),
    });
    Err(failures.join("; ").into())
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
pub fn uninstall() -> Outcome<bool> {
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

    fn state(&self) -> Result<SERVICE_STATUS_CURRENT_STATE> {
        let mut status = SERVICE_STATUS::default();
        // SAFETY: the handle is open and the out pointer is a live local.
        unsafe { QueryServiceStatus(self.0, &mut status) }?;
        Ok(status.dwCurrentState)
    }

    fn wait_for(&self, state: SERVICE_STATUS_CURRENT_STATE, limit: Duration) -> Outcome<()> {
        let start = Instant::now();
        while start.elapsed() < limit {
            let current = self.state()?;
            if current == state {
                return Ok(());
            }
            if state == SERVICE_RUNNING && current == SERVICE_STOPPED {
                return Err("the service ended. Its log tells why".into());
            }
            sleep(Duration::from_millis(100));
        }
        Err("the service did not change its state in time".into())
    }
}

impl Managed for Handle {
    fn settings(&self) -> Outcome<Settings> {
        // Windows never needs more than 8 KiB. Elements of u64 satisfy the alignment.
        let mut buffer = [0_u64; 1024];
        let mut needed = 0;
        let config = buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
        // SAFETY: the handle is open, and the buffer is writable for the given number of bytes and
        // aligned. After the successful call it holds the structure and the strings it points to.
        unsafe {
            QueryServiceConfigW(
                self.0,
                Some(config),
                size_of_val(&buffer) as u32,
                &mut needed,
            )?;
            let config = &*config;
            if config.lpBinaryPathName.is_null() {
                return Err(WindowsError::from(ERROR_INVALID_DATA).into());
            }
            Ok(Settings {
                command: config.lpBinaryPathName.to_hstring(),
                start: config.dwStartType,
            })
        }
    }

    fn configure(&self, settings: &Settings) -> Outcome<()> {
        // SAFETY: the handle is open and the command is terminated. Everything else stays.
        unsafe {
            ChangeServiceConfigW(
                self.0,
                ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                settings.start,
                SERVICE_ERROR(SERVICE_NO_CHANGE),
                &settings.command,
                None,
                None,
                None,
                None,
                None,
                None,
            )
        }?;
        Ok(self.restart_after_crashes()?)
    }

    fn is_running(&self) -> Outcome<bool> {
        let state = self.state()?;
        Ok(state != SERVICE_STOPPED && state != SERVICE_STOP_PENDING)
    }

    fn stop(&self) -> Outcome<()> {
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

    fn start(&self) -> Outcome<()> {
        // SAFETY: the handle is open.
        unsafe { StartServiceW(self.0, None) }?;
        self.wait_for(SERVICE_RUNNING, START_LIMIT + TIMEOUT)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt as _;

    use windows::Win32::System::Services::{SC_MANAGER_CONNECT, SERVICE_QUERY_CONFIG};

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

    /// A service whose calls fail when their turn comes.
    struct Fake {
        settings: RefCell<Settings>,
        is_running: Cell<bool>,
        calls: RefCell<Vec<&'static str>>,
        /// The numbers of the calls that fail, counted from 0.
        failing: Vec<usize>,
    }

    impl Fake {
        fn new(start: SERVICE_START_TYPE, is_running: bool, failing: &[usize]) -> Self {
            Self {
                settings: RefCell::new(Settings {
                    command: command(Path::new("winrdpd.exe"), Mode::Nla),
                    start,
                }),
                is_running: Cell::new(is_running),
                calls: RefCell::default(),
                failing: failing.to_vec(),
            }
        }

        fn call(&self, name: &'static str) -> Outcome<()> {
            let mut calls = self.calls.borrow_mut();
            calls.push(name);
            if self.failing.contains(&(calls.len() - 1)) {
                return Err(format!("test {name}").into());
            }
            Ok(())
        }
    }

    impl Managed for Fake {
        fn settings(&self) -> Outcome<Settings> {
            Ok(self.settings.borrow().clone())
        }

        fn configure(&self, settings: &Settings) -> Outcome<()> {
            self.call("configure")?;
            self.settings.replace(settings.clone());
            Ok(())
        }

        fn is_running(&self) -> Outcome<bool> {
            Ok(self.is_running.get())
        }

        fn stop(&self) -> Outcome<()> {
            self.call("stop")?;
            self.is_running.set(false);
            Ok(())
        }

        fn start(&self) -> Outcome<()> {
            self.call("start")?;
            self.is_running.set(true);
            Ok(())
        }
    }

    /// Updates from NLA to the mode without it. Returns the error and what the program file holds.
    fn weaken(service: &Fake, name: &str, fails: bool) -> (Option<String>, String) {
        let directory = directory(name);
        let path = directory.join("a.exe");
        fs::write(&path, "old").unwrap();
        fs::write(staged(&path), "new").unwrap();
        let new = command(Path::new("winrdpd.exe"), Mode::WithoutNla);
        let result = change(service, new, |update| {
            update.replace(&staged(&path), &path)?;
            if fails {
                return Err("test files".into());
            }
            Ok(())
        });
        let content = fs::read_to_string(&path).unwrap();
        fs::remove_dir_all(directory).unwrap();
        (result.err().map(|error| error.to_string()), content)
    }

    #[test]
    fn successful_update_changes_files_and_mode() {
        let service = Fake::new(SERVICE_AUTO_START, true, &[]);
        assert_eq!(weaken(&service, "good", false), (None, "new".to_owned()));
        let settings = service.settings().unwrap();
        assert!(settings.command.to_string().ends_with(WITHOUT_NLA));
        assert!(service.is_running.get());
    }

    #[test]
    fn failed_update_never_leaves_the_weaker_mode() {
        let before = Fake::new(SERVICE_AUTO_START, true, &[]).settings().unwrap();
        // The calls of an update are stop, configure and start. If none of them fails, the files do.
        for (name, failing) in [("configure", Some(1)), ("start", Some(2)), ("files", None)] {
            let failing: Vec<_> = failing.into_iter().collect();
            let service = Fake::new(SERVICE_AUTO_START, true, &failing);
            let (error, content) = weaken(&service, name, failing.is_empty());
            let error = error.unwrap();
            assert!(error.contains(&format!("test {name}")), "{error}");
            assert!(error.ends_with("The version before runs again."), "{error}");
            assert_eq!(service.settings().unwrap(), before, "{name}");
            assert_eq!(content, "old", "{name}");
            assert!(service.is_running.get(), "{name}");
        }
    }

    #[test]
    fn service_that_does_not_stop_keeps_everything() {
        let service = Fake::new(SERVICE_AUTO_START, true, &[0]);
        let before = service.settings().unwrap();
        let (error, content) = weaken(&service, "stop", false);
        assert_eq!(error.unwrap(), "test stop. Nothing was changed.");
        assert_eq!(content, "old");
        assert_eq!(service.settings().unwrap(), before);
        assert_eq!(*service.calls.borrow(), ["stop", "start"]);
    }

    #[test]
    fn failed_update_starts_no_service_that_was_stopped() {
        let service = Fake::new(SERVICE_DISABLED, false, &[2]);
        let (error, content) = weaken(&service, "stopped", false);
        assert!(error.unwrap().ends_with("stopped as it was."));
        assert_eq!(content, "old");
        assert_eq!(service.settings().unwrap().start, SERVICE_DISABLED);
        assert_eq!(
            *service.calls.borrow(),
            ["stop", "configure", "start", "stop", "configure"]
        );
    }

    #[test]
    fn incomplete_rollback_leaves_the_service_disabled() {
        // The start fails, then one step of the way back: 3 is stop, 4 is configure.
        for step in [3, 4] {
            let service = Fake::new(SERVICE_AUTO_START, true, &[2, step]);
            let (error, content) = weaken(&service, &format!("step{step}"), false);
            let error = error.unwrap();
            assert!(error.contains("could not be restored"), "{error}");
            assert!(error.contains("is disabled"), "{error}");
            let settings = service.settings().unwrap();
            assert_eq!(settings.start, SERVICE_DISABLED);
            assert!(!settings.command.to_string().ends_with(WITHOUT_NLA));
            // The other steps were still done.
            assert_eq!(content, "old");
            assert_ne!(service.calls.borrow().last(), Some(&"start"));
        }
        // Not even that works, which the administrator must learn.
        let service = Fake::new(SERVICE_AUTO_START, true, &[2, 4, 5]);
        let (error, _) = weaken(&service, "nothing", false);
        assert!(error.unwrap().contains("WARNING"));
    }

    /// Only reads, and only about a service that every Windows has.
    #[test]
    fn settings_of_a_real_service_are_found() {
        // SAFETY: null names mean the local computer and its default database.
        let manager = Handle(unsafe { OpenSCManagerW(None, None, SC_MANAGER_CONNECT) }.unwrap());
        // SAFETY: the handle is open and the name is static.
        let service =
            unsafe { OpenServiceW(manager.0, w!("EventLog"), SERVICE_QUERY_CONFIG) }.unwrap();
        let settings = Handle(service).settings().unwrap();
        let command = settings.command.to_string().to_lowercase();
        assert!(command.contains("svchost.exe"), "{command}");
        assert_eq!(settings.start, SERVICE_AUTO_START);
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
