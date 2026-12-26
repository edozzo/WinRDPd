//! The installed service, seen by a client. Run as administrator after `winrdpd install`, one test at
//! a time, with an account in `WINRDPD_USER` and `WINRDPD_PASSWORD` that has logged in before.

#![allow(unsafe_code, reason = "display modes are only reachable through FFI")]

#[path = "support/client.rs"]
mod client;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use client::Client;
use ironrdp_connector::DesktopSize;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_tokio::FramedWrite as _;
use rcgen::KeyPair;
use tokio::time::timeout;
use windows::Win32::Graphics::Gdi::{
    CDS_TYPE, ChangeDisplaySettingsW, DEVMODEW, DISP_CHANGE_SUCCESSFUL, DM_PELSHEIGHT, DM_PELSWIDTH,
};

const PRIVATE: &str = r"C:\Program Files\WinRDPd\private";
/// Enough for Windows to show the desktop, but not to create a new user profile.
const LOGIN: Duration = Duration::from_secs(8);

/// The account comes from the environment, because no test may know a real password.
async fn log_in() -> Client {
    let account = |name| std::env::var(name).expect("set WINRDPD_USER and WINRDPD_PASSWORD");
    try_log_in(&account("WINRDPD_USER"), &account("WINRDPD_PASSWORD"))
        .await
        .unwrap()
}

async fn try_log_in(username: &str, password: &str) -> ironrdp_connector::ConnectorResult<Client> {
    let key = fs::read(Path::new(PRIVATE).join("key.der")).unwrap();
    let key = KeyPair::try_from(key).unwrap();
    Client::log_in(
        ([127, 0, 0, 1], 3390).into(),
        key.public_key_raw(),
        username,
        password,
        DesktopSize {
            width: 800,
            height: 600,
        },
    )
    .await
}

/// Reads for a while and returns the last image and how many updates arrived.
async fn watch(client: &mut Client, duration: Duration) -> (Vec<u8>, usize) {
    let start = Instant::now();
    let mut updates = 0;
    while let Some(left) = duration.checked_sub(start.elapsed()) {
        if let Ok(result) = timeout(left, client.read()).await {
            result.unwrap();
            updates += 1;
        }
    }
    (client.image.data().to_vec(), updates)
}

/// The part of the pixels that differ, from 0 to 1.
fn difference(one: &[u8], other: &[u8]) -> f64 {
    if one.len() != other.len() {
        return 1.0;
    }
    let pixels = one.chunks(4).zip(other.chunks(4));
    pixels.filter(|(one, other)| one != other).count() as f64 / (one.len() / 4) as f64
}

async fn press(client: &mut Client, keys: &[(u8, KeyboardFlags)]) {
    let down = keys.iter().copied();
    let up = keys
        .iter()
        .rev()
        .map(|(code, flags)| (*code, *flags | KeyboardFlags::RELEASE));
    let events: Vec<_> = down
        .chain(up)
        .map(|(code, flags)| FastPathInputEvent::KeyboardEvent(flags, code))
        .collect();
    for pdu in ironrdp_session::encode_fastpath_input(&events).unwrap() {
        client.framed.write_all(&pdu).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "needs the installed service and briefly shows the Ctrl+Alt+Del screen"]
async fn client_sees_the_console_through_ctrl_alt_del_and_after_a_reconnect() {
    const PAUSE: Duration = Duration::from_secs(3);
    let start = Instant::now();
    let mut client = log_in().await;
    println!("login: {:?}", start.elapsed());
    let (desktop, updates) = watch(&mut client, LOGIN).await;
    println!("{updates} updates in {LOGIN:?}");
    assert!(
        desktop.chunks(4).any(|pixel| pixel != &desktop[..4]),
        "blank image"
    );

    press(
        &mut client,
        &[
            (0x1D, KeyboardFlags::empty()),
            (0x38, KeyboardFlags::empty()),
            (0x53, KeyboardFlags::EXTENDED),
        ],
    )
    .await;
    let (secure, _) = watch(&mut client, PAUSE).await;
    println!(
        "changed by Ctrl+Alt+Del: {:.2}",
        difference(&desktop, &secure)
    );

    // Escape returns to the desktop.
    press(&mut client, &[(0x01, KeyboardFlags::empty())]).await;
    let (back, _) = watch(&mut client, PAUSE).await;
    println!("changed after Escape: {:.2}", difference(&desktop, &back));
    drop(client);

    // Only one client is admitted, and the service may still be closing the first.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut client = log_in().await;
    let (again, _) = watch(&mut client, LOGIN).await;
    assert!(difference(&desktop, &secure) > 0.5);
    assert!(difference(&desktop, &back) < 0.5);
    assert!(difference(&desktop, &again) < 0.5);
}

#[tokio::test]
#[ignore = "needs the installed service and an account other than the current one"]
async fn client_must_leave_when_another_user_takes_the_console() {
    // A query for the own session prints it with this mark.
    let sessions = Command::new("query").arg("session").output().unwrap();
    let sessions = String::from_utf8_lossy(&sessions.stdout).into_owned();
    let own = sessions.lines().find(|line| line.starts_with('>')).unwrap();
    let id = own
        .split_whitespace()
        .find(|word| word.parse::<u32>().is_ok())
        .unwrap();

    let mut client = log_in().await;
    watch(&mut client, LOGIN).await;
    let status = Command::new("tscon")
        .args([id, "/dest:console"])
        .status()
        .unwrap();
    assert!(status.success());
    let end = timeout(Duration::from_secs(5), async {
        loop {
            if let Err(end) = client.read().await {
                break end;
            }
        }
    })
    .await
    .expect("the client still sees the console");
    assert!(end.contains("administrative tool"), "{end}");
}

/// Changes the resolution until dropped. Windows does not store it.
struct Resolution;

impl Resolution {
    fn set(width: u32, height: u32) -> Self {
        let mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            dmFields: DM_PELSWIDTH | DM_PELSHEIGHT,
            dmPelsWidth: width,
            dmPelsHeight: height,
            ..Default::default()
        };
        // SAFETY: the mode is initialized and live during the call.
        let result = unsafe { ChangeDisplaySettingsW(Some(&mode), CDS_TYPE(0)) };
        assert_eq!(result, DISP_CHANGE_SUCCESSFUL);
        Self
    }
}

impl Drop for Resolution {
    fn drop(&mut self) {
        // SAFETY: no mode means the stored one.
        unsafe { ChangeDisplaySettingsW(None, CDS_TYPE(0)) };
    }
}

#[tokio::test]
#[ignore = "needs the installed service, the current account, and briefly changes the resolution"]
async fn client_follows_the_resolution() {
    const PAUSE: Duration = Duration::from_secs(4);
    let mut client = log_in().await;
    watch(&mut client, PAUSE / 2).await;
    let size = |client: &Client| (client.image.width(), client.image.height());
    let before = size(&client);
    let other = if before == (800, 600) {
        (1024, 768)
    } else {
        (800, 600)
    };
    let resolution = Resolution::set(other.0.into(), other.1.into());
    let (image, _) = watch(&mut client, PAUSE).await;
    let during = size(&client);
    drop(resolution);
    watch(&mut client, PAUSE).await;
    assert_eq!((during, size(&client)), (other, before));
    assert!(
        image.chunks(4).any(|pixel| pixel != &image[..4]),
        "blank image"
    );
}
