//! Security events for the administrator, in the Application log of Windows.
//!
//! Windows shows them with a note that it has no description, because the program has no table of
//! messages. The text and the number are complete, also for programs that collect events.

use windows::Win32::System::EventLog::{
    DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE,
    REPORT_EVENT_TYPE, RegisterEventSourceW, ReportEventW,
};
use windows::core::{HSTRING, PCWSTR, Result};

use crate::log::log;

/// The numbers are a promise to programs that look for them.
#[derive(Clone, Copy)]
pub enum Event {
    LoginAccepted = 1,
    AddressBlocked = 2,
    BlocksLifted = 3,
    /// The desktop may be open at the computer.
    LockFailed = 4,
}

/// Also writes to the log file. The text must not contain a password.
pub fn report(event: Event, text: &str) {
    log(text);
    if let Err(error) = write(event, text) {
        log(&format!("cannot write to the Application log: {error}"));
    }
}

fn write(event: Event, text: &str) -> Result<()> {
    let kind: REPORT_EVENT_TYPE = match event {
        Event::LoginAccepted | Event::BlocksLifted => EVENTLOG_INFORMATION_TYPE,
        Event::AddressBlocked => EVENTLOG_WARNING_TYPE,
        Event::LockFailed => EVENTLOG_ERROR_TYPE,
    };
    let text = HSTRING::from(text);
    // SAFETY: the strings are terminated and outlive the calls, and the handle is closed once.
    unsafe {
        let source = RegisterEventSourceW(PCWSTR::null(), &HSTRING::from(super::NAME))?;
        let strings = [PCWSTR(text.as_ptr())];
        let result = ReportEventW(source, kind, 0, event as u32, None, 0, Some(&strings), None);
        let _ = DeregisterEventSource(source);
        result
    }
}
