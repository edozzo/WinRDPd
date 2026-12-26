//! The window that asks for consent, shows who is viewing and lets the user stop it.
//!
//! It never takes the keyboard focus, so typing in another window cannot answer a request.

#![allow(unsafe_code, reason = "windows are only reachable through FFI")]

use std::cell::RefCell;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Instant;

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, DEFAULT_GUI_FONT, GetStockObject, HBRUSH};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::RemoteDesktop::{
    NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification, WTSUnRegisterSessionNotification,
};
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FLASHW_ALL, FLASHWINFO,
    FlashWindowEx, GetDlgItem, GetMessageW, HMENU, IDC_ARROW, IDCANCEL, IsDialogMessageW,
    LoadCursorW, MSG, PostQuitMessage, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SendMessageW,
    SetTimer, SetWindowTextW, ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_COMMAND, WM_DESTROY, WM_SETFONT, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_CAPTION,
    WS_CHILD, WS_EX_TOPMOST, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE, WTS_SESSION_LOCK,
    WTS_SESSION_UNLOCK,
};
use windows::core::{Error, HSTRING, PCWSTR, Result, w};

use crate::consent::{Consent, Request, View};

const TICK_MS: u32 = 250;

// Enter sends IDOK when no button has the focus. No control uses it, so it does nothing.
const TEXT_ID: i32 = 100;
const ALLOW_ID: i32 = 101;
/// Escape sends this, so the keyboard shortcut always refuses.
const STOP_ID: i32 = IDCANCEL.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Closed {
    ByUser,
    ServerStopped,
}

struct Ui {
    consent: Consent,
    requests: Receiver<Request>,
    shown: Option<View>,
    server_stopped: bool,
}

thread_local! {
    // Windows calls the window procedure on the thread that owns the window.
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}

/// Shows the window until the user closes it or the server drops its end of `requests`.
pub fn run(requests: Receiver<Request>) -> Result<Closed> {
    let window = open(requests)?;
    let mut message = MSG::default();
    loop {
        // SAFETY: the message is a live local.
        match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
            0 => break,
            -1 => return Err(Error::from_thread()),
            _ => {}
        }
        // SAFETY: GetMessageW filled the message. A destroyed window is only an invalid handle.
        unsafe {
            if !IsDialogMessageW(window, &message).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    // Dropping the state withdraws any permission.
    let stopped = UI.take().is_some_and(|ui| ui.server_stopped);
    Ok(if stopped {
        Closed::ServerStopped
    } else {
        Closed::ByUser
    })
}

fn open(requests: Receiver<Request>) -> Result<HWND> {
    let class = w!("WinRDPdStatus");
    // SAFETY: a null name returns the handle of this executable, which is never unloaded.
    let instance = unsafe { GetModuleHandleW(None) }?.into();
    let description = WNDCLASSW {
        lpfnWndProc: Some(window_procedure),
        hInstance: instance,
        lpszClassName: class,
        // SAFETY: this loads a shared system cursor.
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }?,
        // Windows expects a system color index plus one here.
        hbrBackground: HBRUSH((COLOR_WINDOW.0 + 1) as usize as *mut _),
        ..Default::default()
    };
    // SAFETY: the description is valid and its strings are static.
    if unsafe { RegisterClassW(&description) } == 0 {
        return Err(Error::from_thread());
    }
    UI.set(Some(Ui {
        consent: Consent::new(),
        requests,
        shown: None,
        server_stopped: false,
    }));

    let create = |ex_style,
                  class: PCWSTR,
                  text: PCWSTR,
                  style,
                  [x, y, width, height]: [i32; 4],
                  parent,
                  id: i32| {
        // SAFETY: the classes exist, the strings are static, and a child identifier is
        // passed in place of a menu handle, as documented.
        unsafe {
            CreateWindowExW(
                ex_style,
                class,
                text,
                style,
                x,
                y,
                width,
                height,
                parent,
                (id != 0).then_some(HMENU(id as usize as *mut _)),
                Some(instance),
                None,
            )
        }
    };
    let window = create(
        WS_EX_TOPMOST,
        class,
        w!("WinRDPd"),
        WS_CAPTION | WS_SYSMENU,
        [40, 40, 380, 170],
        None,
        0,
    )?;
    let child = |class, text, style: WINDOW_STYLE, area, id| {
        let style = WS_CHILD | style;
        create(
            WINDOW_EX_STYLE(0),
            class,
            text,
            style,
            area,
            Some(window),
            id,
        )
    };
    let controls = [
        child(w!("STATIC"), w!(""), WS_VISIBLE, [16, 14, 340, 62], TEXT_ID)?,
        // The first control gets the focus when the user activates the window.
        child(
            w!("BUTTON"),
            w!(""),
            WS_TABSTOP,
            [246, 88, 100, 28],
            STOP_ID,
        )?,
        child(
            w!("BUTTON"),
            w!("Allow"),
            WS_TABSTOP,
            [136, 88, 100, 28],
            ALLOW_ID,
        )?,
    ];
    for control in controls {
        // SAFETY: the control is live, and stock fonts are never deleted.
        unsafe {
            let font = GetStockObject(DEFAULT_GUI_FONT);
            SendMessageW(control, WM_SETFONT, Some(WPARAM(font.0 as usize)), None);
        }
    }
    // Without lock events the server must not start.
    // SAFETY: the window is live and belongs to this thread.
    unsafe { WTSRegisterSessionNotification(window, NOTIFY_FOR_THIS_SESSION) }?;
    // SAFETY: as above. A null callback delivers WM_TIMER to the window.
    if unsafe { SetTimer(Some(window), 1, TICK_MS, None) } == 0 {
        return Err(Error::from_thread());
    }
    handle(window, Event::Tick);
    // SAFETY: the window is live. The return value only tells the previous visibility.
    let _ = unsafe { ShowWindow(window, SW_SHOWNOACTIVATE) };
    Ok(window)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Tick,
    Allow,
    Stop,
    Locked,
    Unlocked,
}

