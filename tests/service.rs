//! The installed service, seen by a client. Run as administrator after `winrdpd install`, one test at
//! a time, with an account in `WINRDPD_USER` and `WINRDPD_PASSWORD` that has logged in before.

#[path = "support/client.rs"]
mod client;

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use client::Client;
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    FileDescriptor,
};
use ironrdp_connector::DesktopSize;
use ironrdp_pdu::input::MousePdu;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse::PointerFlags;
use ironrdp_tokio::FramedWrite as _;
use rcgen::KeyPair;
use tokio::time::timeout;

const PRIVATE: &str = r"C:\Program Files\WinRDPd\private";
const NO_FLAGS: KeyboardFlags = KeyboardFlags::empty();
const CONTROL: (u8, KeyboardFlags) = (0x1D, NO_FLAGS);
const PAUSE: Duration = Duration::from_secs(1);
/// Enough for Windows to show the desktop, but not to create a new user profile.
const LOGIN: Duration = Duration::from_secs(8);

/// A server that says nothing must end the test.
const CONNECTION: Duration = Duration::from_secs(30);

/// Far more than the programs of Windows need that the tests run.
const COMMAND: Duration = Duration::from_secs(15);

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
    let size = DesktopSize {
        width: 800,
        height: 600,
    };
    let address = ([127, 0, 0, 1], 3390).into();
    let client = Client::log_in(address, key.public_key_raw(), username, password, size);
    timeout(CONNECTION, client)
        .await
        .expect("the server does not answer")
}

/// Something in the public directory that nobody else uses. Every user can read and write there.
fn public(name: &str) -> PathBuf {
    let path = Path::new(r"C:\Users\Public").join(format!("{}-{name}", std::process::id()));
    assert!(!path.exists(), "{} exists", path.display());
    path
}

/// Runs a program to its end, or ends it after the limit. Blocks the thread.
fn output_within(mut command: Command, limit: Duration) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().unwrap();
    // The program would wait for ever on a full pipe that nobody reads.
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let start = Instant::now();
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if start.elapsed() < limit => thread::sleep(Duration::from_millis(20)),
            Ok(None) => break Err(io::ErrorKind::TimedOut.into()),
            Err(error) => break Err(error),
        }
    };
    if ended.is_err() {
        child.kill()?;
        child.wait()?;
    }
    Ok(Output {
        status: ended?,
        stdout: reader.join().unwrap()?,
        stderr: Vec::new(),
    })
}

