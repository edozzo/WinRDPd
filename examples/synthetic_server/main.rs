//! Synthetic RDP server for interoperability experiments.
//!
//! It listens on loopback only, shows a generated pattern, and discards client input.
//! It reads no desktop content.
//!
//! Usage: `cargo run --example synthetic_server -- [--windows-account]`
//!
//! By default it prints a disposable login. With `--windows-account` it admits only the
//! Windows account that runs it.

#[path = "../../src/account.rs"]
#[allow(dead_code, reason = "the service uses the rest")]
mod account;
mod display;
#[cfg(test)]
mod e2e;
mod server;
mod windows_auth;

use std::error::Error;
use std::sync::Arc;

use server::Authentication;
use windows_auth::SingleAccountPolicy;

/// Differs from 3389 so that it cannot conflict with the Microsoft listener.
const PORT: u16 = 3390;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    println!("address:  127.0.0.1:{PORT}");
    let authentication = match std::env::args().nth(1).as_deref() {
        None => {
            let password = server::disposable_password()?;
            println!("username: {}", server::USERNAME);
            // The operator needs this value to log in. It is random and dies with the process.
            println!("password: {password}");
            Authentication::Disposable(password)
        }
        Some("--windows-account") => {
            println!("log in with the Windows account that runs this server");
            Authentication::Windows(Arc::new(SingleAccountPolicy {
                allowed: windows_auth::current_user()?,
            }))
        }
        Some(argument) => return Err(format!("unknown argument: {argument}").into()),
    };
    let mut server = server::build(PORT, authentication, server::NEGOTIATION_TIMEOUT)?;

    tokio::task::LocalSet::new()
        .run_until(server.rdp.run())
        .await?;
    Ok(())
}
