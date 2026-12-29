//! The process of the service that runs as the user at the console, with the rights of that user.
//!
//! It handles what belongs to the user and not to the screen. The clipboard of a client may hold
//! hostile data, which must not reach a process that runs as SYSTEM.

use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use windows::Win32::System::Shutdown::LockWorkStation;

use crate::clipboard;
use crate::ipc::{self, FromSession, ToSession};
use crate::log::set_sink;
use crate::sound::{self, Switch};

/// Locks the desktop. Windows accepts that only from a program of the user.
#[allow(unsafe_code, reason = "locking is only reachable through FFI")]
pub fn lock() -> Result<(), Box<dyn Error>> {
    // SAFETY: the function has no preconditions.
    Ok(unsafe { LockWorkStation() }?)
}

pub fn run() -> Result<(), Box<dyn Error>> {
    let (mut orders, output) = crate::argument_pipes()?;
    let output = Mutex::new(output);
    let send = Arc::new(move |message: &FromSession| {
        let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
        // Without the network process this one is about to end.
        let _ = ipc::send(&mut *output, message);
    });
    // The user may not write to the log of the service.
    let log = Arc::clone(&send);
    set_sink(move |message| log(&FromSession::Log(ipc::shortened(message))));

    let switch = Switch::default();
    let samples = Arc::clone(&send);
    sound::start(switch.clone(), move |block| {
        samples(&FromSession::Sound(block))
    });

    clipboard::run(
        move |message| send(&FromSession::Share(message)),
        move |clipboard| {
            thread::spawn(move || {
                // An error means that the network process ended or sent nonsense.
                while let Ok(message) = ipc::receive(&mut orders) {
                    match message {
                        ToSession::Share(message) => clipboard.pass(message),
                        ToSession::Listen(on) => switch.turn(on),
                    }
                }
                std::process::exit(0);
            });
        },
    )?;
    Ok(())
}
