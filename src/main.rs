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
mod hardening;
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
use std::os::windows::fs::OpenOptionsExt as _;
use std::os::windows::io::AsHandle as _;
use std::sync::mpsc;
use std::thread;

use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;

use input::Control;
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
                "\nTo let other computers of this subnet in (or name addresses in remoteip):\nnetsh advfirewall firewall add rule name=WinRDPd dir=in action=allow protocol=TCP localport={} remoteip=LocalSubnet",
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

/// The random part of a name follows. See `service::channel`.
const PIPE_PREFIX: &str = r"\\.\pipe\WinRDPd-";

/// The pipes of a process that the service started in another session.
fn argument_pipes() -> io::Result<(File, File)> {
    named_pipes(&std::env::args().nth(2).unwrap_or_default())
}

fn named_pipes(name: &str) -> io::Result<(File, File)> {
    // Nothing but the names that the service makes.
    if name.len() != 32 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut options = File::options();
    // The other side must not act with the rights of this process.
    options.security_qos_flags(SECURITY_IDENTIFICATION.0);
    let orders = options
        .clone()
        .read(true)
        .open(format!("{PIPE_PREFIX}{name}-in"))?;
    let answers = options
        .write(true)
        .open(format!("{PIPE_PREFIX}{name}-out"))?;
    Ok((orders, answers))
}

/// The pipes that connect the network process to the service, which run in the same session.
fn standard_pipes() -> io::Result<(File, File)> {
    let input = io::stdin().as_handle().try_clone_to_owned()?;
    let output = io::stdout().as_handle().try_clone_to_owned()?;
    Ok((input.into(), output.into()))
}

fn serve() -> Result<(), Box<dyn Error>> {
    let password = server::disposable_password()?;
    print_login(&password);

    let (requests, incoming) = mpsc::channel();
    let control = Control::new(input::send);
    let server = thread::spawn({
        let control = control.clone();
        move || server::run(ADDRESS, password, requests, control)
    });
    match window::run(incoming)? {
        // Leaving main ends the server thread and closes its connections.
        Closed::ByUser => {
            // Nobody else would release the keys that the viewer holds.
            control.end();
            Ok(())
        }
        Closed::ServerStopped => match server.join() {
            Ok(result) => Ok(result?),
            Err(_) => Err("the server thread panicked".into()),
        },
    }
}
