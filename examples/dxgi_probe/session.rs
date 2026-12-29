//! Session lock and display change notifications, received by a hidden window.

#![allow(unsafe_code, reason = "window messages are only reachable through FFI")]

use std::cell::RefCell;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW,
    RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_DISPLAYCHANGE, WM_WTSSESSION_CHANGE,
    WNDCLASSW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
};
use windows::core::{Error, Result, w};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEvent {
    Locked,
    Unlocked,
    DisplayChanged,
}

thread_local! {
    // Windows calls the window procedure on the thread that owns the window.
    static EVENTS: RefCell<Vec<SessionEvent>> = const { RefCell::new(Vec::new()) };
}

pub struct SessionEvents {
    window: HWND,
}

impl SessionEvents {
    pub fn register() -> Result<Self> {
        let class = w!("WinRDPdSessionEvents");
        // SAFETY: a null name returns the handle of this executable, which is never unloaded.
        let instance = unsafe { GetModuleHandleW(None) }?.into();
        let description = WNDCLASSW {
            lpfnWndProc: Some(window_procedure),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        };
        // SAFETY: the description is valid and its strings are static.
        if unsafe { RegisterClassW(&description) } == 0 {
            return Err(Error::from_thread());
        }
        // A message-only window would not receive WM_DISPLAYCHANGE, which is broadcast to
        // top-level windows. This one is never shown.
        // SAFETY: the class is registered above and all other arguments are plain values.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                None,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )
        }?;
        let events = Self { window };
        // SAFETY: the window is live and belongs to this thread.
        unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) }?;
        Ok(events)
    }

    /// Returns the events received since the previous call, without waiting.
    pub fn poll(&self) -> Vec<SessionEvent> {
        let mut message = MSG::default();
        // SAFETY: the message is a live local, and the window belongs to this thread because
        // `HWND` keeps this type from being sent to another one.
        while unsafe { PeekMessageW(&mut message, Some(self.window), 0, 0, PM_REMOVE) }.as_bool() {
            // SAFETY: PeekMessageW filled the message.
            unsafe { DispatchMessageW(&message) };
        }
        EVENTS.take()
    }
}

impl Drop for SessionEvents {
    fn drop(&mut self) {
        // Failures are ignored: nothing depends on the window after this point.
        // SAFETY: the window is live and belongs to this thread.
        let _ = unsafe { WTSUnRegisterSessionNotification(self.window) };
        // SAFETY: as above. The handle is not used again.
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

fn classify(message: u32, reason: usize) -> Option<SessionEvent> {
    match message {
        WM_DISPLAYCHANGE => Some(SessionEvent::DisplayChanged),
        WM_WTSSESSION_CHANGE if reason == WTS_SESSION_LOCK as usize => Some(SessionEvent::Locked),
        WM_WTSSESSION_CHANGE if reason == WTS_SESSION_UNLOCK as usize => {
            Some(SessionEvent::Unlocked)
        }
        _ => None,
    }
}

extern "system" fn window_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(event) = classify(message, wparam.0) {
        EVENTS.with_borrow_mut(|events| events.push(event));
    }
    // SAFETY: Windows supplied these arguments for this window.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use windows::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_NULL, WTS_SESSION_LOGOFF};

    use super::*;

    #[test]
    fn unrelated_messages_are_ignored() {
        assert_eq!(classify(WM_NULL, WTS_SESSION_LOCK as usize), None);
        assert_eq!(
            classify(WM_WTSSESSION_CHANGE, WTS_SESSION_LOGOFF as usize),
            None
        );
    }

    #[test]
    fn window_reports_each_event_once_and_in_order() {
        let events = SessionEvents::register().unwrap();
        for reason in [WTS_SESSION_LOCK, WTS_SESSION_UNLOCK] {
            // SAFETY: the window is live and handles this message without reading pointers.
            unsafe {
                SendMessageW(
                    events.window,
                    WM_WTSSESSION_CHANGE,
                    Some(WPARAM(reason as usize)),
                    None,
                )
            };
        }
        assert_eq!(
            events.poll(),
            [SessionEvent::Locked, SessionEvent::Unlocked]
        );
        assert_eq!(events.poll(), []);
    }
}
