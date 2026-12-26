//! Runs in the console session as SYSTEM, and follows the desktop that receives input.

#![allow(unsafe_code, reason = "desktops are only reachable through FFI")]

use std::error::Error;
use std::fs;
use std::thread::sleep;
use std::time::Duration;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, GetUserObjectInformationW, HDESK,
    OpenInputDesktop, SetThreadDesktop, UOI_NAME,
};
use windows::Win32::UI::WindowsAndMessaging::{MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW};
use windows::core::{HRESULT, HSTRING, w};

use crate::capture::{Duplicator, Frame};
use crate::input::{Action, Held, send};
use crate::{directory, log};

/// Every specific right of a desktop.
const ALL_DESKTOP_RIGHTS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(0x01FF);

pub fn run() -> Result<(), Box<dyn Error>> {
    let mut current: Option<(HDESK, String)> = None;
    let mut duplicator: Option<Duplicator> = None;
    let mut last_error: Option<HRESULT> = None;
    let mut last_frame: Option<Frame> = None;
    let mut frames = 0_u32;
    loop {
        let (desktop, name) = input_desktop()?;
        if current
            .as_ref()
            .is_some_and(|(_, current)| *current == name)
        {
            // SAFETY: this handle was just opened and nothing uses it.
            unsafe { CloseDesktop(desktop) }?;
        } else {
            log(&format!(
                "desktop {name}, {frames} images from the previous one"
            ));
            (duplicator, last_frame, last_error, frames) = (None, None, None, 0);
            // SAFETY: the handle is open and this thread has no windows. A failure ends the
            // helper, and the service starts another one.
            unsafe { SetThreadDesktop(desktop) }?;
            if let Some((old, _)) = current.replace((desktop, name)) {
                // SAFETY: no thread uses the old desktop any more.
                unsafe { CloseDesktop(old) }?;
            }
        }

        let result = match &duplicator {
            None => Duplicator::primary().map(|new| duplicator = Some(new)),
            Some(active) => active.next_frame().map(|frame| {
                if let Some(frame) = frame {
                    if frames == 0 {
                        log(&format!(
                            "first image {}x{} blank={}",
                            frame.width,
                            frame.height,
                            is_blank(&frame)
                        ));
                    }
                    frames += 1;
                    last_frame = Some(frame);
                }
            }),
        };
        if let Err(error) = result {
            duplicator = None;
            if last_error != Some(error.code()) {
                log(&format!("no capture: {error}"));
                last_error = Some(error.code());
            }
            sleep(Duration::from_millis(100));
        }

        let path = directory()?.join("command.txt");
        if let Ok(commands) = fs::read_to_string(&path) {
            fs::remove_file(&path)?;
            for command in commands.lines() {
                // Not the arguments, which may be a password.
                let name = command.split(' ').next().unwrap_or_default();
                // Test input must never reach a desktop that somebody is using.
                if let Some(wanted) = command.strip_prefix("only ") {
                    if current
                        .as_ref()
                        .is_some_and(|(_, current)| current == wanted)
                    {
                        continue;
                    }
                    log(&format!("skipped the commands meant for {wanted}"));
                    break;
                }
                let done = obey(command, last_frame.as_ref());
                log(&format!(
                    "command {name}: {}",
                    if done.is_some() { "done" } else { "failed" }
                ));
            }
        }
    }
}

fn input_desktop() -> windows::core::Result<(HDESK, String)> {
    // SAFETY: the function has no preconditions. The caller closes the handle.
    let desktop = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, ALL_DESKTOP_RIGHTS) }?;
    let mut name = [0_u16; 64];
    let mut size = 0;
    // SAFETY: the buffer is writable for the given number of bytes.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            Some(&mut size),
        )
    }?;
    let length = name
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(name.len());
    Ok((desktop, String::from_utf16_lossy(&name[..length])))
}

fn is_blank(frame: &Frame) -> bool {
    frame
        .pixels
        .chunks(4)
        .all(|pixel| pixel == &frame.pixels[..4])
}

/// Besides `only DESKTOP`, which skips the rest on any other desktop: `shot NAME`,
/// `key SCANCODE`, `text CHARACTERS` `click X Y` or `message TEXT`.
fn obey(command: &str, frame: Option<&Frame>) -> Option<()> {
    let (name, argument) = command.split_once(' ')?;
    match name {
        "shot" => fs::write(directory().ok()?.join(argument), bmp(frame?)).ok(),
        "key" => {
            let code = u8::from_str_radix(argument, 16).ok()?;
            press(Held::Key {
                code,
                extended: false,
            });
            Some(())
        }
        "text" => {
            for unit in argument.encode_utf16() {
                press(Held::Unicode(unit));
                sleep(Duration::from_millis(10));
            }
            Some(())
        }
        "click" => {
            let (x, y) = argument.split_once(' ')?;
            let frame = frame?;
            let scale = |value: &str, length: u32| {
                Some((value.parse::<i32>().ok()? * 65536 + 32768) / i32::try_from(length).ok()?)
            };
            send(&[Action::MoveTo(
                scale(x, frame.width)?,
                scale(y, frame.height)?,
            )]);
            sleep(Duration::from_millis(50));
            press(Held::Left);
            Some(())
        }
        "message" => {
            show(argument.to_owned());
            Some(())
        }
        _ => None,
    }
}

/// Shows a message on the current desktop until someone closes it.
fn show(text: String) {
    std::thread::spawn(move || {
        let shown = input_desktop().and_then(|(desktop, _)| {
            // SAFETY: the handle is open and stays open, and this new thread has no windows.
            unsafe { SetThreadDesktop(desktop) }
        });
        if shown.is_ok() {
            // SAFETY: the strings outlive the call, which returns when the message is closed.
            unsafe {
                MessageBoxW(
                    None,
                    &HSTRING::from(text),
                    w!("WinRDPd"),
                    MB_TOPMOST | MB_SETFOREGROUND,
                )
            };
        }
    });
}

fn press(held: Held) {
    send(&[Action::Down(held)]);
    sleep(Duration::from_millis(30));
    send(&[Action::Up(held)]);
}

/// A 32 bit bitmap file. Negative height means that the first row is the top one.
fn bmp(frame: &Frame) -> Vec<u8> {
    const HEADERS: u32 = 14 + 40;
    let mut file = Vec::with_capacity(HEADERS as usize + frame.pixels.len());
    file.extend_from_slice(b"BM");
    for value in [
        HEADERS + frame.pixels.len() as u32,
        0,
        HEADERS,
        40,
        frame.width,
    ] {
        file.extend_from_slice(&value.to_le_bytes());
    }
    file.extend_from_slice(&(-(frame.height as i32)).to_le_bytes());
    file.extend_from_slice(&[1, 0, 32, 0]);
    file.extend_from_slice(&[0; 24]);
    file.extend_from_slice(&frame.pixels);
    file
}