fn classify(message: u32, wparam: usize) -> Option<Event> {
    match message {
        WM_TIMER => Some(Event::Tick),
        // The low word is the control. A click has a zero high word.
        WM_COMMAND if wparam == ALLOW_ID as usize => Some(Event::Allow),
        WM_COMMAND if wparam == STOP_ID as usize => Some(Event::Stop),
        WM_WTSSESSION_CHANGE if wparam == WTS_SESSION_LOCK as usize => Some(Event::Locked),
        WM_WTSSESSION_CHANGE if wparam == WTS_SESSION_UNLOCK as usize => Some(Event::Unlocked),
        _ => None,
    }
}

/// Applies an event, then updates the window.
///
/// Updating sends messages back to the window procedure, so the state must not stay borrowed.
fn handle(window: HWND, event: Event) {
    let now = Instant::now();
    let Some((view, new_request, server_stopped)) = UI.with_borrow_mut(|ui| {
        let ui = ui.as_mut()?;
        let was_asking = ui.consent.is_asking();
        match event {
            Event::Tick => {
                ui.consent.tick(now);
                match ui.requests.try_recv() {
                    Ok(request) => ui.consent.ask(request, now),
                    Err(TryRecvError::Empty) => {}
                    Err(TryRecvError::Disconnected) => ui.server_stopped = true,
                }
            }
            Event::Allow => ui.consent.allow(now),
            Event::Stop => ui.consent.stop(),
            Event::Locked => ui.consent.lock(),
            Event::Unlocked => ui.consent.unlock(),
        }
        let view = ui.consent.view(now);
        let changed = ui.shown.as_ref() != Some(&view);
        ui.shown = Some(view.clone());
        Some((
            changed.then_some(view),
            ui.consent.is_asking() && !was_asking,
            ui.server_stopped,
        ))
    }) else {
        return;
    };

    if server_stopped {
        // SAFETY: the window belongs to this thread. A second call fails harmlessly.
        let _ = unsafe { DestroyWindow(window) };
        return;
    }
    if let Some(view) = view {
        // Failures are ignored: these controls live as long as the window, and what they show
        // does not decide who may view.
        let _ = render(window, &view);
    }
    if new_request {
        let flash = FLASHWINFO {
            cbSize: size_of::<FLASHWINFO>() as u32,
            hwnd: window,
            dwFlags: FLASHW_ALL,
            uCount: 5,
            dwTimeout: 0,
        };
        // SAFETY: the structure is initialized and the window is live.
        let _ = unsafe { FlashWindowEx(&flash) };
    }
}

