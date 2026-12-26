//! The Windows clipboard of the session that this process runs in.

#![allow(unsafe_code, reason = "the clipboard is only reachable through FFI")]

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::thread::sleep;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_INVALID_DATA, GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    GetClipboardOwner, IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, HWND_MESSAGE, MSG,
    PostMessageW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP, WM_CLIPBOARDUPDATE,
    WM_RENDERFORMAT, WNDCLASSW,
};
use windows::core::{Error, HSTRING, Result, w};

use crate::log::log;
use crate::share::{CONTENT_LIMIT, Format, Identity, Share, checked};

/// Tells the window that a message of the client waits.
const WM_SHARE: u32 = WM_APP;
/// A program that pastes hangs for this long if the client does not answer.
const PASTE_TIMEOUT: Duration = Duration::from_secs(15);
/// Other programs open the clipboard only for a moment.
const OPEN_TIMEOUT: Duration = Duration::from_millis(500);

struct Clipboard {
    incoming: Receiver<Share>,
    /// Arrived while a program was waiting for content.
    postponed: VecDeque<Share>,
    send: Box<dyn Fn(Share)>,
    last_request: u32,
}

thread_local! {
    // Windows calls the window procedure on the thread that owns the window.
    static CLIPBOARD: RefCell<Option<Clipboard>> = const { RefCell::new(None) };
}

/// Passes messages of the client to the clipboard.
pub struct Client {
    window: isize,
    messages: Sender<Share>,
}

impl Client {
    pub fn pass(&self, message: Share) {
        // Both fail only when the clipboard thread ended, and the process with it.
        let _ = self.messages.send(message);
        let window = HWND(self.window as *mut _);
        // SAFETY: the function accepts any handle, from any thread.
        let _ = unsafe { PostMessageW(Some(window), WM_SHARE, WPARAM(0), LPARAM(0)) };
    }
}

/// Connects the clipboard to a client until an error occurs.
pub fn run(send: impl Fn(Share) + 'static, connected: impl FnOnce(Client)) -> Result<()> {
    let (messages, incoming) = channel();
    CLIPBOARD.set(Some(Clipboard {
        incoming,
        postponed: VecDeque::new(),
        send: Box::new(send),
        last_request: 0,
    }));
    let window = open_window()?;
    // SAFETY: the window is live and belongs to this thread.
    unsafe { AddClipboardFormatListener(window) }?;
    // What was copied before counts too.
    with_clipboard(|clipboard| clipboard.offer(window));
    connected(Client {
        window: window.0 as isize,
        messages,
    });
    let mut message = MSG::default();
    loop {
        // SAFETY: the message is a live local. Nothing ever ends this loop with WM_QUIT.
        match unsafe { GetMessageW(&mut message, None, 0, 0) }.0 {
            0 | -1 => return Err(Error::from_thread()),
            // SAFETY: GetMessageW filled the message.
            _ => unsafe { DispatchMessageW(&message) },
        };
    }
}

fn open_window() -> Result<HWND> {
    let class = w!("WinRDPdClipboard");
    // SAFETY: a null name returns the handle of this executable, which is never unloaded.
    let instance = unsafe { GetModuleHandleW(None) }?.into();
    let description = WNDCLASSW {
        lpfnWndProc: Some(window_procedure),
        hInstance: instance,
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: the description is valid and its strings are static. A window for messages only is
    // invisible and gets no broadcasts, which could otherwise hang while a program pastes.
    unsafe {
        if RegisterClassW(&description) == 0 {
            return Err(Error::from_thread());
        }
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!(""),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance),
            None,
        )
    }
}

extern "system" fn window_procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CLIPBOARDUPDATE => with_clipboard(|clipboard| clipboard.offer(window)),
        WM_SHARE => with_clipboard(|clipboard| clipboard.receive(window)),
        // A program pastes what the client offered.
        WM_RENDERFORMAT => with_clipboard(|clipboard| clipboard.render(wparam.0 as u32)),
        // SAFETY: Windows supplied these arguments for this window.
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    LRESULT(0)
}

/// Does nothing if Windows calls the window again while it is busy.
fn with_clipboard(action: impl FnOnce(&mut Clipboard)) {
    CLIPBOARD.with(|clipboard| {
        if let Ok(mut clipboard) = clipboard.try_borrow_mut()
            && let Some(clipboard) = &mut *clipboard
        {
            action(clipboard);
        }
    });
}

impl Clipboard {
    /// Tells the client what another program copied.
    fn offer(&self, window: HWND) {
        if is_own(window) {
            return;
        }
        let available = Format::ALL.into_iter().filter(|format| {
            // SAFETY: the function has no preconditions.
            unsafe { IsClipboardFormatAvailable(number(*format)) }.is_ok()
        });
        (self.send)(Share::Offer(available.collect()));
    }

