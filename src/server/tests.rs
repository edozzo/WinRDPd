//! The server over loopback TCP, with a fake screen and a scripted local user.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use ironrdp_cliprdr::pdu::{ClipboardFormat, ClipboardFormatId, ClipboardFormatName};
use ironrdp_pdu::input::MousePdu;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_tokio::FramedWrite as _;
use tokio::time::{sleep, timeout};

use ironrdp_server::ServerEventSender;

use super::client::Client;
use super::*;
use crate::input::{Action, Held};
use crate::share::{Format, Share};
use crate::viewing::Viewing;

const TEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Neither side is a multiple of four, which bitmap encodings must pad.
const SIZE: (u32, u32) = (1022, 767);
/// Blue, green, red and an unused byte.
const COLOR: [u8; 4] = [255, 0, 128, 0];

struct Lab {
    /// Input that would have reached Windows.
    actions: Arc<std::sync::Mutex<Vec<Action>>>,
    address: SocketAddr,
    password: String,
    public_key: Vec<u8>,
    requests: std::sync::mpsc::Receiver<Request>,
    captures: Arc<AtomicUsize>,
    /// The sizes that clients asked for.
    sizes: std::sync::mpsc::Receiver<(u32, u32)>,
    clipboard: Clipboard,
    sound: Sound,
    /// Whether the desktop should send sound.
    listening: std::sync::mpsc::Receiver<bool>,
    /// What the desktop learned from the clipboard of the client.
    shared: std::sync::mpsc::Receiver<Share>,
    /// The sender of the current capture, which tests drop to simulate a lost desktop.
    frames: Arc<std::sync::Mutex<Option<mpsc::Sender<Update>>>>,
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

    /// Waits for the server to ask, and admits the viewer.
    async fn admit(&self) -> Viewing {
        let mut viewing = Viewing::new();
        viewing.start(self.next_request().await, Instant::now());
        viewing
    }

