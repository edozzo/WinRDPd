//! The process of the service that runs as the user at the console, with the rights of that user.
//!
//! It handles what belongs to the user and not to the screen. The clipboard of a client may hold
//! hostile data, which must not reach a process that runs as SYSTEM.

use std::error::Error;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use crate::clipboard;
use crate::ipc::{self, FromSession, ToSession};
use crate::log::set_sink;

pub fn run() -> Result<(), Box<dyn Error>> {
    let (mut orders, output) = crate::standard_pipes()?;
    let output = Mutex::new(output);
    let send = Arc::new(move |message: &FromSession| {
        let mut output = output.lock().unwrap_or_else(PoisonError::into_inner);
        // Without the network process this one is about to end.
        let _ = ipc::send(&mut *output, message);
    });
    // The user may not write to the log of the service.
    let log = Arc::clone(&send);
    set_sink(move |message| log(&FromSession::Log(ipc::shortened(message))));

    clipboard::run(
        move |message| send(&FromSession::Share(message)),
        move |clipboard| {
            thread::spawn(move || {
                // An error means that the network process ended or sent nonsense.
                while let Ok(ToSession::Share(message)) = ipc::receive(&mut orders) {
                    clipboard.pass(message);
                }
                std::process::exit(0);
            });
        },
    )?;
    Ok(())
}