    fn receive(&mut self, window: HWND) {
        while let Some(message) = self
            .postponed
            .pop_front()
            .or_else(|| self.incoming.try_recv().ok())
        {
            match message {
                Share::Offer(formats) => {
                    if let Err(error) = take_over(window, &formats) {
                        log(&format!("the clipboard stays: {error}"));
                    }
                }
                Share::Request { id, format } => {
                    // The client has its own content already.
                    let bytes = if is_own(window) {
                        None
                    } else {
                        read(window, format)
                            .inspect_err(|error| log(&format!("cannot copy {format:?}: {error}")))
                            .ok()
                    };
                    (self.send)(Share::Content { id, bytes });
                }
                // The program that waited for it gave up.
                Share::Content { .. } => {}
            }
        }
    }

    /// Fetches content from the client while the program that pastes waits. Without an answer
    /// that program finds nothing.
    fn render(&mut self, wanted: u32) {
        let Some(format) = Format::ALL
            .into_iter()
            .find(|format| number(*format) == wanted)
        else {
            return;
        };
        self.last_request = self.last_request.wrapping_add(1);
        let request = self.last_request;
        (self.send)(Share::Request {
            id: request,
            format,
        });
        let start = Instant::now();
        while let Some(left) = PASTE_TIMEOUT.checked_sub(start.elapsed()) {
            match self.incoming.recv_timeout(left) {
                Ok(Share::Content { id, bytes }) if id == request => {
                    if let Some(bytes) = bytes.and_then(|bytes| checked(format, bytes))
                        && let Err(error) = write(format, &bytes)
                    {
                        log(&format!("cannot paste {format:?}: {error}"));
                    }
                    return;
                }
                Ok(Share::Content { .. }) => {}
                Ok(other) => self.postponed.push_back(other),
                Err(_) => break,
            }
        }
        log("the client did not send what it copied");
    }
}

/// Whether the clipboard holds what the client copied.
fn is_own(window: HWND) -> bool {
    // SAFETY: the function has no preconditions. It fails if nobody owns the clipboard.
    unsafe { GetClipboardOwner() }.is_ok_and(|owner| owner == window)
}

fn number(format: Format) -> u32 {
    match format.identity() {
        Identity::Number(number) => number,
        // SAFETY: the name is terminated. The same name always gives the same number.
        Identity::Name(name) => unsafe { RegisterClipboardFormatW(&HSTRING::from(name)) },
    }
}

/// The open clipboard, which no other program can use in the meantime.
struct Open;

impl Open {
    fn new(window: HWND) -> Result<Self> {
        let start = Instant::now();
        loop {
            // SAFETY: the window is live and belongs to this thread.
            match unsafe { OpenClipboard(Some(window)) } {
                Ok(()) => return Ok(Self),
                Err(error) if start.elapsed() > OPEN_TIMEOUT => return Err(error),
                Err(_) => sleep(Duration::from_millis(10)),
            }
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened the clipboard.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Announces what the client copied. Windows asks for the content when somebody pastes.
fn take_over(window: HWND, formats: &[Format]) -> Result<()> {
    // A client that copied nothing must not delete what a program here copied.
    if formats.is_empty() && !is_own(window) {
        return Ok(());
    }
    let _open = Open::new(window)?;
    // SAFETY: this thread opened the clipboard for its window, which becomes the owner.
    unsafe { EmptyClipboard() }?;
    for format in formats {
        // SAFETY: as above. No handle means that the content follows on WM_RENDERFORMAT. The call
        // returns that missing handle, which the bindings report as an error.
        let _ = unsafe { SetClipboardData(number(*format), None) };
    }
    Ok(())
}

fn read(window: HWND, format: Format) -> Result<Vec<u8>> {
    let _open = Open::new(window)?;
    // SAFETY: this thread opened the clipboard. The handle belongs to the clipboard and stays valid
    // until it closes, which is after the copy. Every format here is a memory object.
    let bytes = unsafe {
        let memory = HGLOBAL(GetClipboardData(number(format))?.0);
        let size = GlobalSize(memory);
        // Text and images are cut to their real size later, but their memory is never much larger.
        if size > CONTENT_LIMIT {
            return Err(ERROR_INVALID_DATA.into());
        }
        let start = GlobalLock(memory).cast::<u8>();
        if start.is_null() {
            return Err(Error::from_thread());
        }
        let bytes = std::slice::from_raw_parts(start, size).to_vec();
        let _ = GlobalUnlock(memory);
        bytes
    };
    checked(format, bytes).ok_or_else(|| ERROR_INVALID_DATA.into())
}

/// Only for WM_RENDERFORMAT, where the clipboard is already open.
fn write(format: Format, bytes: &[u8]) -> Result<()> {
    // SAFETY: the new memory has the size of the bytes and is not shared yet. The clipboard takes it
    // over, and it is freed here only if that failed.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len())?;
        let start = GlobalLock(memory).cast::<u8>();
        let result = if start.is_null() {
            Err(Error::from_thread())
        } else {
            start.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
            let _ = GlobalUnlock(memory);
            SetClipboardData(number(format), Some(HANDLE(memory.0))).map(|_| ())
        };
        if result.is_err() {
            let _ = GlobalFree(Some(memory));
        }
        result
    }
}
