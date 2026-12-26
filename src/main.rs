//! RDP server for the desktop of the user who runs it.
//!
//! The window lives on the main thread and owns every permission. The server runs on its
//! own thread and can only ask. Dropping a permission ends the viewing, so any failure of
//! the window thread fails closed.

mod capture;
mod input;
mod server;
mod viewing;
mod window;

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::mpsc;
use std::thread;

use window::Closed;

/// Every IPv4 interface. The port differs from 3389 so that it cannot conflict with the
/// Microsoft listener.
const ADDRESS: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED), 3390);

fn main() -> Result<(), Box<dyn Error>> {
    match std::env::args().nth(1).as_deref() {
        None => {
            println!("winrdpd {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("serve") => serve(),
        Some(_) => Err("usage: winrdpd [serve]".into()),
    }
}

fn serve() -> Result<(), Box<dyn Error>> {
    let password = server::disposable_password()?;
    println!("address:  {ADDRESS}");
    println!("username: {}", server::USERNAME);
    // The operator needs this value to log in. It is random and dies with the process.
    println!("password: {password}");

    let (requests, incoming) = mpsc::channel();
    let server = thread::spawn(move || server::run(ADDRESS, password, requests));
    match window::run(incoming)? {
        // Leaving main ends the server thread and closes its connections.
        Closed::ByUser => Ok(()),
        Closed::ServerStopped => match server.join() {
            Ok(result) => Ok(result?),
            Err(_) => Err("the server thread panicked".into()),
        },
    }
}
