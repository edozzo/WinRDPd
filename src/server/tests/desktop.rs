//! The complete server on the real desktop: a client clicks into a text box and types.

#![allow(unsafe_code, reason = "windows are only reachable through FFI")]

use std::sync::atomic::AtomicBool;

use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetForegroundWindow, GetWindowTextW, MSG,
    PM_REMOVE, PeekMessageW, TranslateMessage, WS_BORDER, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::w;

use super::*;

/// Shows a text box until told to stop, then returns its text.
fn text_box(focused: &AtomicBool, stop: &AtomicBool) -> String {
    // SAFETY: the class is built in, the strings are static, and this thread owns the window.
    let window: HWND = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST,
            w!("EDIT"),
            w!(""),
            WS_POPUP | WS_VISIBLE | WS_BORDER,
            500,
            400,
            200,
            60,
            None,
            None,
            None,
            None,
        )
    }
    .unwrap();
    let mut message = MSG::default();
    while !stop.load(Ordering::Relaxed) {
        // SAFETY: the message is a live local and the window belongs to this thread.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            focused.store(GetForegroundWindow() == window, Ordering::Relaxed);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut buffer = [0; 64];
    // SAFETY: the window is live and the buffer is a live local.
    unsafe {
        let length = GetWindowTextW(window, &mut buffer);
        DestroyWindow(window).unwrap();
        String::from_utf16_lossy(&buffer[..length as usize])
    }
}

fn shift_is_down() -> bool {
    // SAFETY: the function has no preconditions.
    unsafe { GetAsyncKeyState(VK_SHIFT.0.into()) < 0 }
}

/// Reads while waiting, because the server sends only as fast as the client reads.
async fn wait_until(client: &mut Client, condition: impl Fn() -> bool) {
    while !condition() {
        let _ = timeout(Duration::from_millis(20), client.read()).await;
    }
}

#[tokio::test]
#[ignore = "moves the mouse and types on the unlocked desktop"]
async fn viewer_clicks_and_types_on_the_real_desktop() {
    let (focused, stop) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let text = std::thread::spawn({
        let (focused, stop) = (Arc::clone(&focused), Arc::clone(&stop));
        move || text_box(&focused, &stop)
    });

    let password = disposable_password().unwrap();
    let (sender, requests) = std::sync::mpsc::channel();
    let screen = Screen {
        size: || crate::display::size().map_err(|error| error.to_string()),
        capture: capture::start,
        resize: None,
        clipboard: None,
        sound: None,
    };
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let control = Control::new(input::send);
    let mut server = build(
        address,
        Login::Password(password.clone()),
        Identity::new().unwrap(),
        sender,
        screen,
        control,
    )
    .unwrap();
    let handle = server.rdp.handle().clone();
    let client = async {
        let address = handle.local_addr().await.unwrap().unwrap();
        let size = DesktopSize {
            width: 800,
            height: 600,
        };
        let mut client = Client::log_in(address, &server.public_key, USERNAME, &password, size)
            .await
            .unwrap();
        let mut viewing = Viewing::new();
        viewing.start(requests.recv().unwrap(), Instant::now());
        wait_until(&mut client, || viewing.view(Instant::now()).can_stop).await;
        let started = Instant::now();
        while client
            .image
            .data()
            .chunks(4)
            .all(|pixel| pixel[..3] == [0; 3])
        {
            client.read().await.unwrap();
        }
        println!("first picture after {:?}", started.elapsed());

        let click = [left_button(560, 430, true), left_button(560, 430, false)];
        send(&mut client, &click).await;
        // Nothing may be typed anywhere else.
        wait_until(&mut client, || focused.load(Ordering::Relaxed)).await;
        // "a", then "b" with Shift.
        let typed = [
            key(0x1E, true),
            key(0x1E, false),
            key(0x2A, true),
            key(0x30, true),
            key(0x30, false),
        ];
        send(&mut client, &typed).await;
        wait_until(&mut client, shift_is_down).await;
        let _ = timeout(Duration::from_millis(300), wait_for_disconnect(&mut client)).await;

        // Shift is still down when the user stops the viewer.
        viewing.stop();
        wait_for_disconnect(&mut client).await;
        assert!(!shift_is_down());
    };
    tokio::task::LocalSet::new()
        .run_until(timeout(TEST_TIMEOUT, async {
            tokio::select! {
                result = server.rdp.run() => panic!("server stopped early: {result:?}"),
                () = client => {}
            }
        }))
        .await
        .expect("scenario timed out");
    stop.store(true, Ordering::Relaxed);
    assert_eq!(text.join().unwrap(), "aB");
}
