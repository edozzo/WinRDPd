//! Can a service show and control the console before anyone logs in, without TermService?
//!
//! Local experiment. It opens no network connection. It must be installed as a service that
//! runs as SYSTEM, and removed afterwards. It stops by itself after [`service::LIFETIME`].
//!
//! The service starts a helper in the session that owns the console. The helper follows the
//! desktop that receives input, captures it, and obeys `command.txt` next to the executable.
//! Only administrators may be able to write to that directory.

#[path = "../../src/capture.rs"]
#[allow(dead_code, reason = "the server uses the rest")]
mod capture;
mod helper;
#[path = "../../src/input.rs"]
#[allow(dead_code, reason = "the server uses the rest")]
mod input;
mod service;
#[path = "../../src/viewing.rs"]
#[allow(dead_code, reason = "the server uses the rest")]
mod viewing;

use std::error::Error;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::SystemTime;

fn main() -> Result<(), Box<dyn Error>> {
    match std::env::args().nth(1).as_deref() {
        Some("service") => Ok(service::dispatch()?),
        Some("helper") => {
            let result = helper::run();
            log(&format!("helper ended: {result:?}"));
            Ok(result?)
        }
        _ => Err("this program only runs as a service, see the module documentation".into()),
    }
}

fn directory() -> std::io::Result<PathBuf> {
    let mut path = std::env::current_exe()?;
    path.pop();
    Ok(path)
}

/// Appends a line to `log.txt`. A service has no console to report to.
fn log(line: &str) {
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let write = || -> std::io::Result<()> {
        let path = directory()?.join("log.txt");
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(
            file,
            "{:.3} [{}] {line}",
            now.as_secs_f64(),
            std::process::id()
        )
    };
    // Nothing else can report this failure.
    let _ = write();
}
