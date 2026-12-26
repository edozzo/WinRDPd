//! Synthetic RDP server for interoperability experiments.
//!
//! It listens on loopback only, shows a generated pattern, and discards client input.
//! It reads no desktop content and uses no Windows account.
//!
//! Usage: `cargo run --example synthetic_server -- [PORT]`

mod display;
#[cfg(test)]
mod e2e;
mod server;

use std::error::Error;

/// Differs from 3389 so that it cannot conflict with the Microsoft listener.
const DEFAULT_PORT: u16 = 3390;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn Error>> {
    let port = match std::env::args().nth(1) {
        Some(port) => port.parse()?,
        None => DEFAULT_PORT,
    };
    let password = server::disposable_password()?;
    let mut server = server::build(port, &password, server::NEGOTIATION_TIMEOUT)?;

    println!("address:  127.0.0.1:{port}");
    println!("username: {}", server::USERNAME);
    // The operator needs this value to log in. It is random and dies with the process.
    println!("password: {password}");

    tokio::task::LocalSet::new()
        .run_until(server.rdp.run())
        .await?;
    Ok(())
}