fn render(window: HWND, view: &View) -> Result<()> {
    // SAFETY: the window and its controls are live, and the strings outlive the calls.
    // ShowWindow and EnableWindow return the previous state, which does not matter.
    unsafe {
        SetWindowTextW(
            GetDlgItem(Some(window), TEXT_ID)?,
            &HSTRING::from(&view.text),
        )?;
        let show = |visible| if visible { SW_SHOWNOACTIVATE } else { SW_HIDE };

        let allow = GetDlgItem(Some(window), ALLOW_ID)?;
        let _ = EnableWindow(allow, view.allow == Some(true));
        let _ = ShowWindow(allow, show(view.allow.is_some()));

        let stop = GetDlgItem(Some(window), STOP_ID)?;
        SetWindowTextW(stop, &HSTRING::from(view.stop.unwrap_or_default()))?;
        let _ = ShowWindow(stop, show(view.stop.is_some()));
    }
    Ok(())
}

extern "system" fn window_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some(event) = classify(message, wparam.0) {
        handle(window, event);
    }
    if message == WM_DESTROY {
        // SAFETY: the window is still valid here and belongs to this thread.
        unsafe {
            let _ = WTSUnRegisterSessionNotification(window);
            PostQuitMessage(0);
        }
    }
    // SAFETY: Windows supplied these arguments for this window.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, IDOK, IsWindow, WM_CLOSE, WTS_SESSION_LOGOFF,
    };

    use super::*;

    #[test]
    fn enter_and_unrelated_messages_are_ignored() {
        assert_eq!(classify(WM_COMMAND, IDOK.0 as usize), None);
        assert_eq!(
            classify(WM_WTSSESSION_CHANGE, WTS_SESSION_LOGOFF as usize),
            None
        );
    }

    fn send(window: HWND, message: u32, wparam: usize) {
        // SAFETY: the window belongs to this thread and reads no pointers from these messages.
        unsafe { SendMessageW(window, message, Some(WPARAM(wparam)), None) };
    }

    fn text(window: HWND) -> String {
        let mut buffer = [0; 256];
        // SAFETY: the window is live and the buffer is a live local.
        let length =
            unsafe { GetWindowTextW(GetDlgItem(Some(window), TEXT_ID).unwrap(), &mut buffer) };
        String::from_utf16_lossy(&buffer[..length as usize])
    }

    /// One test, because a thread can hold only one of these windows and classes are global.
    #[test]
    fn window_follows_a_request_from_question_to_lock() {
        let (requests, incoming) = mpsc::channel();
        let window = open(incoming).unwrap();
        assert!(text(window).starts_with("Nobody"));

        let (request, mut permission) = Request::new(None);
        requests.send(request).unwrap();
        send(window, WM_TIMER, 1);
        assert!(text(window).contains("wants to view"));
        // SAFETY: plain queries on live windows.
        unsafe {
            assert_ne!(GetForegroundWindow(), window);
            let allow = GetDlgItem(Some(window), ALLOW_ID).unwrap();
            assert!(!IsWindowEnabled(allow).as_bool());
        }

        std::thread::sleep(Duration::from_millis(1100));
        send(window, WM_COMMAND, ALLOW_ID as usize);
        assert!(text(window).contains("IS VIEWING"));

        send(window, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK as usize);
        assert!(text(window).starts_with("Nobody"));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(permission.ended());

        send(window, WM_CLOSE, 0);
        // SAFETY: the function accepts any handle.
        assert!(!unsafe { IsWindow(Some(window)) }.as_bool());
        UI.take();
    }
}