/// What a program of Windows prints. It must succeed. The runtime goes on in the meantime.
async fn run(program: &str, arguments: &[&str]) -> String {
    let mut command = Command::new(program);
    command.args(arguments);
    let output = tokio::task::spawn_blocking(move || output_within(command, COMMAND))
        .await
        .unwrap()
        .unwrap_or_else(|error| panic!("{program}: {error}"));
    assert!(output.status.success(), "{program}: {}", output.status);
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The numbers of the processes of the test user that run this program.
async fn processes(program: &str) -> BTreeSet<u32> {
    let user = format!("username eq {}", std::env::var("WINRDPD_USER").unwrap());
    let image = format!("imagename eq {program}");
    let arguments = ["/nh", "/fo", "csv", "/fi", &user, "/fi", &image];
    // Without a match there is a line of text instead.
    run("tasklist", &arguments)
        .await
        .lines()
        .filter_map(|line| line.split('"').nth(3)?.parse().ok())
        .collect()
}

/// Reads for a while and returns the last image and how many updates arrived.
async fn watch(client: &mut Client, duration: Duration) -> (Vec<u8>, usize) {
    let start = Instant::now();
    let mut updates = 0;
    while let Some(left) = duration.checked_sub(start.elapsed()) {
        if let Some(result) = client.read_within(left).await {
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

#[test]
fn program_that_takes_too_long_is_ended() {
    let mut command = Command::new("ping");
    command.args(["-n", "60", "127.0.0.1"]);
    let start = Instant::now();
    let error = output_within(command, Duration::from_millis(200)).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_secs(30));
}

#[tokio::test]
async fn long_output_of_a_program_arrives() {
    const LINE: &str = "0123456789012345678901234567890123456789";
    // More than a pipe holds.
    let count = ["/c", "for", "/l", "%i", "in", "(1,1,5000)", "do", "@echo"];
    let output = run("cmd", &[&count[..], &[LINE]].concat()).await;
    assert_eq!(output.lines().filter(|line| *line == LINE).count(), 5000);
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

/// Opens the Run dialog with this text in it.
async fn run_dialog(client: &mut Client, text: &str) {
    let content: Vec<u8> = text
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect();
    let format = ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT);
    client.copy(vec![(format, content)]).await;
    // Windows and R.
    press(client, &[(0x5B, KeyboardFlags::EXTENDED), (0x13, NO_FLAGS)]).await;
    watch(client, 2 * PAUSE).await;
    // Ctrl+V.
    press(client, &[CONTROL, (0x2F, NO_FLAGS)]).await;
    watch(client, PAUSE).await;
}

#[tokio::test]
#[ignore = "needs a service that was installed with without-nla"]
async fn login_form_leads_to_the_desktop() {
    let account = |name| std::env::var(name).expect("set WINRDPD_USER and WINRDPD_PASSWORD");
    let key = fs::read(Path::new(PRIVATE).join("key.der")).unwrap();
    let key = KeyPair::try_from(key).unwrap();
    let size = DesktopSize {
        width: 1024,
        height: 768,
    };
    let user = account("WINRDPD_USER");
    let address = ([127, 0, 0, 1], 3390).into();
    let client = Client::connect_without_nla(address, key.public_key_raw(), &user, "", size);
    let mut client = timeout(CONNECTION, client)
        .await
        .expect("the server does not answer")
        .unwrap();
    let (form, _) = watch(&mut client, 2 * PAUSE).await;
    let colors: BTreeSet<_> = form.chunks(4).collect();
    // The smooth edges of the letters have many colors.
    println!("{} colors in the form", colors.len());
    assert!(colors.len() > 20);

    let events: Vec<_> = account("WINRDPD_PASSWORD")
        .encode_utf16()
        .map(|unit| FastPathInputEvent::UnicodeKeyboardEvent(NO_FLAGS, unit))
        .collect();
    for pdu in ironrdp_session::encode_fastpath_input(&events).unwrap() {
        client.framed.write_all(&pdu).await.unwrap();
    }
    press(&mut client, &[(0x1C, NO_FLAGS)]).await;
    let (desktop, updates) = watch(&mut client, LOGIN).await;
    println!("{updates} updates after the login");
    assert!(difference(&form, &desktop) > 0.5);
}

#[tokio::test]
#[ignore = "needs the installed service and opens the Run dialog"]
async fn text_is_copied_in_both_directions() {
    const TEXT: &str = "però 😀 winrdpd";
    let format = ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT);
    let mut client = log_in().await;
    watch(&mut client, LOGIN).await;
    run_dialog(&mut client, TEXT).await;
    // Select everything.
    press(&mut client, &[CONTROL, (0x1E, NO_FLAGS)]).await;
    watch(&mut client, PAUSE).await;
    client.clipboard.lock().unwrap().offered.clear();
    // Copy.
    press(&mut client, &[CONTROL, (0x2E, NO_FLAGS)]).await;
    let pasted = timeout(Duration::from_secs(10), client.paste(format)).await;
    // Escape.
    press(&mut client, &[(0x01, NO_FLAGS)]).await;
    let bytes = pasted.expect("nothing was copied").expect("no content");
    let units: Vec<_> = bytes
        .chunks(2)
        .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
        .collect();
    assert_eq!(String::from_utf16(&units).unwrap(), format!("{TEXT}\0"));
}

/// Pastes into a program that starts empty, then copies what it made of the content.
async fn paste_and_copy(
    program: &str,
    format: ClipboardFormat,
    content: Vec<u8>,
    is_selected: bool,
) -> Vec<u8> {
    let mut client = log_in().await;
    watch(&mut client, LOGIN).await;
    let before = processes(program).await;
    run_dialog(&mut client, program).await;
    // Enter.
    press(&mut client, &[(0x1C, NO_FLAGS)]).await;
    watch(&mut client, Duration::from_secs(6)).await;
    client.copy(vec![(format.clone(), content)]).await;
    watch(&mut client, PAUSE).await;
    press(&mut client, &[CONTROL, (0x2F, NO_FLAGS)]).await;
    watch(&mut client, 2 * PAUSE).await;
    if !is_selected {
        // Select everything.
        press(&mut client, &[CONTROL, (0x1E, NO_FLAGS)]).await;
        watch(&mut client, PAUSE).await;
    }
    client.clipboard.lock().unwrap().offered.clear();
    press(&mut client, &[CONTROL, (0x2E, NO_FLAGS)]).await;
    let copied = timeout(Duration::from_secs(10), client.paste(format)).await;
    // Closing the window would ask whether to save. Those that ran before are not ours.
    let after = processes(program).await;
    let started: Vec<_> = after.difference(&before).collect();
    assert_eq!(started.len(), 1, "which one did the test start?");
    run("taskkill", &["/f", "/pid", &started[0].to_string()]).await;
    copied.expect("nothing was copied").expect("no content")
}

#[tokio::test]
#[ignore = "needs the installed service and opens Paint"]
async fn images_are_copied_in_both_directions() {
    const SIDE: i32 = 16;
    const COLOR: [u8; 3] = [10, 200, 60];
    let mut image = 40_u32.to_le_bytes().to_vec();
    image.extend(SIDE.to_le_bytes());
    image.extend(SIDE.to_le_bytes());
    // One plane, 24 bits per pixel, no compression.
    image.extend([1, 0, 24, 0]);
    image.resize(40, 0);
    image.extend(COLOR.repeat((SIDE * SIDE) as usize));
    let format = ClipboardFormat::new(ClipboardFormatId::CF_DIB);
    // Paint selects what it pasted. Everything would be the whole canvas.
    let copied = paste_and_copy("mspaint.exe", format, image, true).await;
    let number = |at: usize| i32::from_le_bytes(copied[at..at + 4].try_into().unwrap());
    let bits = copied[14];
    println!("{} × {} with {bits} bits", number(4), number(8));
    assert_eq!((number(4), number(8).abs()), (SIDE, SIDE));
    // Rows of 16 pixels need no padding.
    let last = &copied[copied.len() - usize::from(bits / 8)..];
    assert_eq!(last[..3], COLOR);
}

#[tokio::test]
#[ignore = "needs the installed service and opens WordPad"]
async fn rich_text_is_copied_in_both_directions() {
    let format = ClipboardFormat::new(ClipboardFormatId::new(0xC100))
        .with_name(ClipboardFormatName::new_static("Rich Text Format"));
    let text = br"{\rtf1\ansi plain {\b winrdpd}}".to_vec();
    let copied = paste_and_copy("wordpad.exe", format, text, false).await;
    let copied = String::from_utf8_lossy(&copied);
    println!("{copied}");
    let bold = copied.find(r"\b").expect("nothing is bold");
    assert!(copied[bold..].contains("winrdpd"));
}

#[tokio::test]
#[ignore = "needs the installed service and opens an Explorer window"]
async fn files_are_copied_in_both_directions() {
    const PASTE: Duration = Duration::from_secs(8);
    let root = &public("winrdpd-files");
    fs::create_dir(root).unwrap();
    // Larger than one part.
    let content: Vec<u8> = (0..3_000_000_u32).map(|at| (at % 251) as u8).collect();

    let mut client = log_in().await;
    watch(&mut client, LOGIN).await;
    run_dialog(&mut client, &format!("explorer {}", root.display())).await;
    // Enter.
    press(&mut client, &[(0x1C, NO_FLAGS)]).await;
    watch(&mut client, Duration::from_secs(5)).await;
    let directory = FileDescriptor::new("però").with_attributes(ClipboardFileAttributes::DIRECTORY);
    let file = FileDescriptor::new("data.bin")
        .with_relative_path("però")
        .with_file_size(content.len() as u64);
    client
        .copy_files(vec![(directory, Vec::new()), (file, content.clone())])
        .await;
    watch(&mut client, PAUSE).await;
    press(&mut client, &[CONTROL, (0x2F, NO_FLAGS)]).await;
    let start = Instant::now();
    let pasted = loop {
        watch(&mut client, PAUSE / 4).await;
        let pasted = fs::read(root.join("però").join("data.bin")).unwrap_or_default();
        // Explorer gives the file its size first.
        if pasted == content || start.elapsed() > PASTE {
            break pasted;
        }
    };
    println!("{} bytes pasted after {:?}", pasted.len(), start.elapsed());

    client.clipboard.lock().unwrap().offered.clear();
    // Select everything and copy.
    press(&mut client, &[CONTROL, (0x1E, NO_FLAGS)]).await;
    watch(&mut client, PAUSE).await;
    press(&mut client, &[CONTROL, (0x2E, NO_FLAGS)]).await;
    let list =
        ClipboardFormat::new(ClipboardFormatId::new(0)).with_name(ClipboardFormatName::FILE_LIST);
    let copied = timeout(PASTE, async {
        client.paste(list).await?;
        let (files, lock) = client.clipboard.lock().unwrap().remote_files.clone();
        let names: Vec<_> = files.iter().map(|file| file.name.clone()).collect();
        println!("copied {names:?}");
        let part = Some((1_000_000, 2_000_000));
        client.read_file(lock, names.len() as i32 - 1, part).await
    })
    .await;
    // Alt+F4 closes the window.
    press(&mut client, &[(0x38, NO_FLAGS), (0x3E, NO_FLAGS)]).await;
    // Explorer lets go of the directory a moment later.
    let start = Instant::now();
    while let Err(error) = fs::remove_dir_all(root) {
        assert!(start.elapsed() < PASTE, "{error}");
        watch(&mut client, PAUSE).await;
    }
    assert!(pasted == content, "wrong content on the desktop");
    let copied = copied.expect("nothing was copied").expect("no content");
    assert!(
        copied == content[1_000_000..],
        "wrong content on the client"
    );
}

#[tokio::test]
#[ignore = "needs the installed service, an output device and the Windows Audio service"]
async fn client_hears_what_the_session_plays() {
    const RATE: usize = 44_100;
    const TONE: f64 = 440.0;
    // Two seconds, one channel of 16 bits.
    let samples: Vec<u8> = (0..2 * RATE)
        .map(|at| at as f64 / RATE as f64 * TONE * std::f64::consts::TAU)
        .flat_map(|angle| ((angle.sin() * 8000.0) as i16).to_le_bytes())
        .collect();
    let length = samples.len() as u32;
    let mut wave = b"RIFF".to_vec();
    wave.extend((36 + length).to_le_bytes());
    wave.extend(b"WAVEfmt ");
    wave.extend(16_u32.to_le_bytes());
    wave.extend([1, 0, 1, 0]);
    wave.extend((RATE as u32).to_le_bytes());
    wave.extend((2 * RATE as u32).to_le_bytes());
    wave.extend([2, 0, 16, 0]);
    wave.extend(b"data");
    wave.extend(length.to_le_bytes());
    wave.extend(samples);
    let path = &public("winrdpd-test.wav");
    fs::write(path, wave).unwrap();

    let mut client = log_in().await;
    watch(&mut client, LOGIN).await;
    let play = format!(
        "powershell -NoProfile -WindowStyle Hidden (New-Object Media.SoundPlayer '{}').PlaySync()",
        path.display()
    );
    run_dialog(&mut client, &play).await;
    client.sound.lock().unwrap().clear();
    // Enter.
    press(&mut client, &[(0x1C, NO_FLAGS)]).await;
    // Its first start in a new session takes several seconds.
    watch(&mut client, Duration::from_secs(16)).await;
    fs::remove_file(path).unwrap();

    // The left channel. A tone crosses zero upwards once in each period.
    let heard: Vec<_> = client
        .sound
        .lock()
        .unwrap()
        .chunks(4)
        .map(|frame| i16::from_le_bytes([frame[0], frame[1]]))
        .collect();
    let first = heard.iter().position(|sample| sample.abs() > 100);
    let last = heard.iter().rposition(|sample| sample.abs() > 100);
    let tone = &heard[first.expect("only silence")..=last.unwrap()];
    let seconds = tone.len() as f64 / RATE as f64;
    let periods = tone.windows(2).filter(|pair| pair[0] < 0 && pair[1] >= 0);
    let frequency = periods.count() as f64 / seconds;
    println!("{seconds:.2} s of {frequency:.0} Hz");
    assert!((frequency - TONE).abs() < 5.0 && (1.8..2.2).contains(&seconds));
}

#[tokio::test]
#[ignore = "needs the installed service and an account other than the current one"]
async fn client_must_leave_when_another_user_takes_the_console() {
    // Marks the own session. `query session` starts the same program, but fails even when it worked.
    let sessions = run("qwinsta", &[]).await;
    let own = sessions.lines().find(|line| line.starts_with('>')).unwrap();
    let id = own
        .split_whitespace()
        .find(|word| word.parse::<u32>().is_ok())
        .unwrap();

    let mut client = log_in().await;
    watch(&mut client, LOGIN).await;
    run("tscon", &[id, "/dest:console"]).await;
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

#[tokio::test]
#[ignore = "needs the installed service and changes the resolution until the client leaves"]
async fn desktop_follows_the_size_of_the_client_window() {
    let mut client = log_in().await;
    watch(&mut client, LOGIN).await;
    let size = |client: &Client| (client.image.width(), client.image.height());
    // The size that the client connected with.
    assert_eq!(size(&client), (800, 600));
    // Windows shows no pointer until somebody moves the mouse.
    let event = FastPathInputEvent::MouseEvent(MousePdu {
        flags: PointerFlags::MOVE,
        number_of_wheel_rotation_units: 0,
        x_position: 300,
        y_position: 200,
    });
    for pdu in ironrdp_session::encode_fastpath_input(&[event]).unwrap() {
        client.framed.write_all(&pdu).await.unwrap();
    }
    watch(&mut client, PAUSE).await;
    assert!(client.pointer.is_some(), "no pointer");
    assert!(client.ask_for_size(1300, 850).await);
    let (image, _) = watch(&mut client, Duration::from_secs(4)).await;
    let (width, height) = size(&client);
    println!("1300 × 850 became {width} × {height}");
    assert!(width > 800 && width <= 1300 && height <= 850);
    assert!(
        image.chunks(4).any(|pixel| pixel != &image[..4]),
        "blank image"
    );
}
