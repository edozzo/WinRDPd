//! The server over loopback TCP, with a fake screen and a scripted local user.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use tokio::time::{sleep, timeout};

use super::client::Client;
use super::*;
use crate::consent::Consent;

const TEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Neither side is a multiple of four, which bitmap encodings must pad.
const SIZE: (u32, u32) = (1022, 767);
/// Blue, green, red and an unused byte.
const COLOR: [u8; 4] = [255, 0, 128, 0];

struct Lab {
    address: SocketAddr,
    password: String,
    public_key: Vec<u8>,
    requests: std::sync::mpsc::Receiver<Request>,
    captures: Arc<AtomicUsize>,
    /// The sender of the current capture, which tests drop to simulate a lost desktop.
    frames: Arc<std::sync::Mutex<Option<mpsc::Sender<Frame>>>>,
}

impl Lab {
    /// Retries, because the previous session may still be ending and only one is admitted.
    async fn connect(&self) -> Client {
        loop {
            match self.log_in(&self.password).await {
                Ok(client) => return client,
                Err(_) => sleep(Duration::from_millis(50)).await,
            }
        }
    }

    async fn log_in(&self, password: &str) -> ironrdp_connector::ConnectorResult<Client> {
        let size = DesktopSize {
            width: 800,
            height: 600,
        };
        Client::log_in(self.address, &self.public_key, USERNAME, password, size).await
    }

    /// Waits for the server to ask, and hands the request to a new window state.
    async fn asked(&self) -> Consent {
        let mut consent = Consent::new();
        consent.ask(self.next_request().await, Instant::now());
        assert!(consent.is_asking());
        consent
    }

