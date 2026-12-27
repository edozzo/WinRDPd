//! The console helper of the service. It runs as SYSTEM in the console session, shows the desktop
//! that receives input and passes input to it. That includes the login screen and UAC prompts.
//!
//! It takes orders from the network process, which may be hostile. All it can be told is to
//! capture, to send input and to change the resolution, which is what a client may do anyway.

#![allow(unsafe_code, reason = "desktops are only reachable through FFI")]

use std::error::Error;
use std::fs::File;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::core::Result;

use crate::capture::{self, Changes, Duplicator, FRAME_INTERVAL};
use crate::display;
use crate::input::{self, Down};
use crate::ipc::{self, FromConsole, ToConsole};
use crate::log::log;

/// Every specific right of a desktop.
const ALL_DESKTOP_RIGHTS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x01FF);
const RETRY: Duration = Duration::from_millis(50);

pub fn run() -> std::result::Result<(), Box<dyn Error>> {
    let (orders, output) = crate::argument_pipes()?;
    let (switch, switches) = channel();
    thread::spawn(move || {
        obey(orders, &switch);
        // The capture may be stuck on a pipe that nobody reads.
        std::process::exit(0);
    });
    Ok(show(output, &switches)?)
}

/// Returns when the network process ended or sent nonsense.
fn obey(mut orders: File, switch: &Sender<bool>) {
    let mut desktop = InputDesktop::default();
    let mut down = Down::default();
    loop {
        match ipc::receive(&mut orders) {
            Ok(ToConsole::Capture(on)) => {
                let _ = switch.send(on);
            }
            Ok(ToConsole::Input(actions)) => {
                // Between two desktops there is nothing that could receive the input.
                if desktop.follow().is_ok() {
                    down.watch(&actions);
                    input::send(&actions);
                }
            }
            Ok(ToConsole::Fit(width, height)) => {
                let result = desktop.follow().map_err(|error| error.to_string());
                if let Err(error) = result.and_then(|_| display::fit(width, height)) {
                    log(&format!("the resolution stays: {error}"));
                }
            }
            Err(_) => {
                // The network process may have ended while the client held a key.
                if desktop.follow().is_ok() {
                    input::send(&down.release());
                }
                return;
            }
        }
    }
}

fn show(mut output: File, switches: &Receiver<bool>) -> std::io::Result<()> {
    let mut desktop = InputDesktop::default();
    let mut capturing = false;
    let mut duplicator: Option<Duplicator> = None;
    let mut last_error = None;
    let mut size = None;
    let mut monitors = Vec::new();
    loop {
        let wait = if capturing { Duration::ZERO } else { RETRY };
        match switches.recv_timeout(wait) {
            Ok(on) => {
                capturing = on;
                // A new viewer needs a complete image.
                duplicator = None;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }

        let result = desktop.follow().and_then(|changed| {
            if changed {
                duplicator = None;
            }
            let new_size = display::size()?;
            // Another monitor may have come, which no duplicator watches yet. The size does not tell,
            // because the new one may fit into the area of the others.
            let new_monitors = display::monitors();
            if monitors != new_monitors {
                duplicator = None;
                monitors = new_monitors;
            }
            if !capturing {
                return Ok((new_size, Changes::default()));
            }
            let changes = match &duplicator {
                Some(duplicator) => duplicator.next()?,
                None => {
                    duplicator = Some(Duplicator::new()?);
                    Changes {
                        image: Some(capture::snapshot()?),
                        pointer: None,
                    }
                }
            };
            Ok((new_size, changes))
        });
        match result {
            Ok((new_size, changes)) => {
                last_error = None;
                if size.replace(new_size) != Some(new_size) {
                    ipc::send(&mut output, &FromConsole::Size(new_size.0, new_size.1))?;
                }
                if let Some(pointer) = changes.pointer {
                    ipc::send(&mut output, &FromConsole::Pointer(pointer))?;
                }
                if let Some(frame) = changes.image {
                    ipc::send(&mut output, &FromConsole::Image(frame))?;
                    thread::sleep(FRAME_INTERVAL);
                }
            }
            // Normal while Windows changes the desktop or the resolution.
            Err(error) => {
                duplicator = None;
                if last_error.replace(error.code()) != Some(error.code()) {
                    log(&format!("no image: {error}"));
                }
                thread::sleep(RETRY);
            }
        }
    }
}

/// The desktop of the current thread, which must not own windows.
#[derive(Default)]
struct InputDesktop(Option<(HDESK, String)>);

impl InputDesktop {
    /// Moves the thread to the desktop that receives input. Returns whether it changed.
    fn follow(&mut self) -> Result<bool> {
        let new = Desktop::with_input()?;
        let name = new.name()?;
        if self.0.as_ref().is_some_and(|(_, current)| *current == name) {
            return Ok(false);
        }
        // SAFETY: the handle is open.
        unsafe { SetThreadDesktop(new.0) }?;
        let handle = new.0;
        // The thread uses the handle from now on.
        std::mem::forget(new);
        if let Some((old, _)) = self.0.replace((handle, name)) {
            // SAFETY: this thread was the only user of the old handle.
            let _ = unsafe { CloseDesktop(old) };
        }
        Ok(true)
    }
}

/// An open desktop that no thread uses.
struct Desktop(HDESK);

impl Desktop {
    fn with_input() -> Result<Self> {
        // SAFETY: the function has no preconditions.
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, ALL_DESKTOP_RIGHTS) }.map(Self)
    }

    fn name(&self) -> Result<String> {
        let mut name = [0_u16; 64];
        // SAFETY: the handle is open and the buffer is writable for the given number of bytes.
        unsafe {
            GetUserObjectInformationW(
                HANDLE(self.0.0),
                UOI_NAME,
                Some(name.as_mut_ptr().cast()),
                size_of_val(&name) as u32,
                None,
            )
        }?;
        let text = name.split(|unit| *unit == 0).next().unwrap_or_default();
        Ok(String::from_utf16_lossy(text))
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: the handle is open and no thread uses it.
        let _ = unsafe { CloseDesktop(self.0) };
    }
}
