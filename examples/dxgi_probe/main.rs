//! Local feasibility probe for DXGI desktop duplication.
//!
//! It opens no network connection, and prints metadata only: captured pixels are never
//! printed or stored.
//!
//! Usage: `cargo run --example dxgi_probe -- [--watch SECONDS]`
//!
//! With `--watch`, it reports how capture reacts while someone locks and unlocks the
//! session or changes the display mode.

mod capture;
mod session;
mod watch;

use std::error::Error;
use std::time::Duration;

fn main() -> Result<(), Box<dyn Error>> {
    let mut arguments = std::env::args().skip(1);
    match (arguments.next().as_deref(), arguments.next()) {
        (None, _) => match capture::run()? {
            0 => Err("no output delivered a frame".into()),
            _ => Ok(()),
        },
        (Some("--watch"), Some(seconds)) => Ok(watch::run(Duration::from_secs(seconds.parse()?))?),
        _ => Err("usage: dxgi_probe [--watch SECONDS]".into()),
    }
}