    async fn next_request(&self) -> Request {
        loop {
            if let Ok(request) = self.requests.try_recv() {
                return request;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    fn captures(&self) -> usize {
        self.captures.load(Ordering::Relaxed)
    }
}

fn allow(consent: &mut Consent) {
    // The window ignores the button for a moment, which tests need not wait for.
    consent.allow(Instant::now() + Duration::from_secs(2));
}

/// Reads until the picture arrives, and checks its color and size.
async fn see_picture(client: &mut Client) {
    loop {
        client.read().await.expect("disconnected before a picture");
        let pixel = &client.image.data()[..3];
        // Red, green, blue. The client may use a lower color depth.
        if pixel[2] > 240 && pixel[1] < 16 && pixel[0].abs_diff(128) < 16 {
            let size = (client.image.width(), client.image.height());
            assert_eq!((u32::from(size.0), u32::from(size.1)), SIZE);
            return;
        }
    }
}

/// Reads until the session ends, and checks that the server gave the reason.
async fn wait_for_disconnect(client: &mut Client) {
    let end = loop {
        if let Err(end) = client.read().await {
            break end;
        }
    };
    assert!(end.contains("administrative tool"), "{end}");
}

async fn with_server(scenario: impl AsyncFnOnce(Lab)) {
    let password = disposable_password().unwrap();
    let (sender, requests) = std::sync::mpsc::channel();
    let captures = Arc::new(AtomicUsize::new(0));
    let frames = Arc::new(std::sync::Mutex::new(None));
    let screen = Screen {
        size: || Ok(SIZE),
        capture: {
            let (captures, frames) = (Arc::clone(&captures), Arc::clone(&frames));
            move || {
                captures.fetch_add(1, Ordering::Relaxed);
                let (sender, receiver) = mpsc::channel(1);
                let frame = Frame {
                    width: SIZE.0,
                    height: SIZE.1,
                    pixels: COLOR.repeat((SIZE.0 * SIZE.1) as usize),
                };
                assert!(sender.try_send(frame).is_ok());
                *frames.lock().unwrap() = Some(sender);
                receiver
            }
        },
    };
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let mut server = build(address, password.clone(), sender, screen).unwrap();
    let handle = server.rdp.handle().clone();
    let client = async {
        scenario(Lab {
            address: handle.local_addr().await.unwrap().unwrap(),
            password,
            public_key: server.public_key,
            requests,
            captures,
            frames,
        })
        .await;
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
}

#[tokio::test]
async fn nothing_is_captured_before_the_user_agrees() {
    with_server(async |lab| {
        let mut client = lab.connect().await;
        let mut consent = lab.asked().await;
        // The client reads for a while and gets no image.
        let _ = timeout(Duration::from_millis(500), wait_for_disconnect(&mut client)).await;
        assert_eq!(lab.captures(), 0);
        assert!(
            client
                .image
                .data()
                .chunks(4)
                .all(|pixel| pixel[..3] == [0; 3])
        );

        allow(&mut consent);
        see_picture(&mut client).await;
        assert_eq!(lab.captures(), 1);
    })
    .await;
}

#[tokio::test]
async fn refused_client_is_disconnected_and_the_next_one_must_ask_again() {
    with_server(async |lab| {
        let mut client = lab.connect().await;
        lab.asked().await.stop();
        wait_for_disconnect(&mut client).await;
        assert_eq!(lab.captures(), 0);

        let mut client = lab.connect().await;
        let mut consent = lab.asked().await;
        allow(&mut consent);
        see_picture(&mut client).await;
    })
    .await;
}

#[tokio::test]
async fn stopping_and_locking_disconnect_the_viewer() {
    with_server(async |lab| {
        for end in [Consent::stop, Consent::lock] {
            let mut client = lab.connect().await;
            let mut consent = lab.asked().await;
            allow(&mut consent);
            see_picture(&mut client).await;
            end(&mut consent);
            wait_for_disconnect(&mut client).await;
        }
    })
    .await;
}

#[tokio::test]
async fn image_already_waiting_is_not_sent_after_the_user_stopped() {
    let (request, permission) = Request::new(None);
    let mut consent = Consent::new();
    consent.ask(request, Instant::now());
    allow(&mut consent);
    let (sender, frames) = mpsc::channel(1);
    let frame = Frame {
        width: 1,
        height: 1,
        pixels: COLOR.to_vec(),
    };
    assert!(sender.try_send(frame).is_ok());
    let mut updates = Updates {
        permission,
        size: checked_size((1, 1)).unwrap(),
        capture: || unreachable!("already capturing"),
        frames: Some(frames),
        disconnect: None,
        ended: false,
    };
    consent.stop();
    assert!(updates.next_update().await.unwrap().is_none());
}

#[tokio::test]
async fn losing_the_desktop_disconnects_the_viewer() {
    with_server(async |lab| {
        let mut client = lab.connect().await;
        let mut consent = lab.asked().await;
        allow(&mut consent);
        see_picture(&mut client).await;
        lab.frames.lock().unwrap().take();
        wait_for_disconnect(&mut client).await;
        assert_eq!(lab.captures(), 1);
    })
    .await;
}

#[tokio::test]
async fn question_disappears_when_the_viewer_leaves() {
    with_server(async |lab| {
        let client = lab.connect().await;
        let mut consent = lab.asked().await;
        drop(client);
        while consent.is_asking() {
            sleep(Duration::from_millis(10)).await;
            consent.tick(Instant::now());
        }
        assert_eq!(lab.captures(), 0);
    })
    .await;
}

#[tokio::test]
async fn wrong_password_does_not_bother_the_user() {
    with_server(async |lab| {
        assert!(lab.log_in("wrong").await.is_err());
        // A later login works, and its request is the only one.
        let _client = lab.connect().await;
        lab.asked().await;
        assert!(lab.requests.try_recv().is_err());
    })
    .await;
}

#[test]
fn images_of_another_size_are_refused() {
    let size = checked_size((2, 1)).unwrap();
    let frame = |width, length| Frame {
        width,
        height: 1,
        pixels: vec![0; length],
    };
    assert!(bitmap(frame(2, 8), size).is_some());
    assert!(bitmap(frame(1, 8), size).is_none());
    assert!(bitmap(frame(2, 7), size).is_none());
    assert!(checked_size((0, 1)).is_none());
    assert!(checked_size((70_000, 1)).is_none());
}

#[test]
fn passwords_are_long_and_differ() {
    let password = disposable_password().unwrap();
    assert_eq!(password.len(), PASSWORD_LENGTH);
    assert_ne!(password, disposable_password().unwrap());
}
