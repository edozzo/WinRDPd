//! RDP server for the console of this computer.
//!
//! `serve` shares the desktop of the user who runs it. Its window lives on the main thread and
//! owns every permission, so any failure of that thread fails closed. `install` sets up a service
//! that also works before anybody logged in.

mod account;
mod attempts;
mod capture;
mod clipboard;
mod console;
mod display;
mod form;
#[cfg_attr(not(test), expect(dead_code, reason = "the login library reads"))]
mod handover;
mod input;
mod ipc;
mod log;
mod network;
mod outbox;
mod pointer;
mod server;
mod service;
mod session;
mod share;
mod sound;
mod viewing;
mod window;

use std::error::Error;
use std::fs::File;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::windows::io::AsHandle as _;
use std::sync::mpsc;
use std::thread;

use window::Closed;

/// Every IPv4 interface. The port differs from 3389 so that it cannot conflict with the
/// Microsoft listener.
const ADDRESS: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED), 3390);

const USAGE: &str = "usage: winrdpd [serve | install [without-nla] | unblock | uninstall]";

fn main() -> Result<(), Box<dyn Error>> {
    match std::env::args().nth(1).as_deref() {
        None => {
            println!("winrdpd {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("serve") => serve(),
        Some("install") => {
            let mode = match std::env::args().nth(2).as_deref() {
                None => service::Mode::Nla,
                Some(service::WITHOUT_NLA) => service::Mode::WithoutNla,
                Some(_) => return Err(USAGE.into()),
            };
            service::install::install(mode)?;
            println!("address: {ADDRESS}");
            println!(
                "Log in with a Windows account that is an administrator or a remote desktop user."
            );
            // Opening the firewall is a decision of the administrator.
            println!(
                "\nTo let other computers in:\nnetsh advfirewall firewall add rule name=WinRDPd dir=in action=allow protocol=TCP localport={}",
                ADDRESS.port()
            );
            if !service::install::can_press_secure_attention() {
                println!(
                    "\nWARNING: Windows does not let services press Ctrl+Alt+Del on this computer. Logins fail where the lock screen asks for it. The policy \"Disable or enable software Secure Attention Sequence\" (SoftwareSASGeneration) must include services."
                );
            }
            Ok(())
        }
        Some("unblock") => Ok(service::install::unblock()?),
        Some("uninstall") => {
            if !service::install::uninstall()? {
                println!("Some files are still in use. Windows deletes them at the next restart.");
            }
            Ok(())
        }
        // The remaining ones are only for the service manager and the service.
        Some("service") => {
            log_to_file()?;
            Ok(service::dispatch()?)
        }
        Some("console") => {
            log_to_file()?;
            console::run()
        }
        Some("network") => {
            log_panics();
            network::run(ADDRESS)
        }
        Some("session") => {
            log_panics();
            session::run()
        }
        Some("lock") => session::lock(),
        Some(_) => Err(USAGE.into()),
    }
}

fn print_login(password: &str) {
    println!("address:  {ADDRESS}");
    println!("username: {}", server::USERNAME);
    // The operator needs this value to log in. It is random and dies with the process.
    println!("password: {password}");
}

fn log_to_file() -> io::Result<()> {
    let path = service::files::log_file(&service::files::own_directory()?);
    log::set_sink(log::file_sink(path));
    log_panics();
    Ok(())
}

/// A process of the service has no console. The message is left out, because it may hold data.
fn log_panics() {
    std::panic::set_hook(Box::new(|panic| {
        log::log(&format!("panic at {:?}", panic.location()));
    }));
}

/// The pipes that connect a process of the service to the others.
fn standard_pipes() -> io::Result<(File, File)> {
    let input = io::stdin().as_handle().try_clone_to_owned()?;
    let output = io::stdout().as_handle().try_clone_to_owned()?;
    Ok((input.into(), output.into()))
}

fn serve() -> Result<(), Box<dyn Error>> {
    let password = server::disposable_password()?;
    print_login(&password);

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