    async fn next_request(&self) -> Request {
        loop {
            if let Ok(request) = self.requests.try_recv() {
                return request;
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    /// Waits until the client wants to paste.
    async fn next_request_for_content(&self) -> (u32, Format) {
        loop {
            if let Ok(Share::Request { id, format }) = self.shared.try_recv() {
                return (id, format);
            }
            sleep(Duration::from_millis(10)).await;
        }
    }

    fn captures(&self) -> usize {
        self.captures.load(Ordering::Relaxed)
    }
}

fn picture((width, height): (u32, u32)) -> Frame {
    Frame {
        width,
        height,
        pixels: COLOR.repeat((width * height) as usize),
    }
}

/// Reads until the picture arrives in the right color and size.
async fn see_picture(client: &mut Client) {
    see_picture_of(client, SIZE).await;
}

async fn see_picture_of(client: &mut Client, expected: (u32, u32)) {
    loop {
        client.read().await.expect("disconnected before a picture");
        let pixel = &client.image.data()[..3];
        // Red, green, blue. The client may use a lower color depth.
        if pixel[2] > 240 && pixel[1] < 16 && pixel[0].abs_diff(128) < 16 {
            let size = (client.image.width(), client.image.height());
            // The client may still have the picture of the old size.
            if (u32::from(size.0), u32::from(size.1)) == expected {
                return;
            }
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
    with_login(Login::Password(password.clone()), password, scenario).await;
}

async fn with_login(login: Login, password: String, scenario: impl AsyncFnOnce(Lab)) {
    let (sender, requests) = std::sync::mpsc::channel();
    let captures = Arc::new(AtomicUsize::new(0));
    let (wanted, sizes) = std::sync::mpsc::channel();
    let frames = Arc::new(std::sync::Mutex::new(None));
    let (share, shared) = std::sync::mpsc::channel();
    let clipboard = Clipboard::new(move |message| share.send(message).is_ok());
    let (listen, listening) = std::sync::mpsc::channel();
    let sound = Sound::new(move |on| {
        let _ = listen.send(on);
    });
    let screen = Screen {
        size: || Ok(SIZE),
        capture: {
            let (captures, frames) = (Arc::clone(&captures), Arc::clone(&frames));
            move || {
                captures.fetch_add(1, Ordering::Relaxed);
                let (sender, receiver) = mpsc::channel(1);
                assert!(sender.try_send(Update::Image(picture(SIZE))).is_ok());
                *frames.lock().unwrap() = Some(sender);
                receiver
            }
        },
        resize: Some(Arc::new(move |width, height| {
            let _ = wanted.send((width, height));
        })),
        clipboard: Some(clipboard.clone()),
        sound: Some(sound.clone()),
    };
    let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    let actions = Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = Arc::clone(&actions);
    let control = Control::new(move |new| log.lock().unwrap().extend_from_slice(new));
    let mut server = build(
        address,
        login,
        Identity::new().unwrap(),
        sender,
        screen,
        control,
    )
    .unwrap();
    let handle = server.rdp.handle().clone();
    let client = async {
        scenario(Lab {
            actions,
            address: handle.local_addr().await.unwrap().unwrap(),
            password,
            public_key: server.public_key,
            requests,
            captures,
            sizes,
            clipboard,
            shared,
            sound,
            listening,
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
async fn nothing_is_captured_before_the_window_admits_the_viewer() {
    with_server(async |lab| {
        let mut client = lab.connect().await;
        let request = lab.next_request().await;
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

        let mut viewing = Viewing::new();
        viewing.start(request, Instant::now());
        see_picture(&mut client).await;
        assert_eq!(lab.captures(), 1);
    })
    .await;
}

#[tokio::test]
async fn refused_client_is_disconnected_and_a_later_one_is_admitted() {
    with_server(async |lab| {
        let mut client = lab.connect().await;
        drop(lab.next_request().await);
        wait_for_disconnect(&mut client).await;
        assert_eq!(lab.captures(), 0);

        let mut client = lab.connect().await;
        let _viewing = lab.admit().await;
        see_picture(&mut client).await;
    })
    .await;
}

#[tokio::test]
async fn stopping_and_locking_disconnect_the_viewer() {
    with_server(async |lab| {
        for end in [Viewing::stop, Viewing::lock] {
            let mut client = lab.connect().await;
            let mut viewing = lab.admit().await;
            see_picture(&mut client).await;
            end(&mut viewing);
            wait_for_disconnect(&mut client).await;
        }
    })
    .await;
}

async fn send(client: &mut Client, events: &[FastPathInputEvent]) {
    for pdu in ironrdp_session::encode_fastpath_input(events).unwrap() {
        client.framed.write_all(&pdu).await.unwrap();
    }
}

fn key(code: u8, down: bool) -> FastPathInputEvent {
    let flags = if down {
        KeyboardFlags::empty()
    } else {
        KeyboardFlags::RELEASE
    };
    FastPathInputEvent::KeyboardEvent(flags, code)
}

fn left_button(x: u16, y: u16, down: bool) -> FastPathInputEvent {
    let mut flags = PointerFlags::LEFT_BUTTON;
    flags.set(PointerFlags::DOWN, down);
    FastPathInputEvent::MouseEvent(MousePdu {
        flags,
        number_of_wheel_rotation_units: 0,
        x_position: x,
        y_position: y,
    })
}

#[tokio::test]
async fn input_passes_only_while_the_viewer_is_admitted() {
    with_server(async |lab| {
        const A: Held = Held::Key {
            code: 0x1E,
            extended: false,
        };
        let mut client = lab.connect().await;
        let request = lab.next_request().await;
        send(&mut client, &[key(0x30, true)]).await;
        let _ = timeout(Duration::from_millis(300), wait_for_disconnect(&mut client)).await;
        assert_eq!(*lab.actions.lock().unwrap(), []);

        let mut viewing = Viewing::new();
        viewing.start(request, Instant::now());
        see_picture(&mut client).await;
        send(&mut client, &[key(0x1E, true)]).await;
        while lab.actions.lock().unwrap().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(*lab.actions.lock().unwrap(), [Action::Down(A)]);

        viewing.stop();
        wait_for_disconnect(&mut client).await;
        assert_eq!(
            *lab.actions.lock().unwrap(),
            [Action::Down(A), Action::Up(A)]
        );
    })
    .await;
}

mod desktop;

#[tokio::test]
async fn image_already_waiting_is_not_sent_after_the_user_stopped() {
    let (request, permission) = Request::new(None);
    let mut viewing = Viewing::new();
    viewing.start(request, Instant::now());
    let (sender, frames) = mpsc::channel(1);
    let frame = Frame {
        width: 1,
        height: 1,
        pixels: COLOR.to_vec(),
    };
    assert!(sender.try_send(Update::Image(frame)).is_ok());
    let size = checked_size((1, 1)).unwrap();
    let control = Control::new(|_| {});
    let mut updates = Updates {
        live: Some(Live {
            input: control.begin(permission.clone(), size),
            permission,
            size,
            frames: Some(frames),
            waiting: None,
        }),
        capture: |_| unreachable!("already capturing"),
        disconnect: None,
        resized: Resized::default(),
    };
    viewing.stop();
    assert!(updates.next_update().await.unwrap().is_none());
}

#[tokio::test]
async fn session_survives_a_change_of_the_display_size() {
    with_server(async |lab| {
        let mut client = lab.connect().await;
        let mut viewing = lab.admit().await;
        see_picture(&mut client).await;
        for size in [(1280, 960), (640, 480)] {
            let frames = lab.frames.lock().unwrap().clone().unwrap();
            assert!(frames.try_send(Update::Image(picture(size))).is_ok());
            see_picture_of(&mut client, size).await;
        }
        assert_eq!(lab.captures(), 1);
        assert!(
            lab.requests.try_recv().is_err(),
            "the viewer was asked again"
        );

        // Input still works, and positions follow the new size.
        send(&mut client, &[left_button(320, 240, true)]).await;
        while lab.actions.lock().unwrap().len() < 2 {
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *lab.actions.lock().unwrap(),
            [Action::MoveTo(32819, 32836), Action::Down(Held::Left)]
        );
        viewing.stop();
        wait_for_disconnect(&mut client).await;
    })
    .await;
}

fn text() -> ClipboardFormat {
    ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)
}

/// The number differs from the one of the server, as between two computers.
fn html() -> ClipboardFormat {
    ClipboardFormat::new(ClipboardFormatId::new(0xC123)).with_name(ClipboardFormatName::HTML)
}

/// Reads until the desktop learns something new from the client.
async fn next_share(lab: &Lab, client: &mut Client) -> Share {
    loop {
        if let Ok(share) = lab.shared.try_recv() {
            return share;
        }
        let _ = timeout(Duration::from_millis(10), client.read()).await;
    }
}

#[tokio::test]
async fn content_is_copied_in_both_directions() {
    with_server(async |lab| {
        // Copied before anybody connected.
        lab.clipboard.receive(Share::Offer(vec![Format::Text]));
        let mut client = lab.connect().await;
        assert_eq!(
            next_share(&lab, &mut client).await,
            Share::Offer(Vec::new())
        );
        let (pasted, ()) = tokio::join!(client.paste(text()), async {
            let (id, format) = lab.next_request_for_content().await;
            assert_eq!(format, Format::Text);
            // An answer to a request that nobody made changes nothing.
            for (id, bytes) in [(id + 1, vec![9]), (id, vec![65, 0, 0, 0])] {
                let bytes = Some(bytes);
                lab.clipboard.receive(Share::Content { id, bytes });
            }
        });
        assert_eq!(pasted, Some(vec![65, 0, 0, 0]));

        client.copy(vec![(html(), b"<b>\0".to_vec())]).await;
        assert_eq!(
            next_share(&lab, &mut client).await,
            Share::Offer(vec![Format::Html])
        );
        // A desktop that starts later learns it too.
        lab.clipboard.desktop_started();
        assert_eq!(
            next_share(&lab, &mut client).await,
            Share::Offer(vec![Format::Html])
        );
        for (format, expected) in [
            (Format::Html, Some(b"<b>\0".to_vec())),
            (Format::Image, None),
        ] {
            lab.clipboard.receive(Share::Request { id: 7, format });
            assert_eq!(
                next_share(&lab, &mut client).await,
                Share::Content {
                    id: 7,
                    bytes: expected
                }
            );
        }
    })
    .await;
}

#[tokio::test]
async fn sound_plays_only_while_a_client_listens() {
    with_server(async |lab| {
        for value in [1, 2] {
            let mut client = lab.connect().await;
            // Nobody listens before the client chose a format.
            lab.sound.receive(vec![9; 400]);
            while lab.listening.try_recv() != Ok(true) {
                client.read().await.unwrap();
            }
            // A desktop that starts later is told too.
            lab.sound.desktop_started();
            assert_eq!(lab.listening.try_recv(), Ok(true));
            lab.sound.receive(vec![value; 400]);
            while client.sound.lock().unwrap().is_empty() {
                client.read().await.unwrap();
            }
            assert_eq!(*client.sound.lock().unwrap(), [value; 400]);
            drop(client);
            while lab.listening.try_recv() != Ok(false) {
                sleep(Duration::from_millis(10)).await;
            }
        }
    })
    .await;
}

#[tokio::test]
async fn sound_that_nobody_takes_is_dropped() {
    let sound = Sound::new(|_| {});
    let (sender, mut events) = mpsc::unbounded_channel();
    ServerEventSender::set_sender(&mut sound.clone(), sender);
    sound.listen_for_test();
    for _ in 0..100 {
        sound.receive(vec![1; 4]);
    }
    let mut waiting = 0;
    while events.try_recv().is_ok() {
        waiting += 1;
    }
    assert_eq!(waiting, 8);
}

#[tokio::test]
async fn client_gets_an_answer_when_the_desktop_ends() {
    with_server(async |lab| {
        lab.clipboard.receive(Share::Offer(vec![Format::Html]));
        let mut client = lab.connect().await;
        let (pasted, ()) = tokio::join!(client.paste(html()), async {
            lab.next_request_for_content().await;
            lab.clipboard.desktop_ended();
        });
        assert_eq!(pasted, None);
        while !client.clipboard.lock().unwrap().offered.is_empty() {
            client.read().await.unwrap();
        }
    })
    .await;
}

struct OnePassword;

#[async_trait::async_trait]
impl Accounts for OnePassword {
    async fn admit(&self, credentials: &Credentials) -> bool {
        credentials.username == "anna" && credentials.password == "right"
    }

    fn left(&self) {}
}

async fn with_form(scenario: impl AsyncFnOnce(Lab)) {
    with_login(Login::Form(Arc::new(OnePassword)), String::new(), scenario).await;
}

impl Lab {
    async fn connect_without_nla(&self, password: &str) -> Option<Client> {
        let size = DesktopSize {
            width: 800,
            height: 600,
        };
        Client::connect_without_nla(self.address, &self.public_key, "anna", password, size)
            .await
            .ok()
    }
}

/// Types the text and presses Enter.
async fn type_line(client: &mut Client, text: &str) {
    let mut events: Vec<_> = text
        .encode_utf16()
        .map(|unit| FastPathInputEvent::UnicodeKeyboardEvent(KeyboardFlags::empty(), unit))
        .collect();
    for flags in [KeyboardFlags::empty(), KeyboardFlags::RELEASE] {
        events.push(FastPathInputEvent::KeyboardEvent(flags, 0x1C));
    }
    for pdu in ironrdp_session::encode_fastpath_input(&events).unwrap() {
        client.framed.write_all(&pdu).await.unwrap();
    }
}

/// Reads until nothing new arrives for a moment.
async fn settle(client: &mut Client) {
    while let Ok(result) = timeout(Duration::from_millis(500), client.read()).await {
        result.unwrap();
    }
}

#[tokio::test]
async fn client_without_nla_sees_the_desktop_only_after_the_form() {
    with_form(async |lab| {
        let mut client = lab.connect_without_nla("").await.unwrap();
        let _viewing = lab.admit().await;
        settle(&mut client).await;
        let form = client.image.data().to_vec();
        assert!(form.chunks(4).any(|pixel| pixel != &form[..4]), "blank");

        type_line(&mut client, "wrong").await;
        settle(&mut client).await;
        assert!(client.image.data() != form, "the form reports no failure");
        // Neither an image of the desktop nor input to it.
        assert_eq!(lab.captures(), 0);
        assert!(lab.actions.lock().unwrap().is_empty());

        type_line(&mut client, "right").await;
        see_picture(&mut client).await;
        assert_eq!(lab.captures(), 1);
        type_line(&mut client, "").await;
        let enter = Held::Key {
            code: 0x1C,
            extended: false,
        };
        while lab.actions.lock().unwrap().len() < 2 {
            sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            *lab.actions.lock().unwrap(),
            [Action::Down(enter), Action::Up(enter)]
        );
    })
    .await;
}

#[tokio::test]
async fn password_that_the_client_sends_skips_the_form() {
    with_form(async |lab| {
        let mut client = lab.connect_without_nla("right").await.unwrap();
        let _viewing = lab.admit().await;
        see_picture(&mut client).await;
        type_line(&mut client, "").await;
        while lab.actions.lock().unwrap().is_empty() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn guessing_in_the_form_blocks_the_address() {
    with_form(async |lab| {
        for tries in [3, 2] {
            let mut client = loop {
                if let Some(client) = lab.connect_without_nla("").await {
                    break client;
                }
                sleep(Duration::from_millis(50)).await;
            };
            let _viewing = lab.admit().await;
            for _ in 0..tries {
                settle(&mut client).await;
                type_line(&mut client, "wrong").await;
            }
            if tries == 3 {
                wait_for_disconnect(&mut client).await;
            } else {
                settle(&mut client).await;
            }
        }
        // Time for the server to notice that the last client left.
        sleep(Duration::from_millis(500)).await;
        assert!(lab.connect_without_nla("right").await.is_none());
        assert_eq!(lab.captures(), 0);
    })
    .await;
}

#[tokio::test]
async fn sizes_of_the_client_window_are_passed_on() {
    with_server(async |lab| {
        let mut client = lab.connect().await;
        assert_eq!(lab.sizes.try_recv(), Ok((800, 600)));
        let _viewing = lab.admit().await;
        see_picture(&mut client).await;
        for (size, shown) in [((1300, 851), (1280, 800)), ((640, 480), (640, 480))] {
            while !client.ask_for_size(size.0, size.1).await {
                client.read().await.unwrap();
            }
            loop {
                if let Ok(asked) = lab.sizes.try_recv() {
                    assert_eq!(asked, size);
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
            // Works after a change of size too.
            let frames = lab.frames.lock().unwrap().clone().unwrap();
            assert!(frames.try_send(Update::Image(picture(shown))).is_ok());
            see_picture_of(&mut client, shown).await;
        }
    })
    .await;
}

#[tokio::test]
async fn client_gets_the_shape_of_the_pointer() {
    use crate::pointer::Shape;

    with_server(async |lab| {
        let mut client = lab.connect().await;
        let _viewing = lab.admit().await;
        see_picture(&mut client).await;
        let shape = |pixels| Pointer::Shape(Shape::new(2, 1, (1, 0), pixels).unwrap());
        // Red and transparent, black and white.
        for (pixels, expected) in [
            (
                Pixels::Alpha(vec![0, 0, 255, 255, 0, 0, 0, 0]),
                [255, 0, 0, 255, 0, 0, 0, 0],
            ),
            (
                Pixels::Masked {
                    mask: vec![0, 0],
                    color: vec![0, 0, 0, 255, 255, 255],
                },
                [0, 0, 0, 255, 255, 255, 255, 255],
            ),
        ] {
            let updates = lab.frames.lock().unwrap().clone().unwrap();
            assert!(updates.try_send(Update::Pointer(shape(pixels))).is_ok());
            client.pointer = None;
            let pointer = loop {
                client.read().await.unwrap();
                if let Some(pointer) = &client.pointer {
                    break pointer;
                }
            };
            assert_eq!((pointer.width, pointer.height), (2, 1));
            assert_eq!((pointer.hotspot_x, pointer.hotspot_y), (1, 0));
            assert_eq!(pointer.bitmap_data, expected);
        }
    })
    .await;
}

#[tokio::test]
async fn losing_the_desktop_disconnects_the_viewer() {
    with_server(async |lab| {
        let mut client = lab.connect().await;
        let _viewing = lab.admit().await;
        see_picture(&mut client).await;
        lab.frames.lock().unwrap().take();
        wait_for_disconnect(&mut client).await;
        assert_eq!(lab.captures(), 1);
    })
    .await;
}

#[tokio::test]
async fn window_notices_when_the_viewer_leaves() {
    with_server(async |lab| {
        let client = lab.connect().await;
        let mut viewing = lab.admit().await;
        drop(client);
        while viewing.view(Instant::now()).can_stop {
            sleep(Duration::from_millis(10)).await;
            viewing.tick();
        }
    })
    .await;
}

#[tokio::test]
async fn wrong_password_never_reaches_the_window() {
    with_server(async |lab| {
        assert!(lab.log_in("wrong").await.is_err());
        // A later login works, and its request is the only one.
        let _client = lab.connect().await;
        lab.next_request().await;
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

#[tokio::test]
async fn repeated_wrong_passwords_block_even_the_right_one() {
    with_server(async |lab| {
        for _ in 0..5 {
            assert!(lab.log_in("wrong").await.is_err());
        }
        // Give the server time to finish the last connection, which might refuse this one too.
        sleep(Duration::from_millis(200)).await;
        for _ in 0..3 {
            assert!(lab.log_in(&lab.password).await.is_err());
        }
        assert!(lab.requests.try_recv().is_err());
    })
    .await;
}
