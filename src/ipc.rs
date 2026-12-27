//! Messages between the processes of the service.
//!
//! The network process handles hostile data, so the others treat everything it sends as
//! hostile too. A message is a length, a tag and fields in little endian order.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4};

use crate::capture::{BYTES_PER_PIXEL, Frame};
use crate::display::PIXEL_LIMIT;
use crate::input::{Action, Held};
use crate::pointer::{Pixels, Pointer, Shape};
use crate::share::{CONTENT_LIMIT, FILE_LIMIT, File, Format, Kind, Share, is_safe_path};
use crate::sound::{BLOCK_LIMIT, FRAME};

pub trait Message: Sized {
    /// The largest encoded size, checked before any allocation.
    const LIMIT: usize;
    fn encode(&self, output: &mut Vec<u8>);
    fn decode(input: &mut Fields<'_>) -> Option<Self>;
}

/// From the service to the network process.
pub enum ToNetwork {
    /// Always the first message.
    Settings {
        certificate: Vec<u8>,
        key: Vec<u8>,
        with_nla: bool,
    },
    /// Answers the login with the same number. The console follows if it was admitted.
    Answer { login: u32, admitted: bool },
    /// Answers the arrival with the same number.
    Welcome { arrival: u32, allowed: bool },
    /// The client must leave.
    End,
    /// The console helper must end. It releases all keys first.
    NoConsole,
    /// Handles, valid in the receiving process, of the pipes to a new console helper.
    Console { read: u64, write: u64 },
    /// The same for a new process of the user.
    Session { read: u64, write: u64 },
}

/// From the network process to the service.
///
/// Without `Debug`, so that no password can reach a log.
#[derive(PartialEq, Eq)]
pub enum FromNetwork {
    /// The client wants to log in with these Windows credentials.
    LogIn {
        login: u32,
        username: String,
        domain: String,
        password: String,
    },
    /// Clients can connect from now on.
    Listening,
    /// A client connected and asks whether it may try to log in.
    Arrived {
        arrival: u32,
        client: SocketAddrV4,
    },
    /// Windows refused the client during NLA, before there was anything to ask the service.
    Failed,
    /// The client left, and nothing needs the console any more.
    Left,
    /// The client pressed Ctrl+Alt+Del.
    SecureAttention,
    Log(String),
}

/// From the network process to the console helper.
#[derive(Debug, PartialEq, Eq)]
pub enum ToConsole {
    /// Starts with a complete image, also when the capture already runs.
    Capture(bool),
    /// At most [`ACTIONS_PER_MESSAGE`].
    Input(Vec<Action>),
    /// Changes to the best resolution for a client of this size.
    Fit(u32, u32),
}

/// From the console helper to the network process.
pub enum FromConsole {
    Size(u32, u32),
    Image(Frame),
    Pointer(Pointer),
}

/// From the network process to the process of the user.
#[derive(Debug, PartialEq, Eq)]
pub enum ToSession {
    Share(Share),
    /// Whether the client wants to hear what the session plays.
    Listen(bool),
}

/// From the process of the user to the network process.
#[derive(Debug, PartialEq, Eq)]
pub enum FromSession {
    Share(Share),
    Log(String),
    /// At most [`BLOCK_LIMIT`] bytes of samples.
    Sound(Vec<u8>),
}

pub const ACTIONS_PER_MESSAGE: usize = 256;
/// In bytes. Well below the limit of a message.
const LOG_LIMIT: usize = 2000;

/// Makes a line for the log fit into a message.
pub fn shortened(line: &str) -> String {
    line[..line.floor_char_boundary(LOG_LIMIT)].to_owned()
}

pub fn send<M: Message>(output: &mut impl Write, message: &M) -> io::Result<()> {
    output.write_all(&encoded(message)?)?;
    output.flush()
}

/// The complete message with its length. Fails if it is too long.
pub fn encoded<M: Message>(message: &M) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; 4];
    message.encode(&mut bytes);
    let length = bytes.len() - 4;
    if length > M::LIMIT {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    bytes[..4].copy_from_slice(&(length as u32).to_le_bytes());
    Ok(bytes)
}

pub fn receive<M: Message>(input: &mut impl Read) -> io::Result<M> {
    let mut length = [0; 4];
    input.read_exact(&mut length)?;
    let length = u32::from_le_bytes(length) as usize;
    if length > M::LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes)?;
    let mut fields = Fields(&bytes);
    M::decode(&mut fields)
        .filter(|_| fields.0.is_empty())
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

/// The part of a message that was not read yet.
pub struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, length: usize) -> Option<&'a [u8]> {
        let (taken, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(taken)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    fn u8(&mut self) -> Option<u8> {
        self.array().map(|[byte]| byte)
    }

    fn bool(&mut self) -> Option<bool> {
        match self.u8()? {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        }
    }

    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_le_bytes)
    }

    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_le_bytes)
    }

    fn i32(&mut self) -> Option<i32> {
        self.array().map(i32::from_le_bytes)
    }

    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_le_bytes)
    }

    fn bytes(&mut self) -> Option<Vec<u8>> {
        let length = self.u32()? as usize;
        self.take(length).map(<[u8]>::to_vec)
    }

    fn text(&mut self) -> Option<String> {
        String::from_utf8(self.bytes()?).ok()
    }
}

fn put_bytes(output: &mut Vec<u8>, bytes: &[u8]) {
    // Too long a field makes the message exceed its limit, which `send` refuses.
    output.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    output.extend_from_slice(bytes);
}

fn put_pipes(output: &mut Vec<u8>, tag: u8, read: u64, write: u64) {
    output.push(tag);
    output.extend_from_slice(&read.to_le_bytes());
    output.extend_from_slice(&write.to_le_bytes());
}

impl Message for ToNetwork {
    const LIMIT: usize = 64 * 1024;

    fn encode(&self, output: &mut Vec<u8>) {
        match self {
            Self::Settings {
                certificate,
                key,
                with_nla,
            } => {
                output.push(0);
                put_bytes(output, certificate);
                put_bytes(output, key);
                output.push((*with_nla).into());
            }
            Self::Console { read, write } => put_pipes(output, 1, *read, *write),
            Self::Session { read, write } => put_pipes(output, 4, *read, *write),
            Self::Answer { login, admitted } => {
                output.push(2);
                output.extend_from_slice(&login.to_le_bytes());
                output.push((*admitted).into());
            }
            Self::End => output.push(3),
            Self::NoConsole => output.push(6),
            Self::Welcome { arrival, allowed } => {
                output.push(5);
                output.extend_from_slice(&arrival.to_le_bytes());
                output.push((*allowed).into());
            }
        }
    }

    fn decode(input: &mut Fields<'_>) -> Option<Self> {
        Some(match input.u8()? {
            0 => Self::Settings {
                certificate: input.bytes()?,
                key: input.bytes()?,
                with_nla: input.bool()?,
            },
            1 => Self::Console {
                read: input.u64()?,
                write: input.u64()?,
            },
            2 => Self::Answer {
                login: input.u32()?,
                admitted: input.bool()?,
            },
            3 => Self::End,
            4 => Self::Session {
                read: input.u64()?,
                write: input.u64()?,
            },
            5 => Self::Welcome {
                arrival: input.u32()?,
                allowed: input.bool()?,
            },
            6 => Self::NoConsole,
            _ => return None,
        })
    }
}

impl Message for FromNetwork {
    const LIMIT: usize = 8 * 1024;

    fn encode(&self, output: &mut Vec<u8>) {
        match self {
            Self::SecureAttention => output.push(0),
            Self::Log(text) => {
                output.push(1);
                put_bytes(output, text.as_bytes());
            }
            Self::LogIn {
                login,
                username,
                domain,
                password,
            } => {
                output.push(2);
                output.extend_from_slice(&login.to_le_bytes());
                for text in [username, domain, password] {
                    put_bytes(output, text.as_bytes());
                }
            }
            Self::Left => output.push(3),
            Self::Arrived { arrival, client } => {
                output.push(4);
                output.extend_from_slice(&arrival.to_le_bytes());
                output.extend_from_slice(&client.ip().octets());
                output.extend_from_slice(&client.port().to_le_bytes());
            }
            Self::Failed => output.push(5),
            Self::Listening => output.push(6),
        }
    }

    fn decode(input: &mut Fields<'_>) -> Option<Self> {
        Some(match input.u8()? {
            0 => Self::SecureAttention,
            1 => Self::Log(input.text()?),
            2 => Self::LogIn {
                login: input.u32()?,
                username: input.text()?,
                domain: input.text()?,
                password: input.text()?,
            },
            3 => Self::Left,
            4 => Self::Arrived {
                arrival: input.u32()?,
                client: SocketAddrV4::new(Ipv4Addr::from(input.array::<4>()?), input.u16()?),
            },
            5 => Self::Failed,
            6 => Self::Listening,
            _ => return None,
        })
    }
}

impl Message for ToConsole {
    const LIMIT: usize = 1 + ACTIONS_PER_MESSAGE * 9;

    fn encode(&self, output: &mut Vec<u8>) {
        match self {
            Self::Capture(on) => output.extend_from_slice(&[0, (*on).into()]),
            Self::Input(actions) => {
                output.push(1);
                for action in actions {
                    encode_action(*action, output);
                }
            }
            Self::Fit(width, height) => {
                output.push(2);
                output.extend_from_slice(&width.to_le_bytes());
                output.extend_from_slice(&height.to_le_bytes());
            }
        }
    }

    fn decode(input: &mut Fields<'_>) -> Option<Self> {
        Some(match input.u8()? {
            0 => Self::Capture(input.bool()?),
            1 => {
                let mut actions = Vec::new();
                while !input.0.is_empty() {
                    // The limit in bytes allows more of the short ones.
                    if actions.len() == ACTIONS_PER_MESSAGE {
                        return None;
                    }
                    actions.push(decode_action(input)?);
                }
                Self::Input(actions)
            }
            2 => Self::Fit(input.u32()?, input.u32()?),
            _ => return None,
        })
    }
}

/// At most nine bytes.
fn encode_action(action: Action, output: &mut Vec<u8>) {
    let (tag, numbers): (u8, &[i32]) = match action {
        Action::Down(held) => return encode_held(0, held, output),
        Action::Up(held) => return encode_held(1, held, output),
        Action::MoveTo(x, y) => (2, &[x, y]),
        Action::MoveBy(x, y) => (3, &[x, y]),
        Action::Wheel(amount) => (4, &[amount]),
        Action::HorizontalWheel(amount) => (5, &[amount]),
    };
    output.push(tag);
    for number in numbers {
        output.extend_from_slice(&number.to_le_bytes());
    }
}

fn encode_held(tag: u8, held: Held, output: &mut Vec<u8>) {
    let (kind, value) = match held {
        Held::Key {
            code,
            extended: false,
        } => (0, code.into()),
        Held::Key {
            code,
            extended: true,
        } => (1, code.into()),
        Held::Unicode(unit) => (2, unit),
        Held::Left => (3, 0),
        Held::Right => (4, 0),
        Held::Middle => (5, 0),
        Held::X1 => (6, 0),
        Held::X2 => (7, 0),
    };
    output.extend_from_slice(&[tag, kind]);
    output.extend_from_slice(&value.to_le_bytes());
}

fn decode_action(input: &mut Fields<'_>) -> Option<Action> {
    Some(match input.u8()? {
        0 => Action::Down(decode_held(input)?),
        1 => Action::Up(decode_held(input)?),
        2 => Action::MoveTo(input.i32()?, input.i32()?),
        3 => Action::MoveBy(input.i32()?, input.i32()?),
        4 => Action::Wheel(input.i32()?),
        5 => Action::HorizontalWheel(input.i32()?),
        _ => return None,
    })
}

fn decode_held(input: &mut Fields<'_>) -> Option<Held> {
    let kind = input.u8()?;
    let value = input.array().map(u16::from_le_bytes)?;
    Some(match kind {
        0 | 1 => Held::Key {
            code: value.try_into().ok()?,
            extended: kind == 1,
        },
        2 => Held::Unicode(value),
        // Buttons have no value.
        3 if value == 0 => Held::Left,
        4 if value == 0 => Held::Right,
        5 if value == 0 => Held::Middle,
        6 if value == 0 => Held::X1,
        7 if value == 0 => Held::X2,
        _ => return None,
    })
}

impl Message for FromConsole {
    /// Enough for an image of 7680 × 4320 pixels.
    const LIMIT: usize = PIXEL_LIMIT * BYTES_PER_PIXEL + 16;

    fn encode(&self, output: &mut Vec<u8>) {
        let (tag, width, height, pixels): (_, _, _, &[u8]) = match self {
            Self::Size(width, height) => (0, width, height, &[]),
            Self::Image(frame) => (1, &frame.width, &frame.height, &frame.pixels),
            Self::Pointer(pointer) => return encode_pointer(pointer, output),
        };
        output.reserve_exact(9 + pixels.len());
        output.push(tag);
        output.extend_from_slice(&width.to_le_bytes());
        output.extend_from_slice(&height.to_le_bytes());
        output.extend_from_slice(pixels);
    }

    fn decode(input: &mut Fields<'_>) -> Option<Self> {
        let tag = input.u8()?;
        if tag >= 2 {
            return decode_pointer(tag, input).map(Self::Pointer);
        }
        let (width, height) = (input.u32()?, input.u32()?);
        match tag {
            0 => Some(Self::Size(width, height)),
            1 => {
                let length = (width as usize)
                    .checked_mul(height as usize)?
                    .checked_mul(BYTES_PER_PIXEL)?;
                Some(Self::Image(Frame {
                    width,
                    height,
                    pixels: input.take(length)?.to_vec(),
                }))
            }
            _ => None,
        }
    }
}

impl Message for ToSession {
    const LIMIT: usize = CONTENT_LIMIT + 16;

    fn encode(&self, output: &mut Vec<u8>) {
        match self {
            Self::Share(share) => encode_share(share, output),
            Self::Listen(on) => output.extend_from_slice(&[4, (*on).into()]),
        }
    }

    fn decode(input: &mut Fields<'_>) -> Option<Self> {
        Some(match input.u8()? {
            4 => Self::Listen(input.bool()?),
            tag => Self::Share(decode_share(tag, input)?),
        })
    }
}

impl Message for FromSession {
    const LIMIT: usize = CONTENT_LIMIT + 16;

    fn encode(&self, output: &mut Vec<u8>) {
        match self {
            Self::Share(share) => encode_share(share, output),
            Self::Log(text) => {
                output.push(4);
                put_bytes(output, text.as_bytes());
            }
            Self::Sound(samples) => {
                output.push(5);
                put_bytes(output, samples);
            }
        }
    }

    fn decode(input: &mut Fields<'_>) -> Option<Self> {
        Some(match input.u8()? {
            4 => Self::Log(input.text()?),
            5 => Self::Sound(input.bytes().filter(|samples| {
                (1..=BLOCK_LIMIT).contains(&samples.len()) && samples.len().is_multiple_of(FRAME)
            })?),
            tag => Self::Share(decode_share(tag, input)?),
        })
    }
}

/// Uses the tags 0 to 3, 6 and 7.
fn encode_share(share: &Share, output: &mut Vec<u8>) {
    let (tag, id) = match share {
        Share::Offer(formats) => {
            output.push(0);
            return output.extend(formats.iter().map(|format| *format as u8));
        }
        Share::Request { id, .. } => (1, id),
        Share::Content { id, bytes: None } => (2, id),
        Share::Content { id, bytes: Some(_) } => (3, id),
        Share::Files { list, .. } => (6, list),
        Share::Read { id, .. } => (7, id),
    };
    output.push(tag);
    output.extend_from_slice(&id.to_le_bytes());
    match share {
        Share::Request { format, .. } => output.push(*format as u8),
        Share::Content {
            bytes: Some(bytes), ..
        } => put_bytes(output, bytes),
        Share::Files { files, .. } => files.iter().for_each(|file| encode_file(file, output)),
        Share::Read {
            list,
            index,
            position,
            length,
            ..
        } => {
            output.extend_from_slice(&list.to_le_bytes());
            output.extend_from_slice(&index.to_le_bytes());
            output.extend_from_slice(&position.to_le_bytes());
            output.extend_from_slice(&length.to_le_bytes());
        }
        _ => {}
    }
}

fn decode_share(tag: u8, input: &mut Fields<'_>) -> Option<Share> {
    Some(match tag {
        0 => {
            let mut formats = Vec::new();
            while !input.0.is_empty() {
                formats.push(decode_format(input)?);
            }
            // In order and without duplicates, which also limits how many there can be.
            if !formats.is_sorted_by(|one, next| one < next) {
                return None;
            }
            Share::Offer(formats)
        }
        1 => Share::Request {
            id: input.u32()?,
            format: decode_format(input)?,
        },
        2 => Share::Content {
            id: input.u32()?,
            bytes: None,
        },
        3 => Share::Content {
            id: input.u32()?,
            bytes: Some(input.bytes()?),
        },
        6 => {
            let list = input.u32()?;
            let mut files = Vec::new();
            while !input.0.is_empty() {
                if files.len() == FILE_LIMIT {
                    return None;
                }
                files.push(decode_file(input)?);
            }
            Share::Files { list, files }
        }
        7 => Share::Read {
            id: input.u32()?,
            list: input.u32()?,
            index: input.u32()?,
            position: input.array().map(u64::from_le_bytes)?,
            length: input
                .u32()
                .filter(|length| (1..=CONTENT_LIMIT).contains(&(*length as usize)))?,
        },
        _ => return None,
    })
}

fn encode_file(file: &File, output: &mut Vec<u8>) {
    put_bytes(output, file.path.as_bytes());
    output.extend_from_slice(&file.modified.to_le_bytes());
    match file.kind {
        Kind::Directory => output.push(0),
        Kind::File(None) => output.push(1),
        Kind::File(Some(size)) => {
            output.push(2);
            output.extend_from_slice(&size.to_le_bytes());
        }
    }
}

fn decode_file(input: &mut Fields<'_>) -> Option<File> {
    Some(File {
        path: input.text().filter(|path| is_safe_path(path))?,
        modified: input.array().map(u64::from_le_bytes)?,
        kind: match input.u8()? {
            0 => Kind::Directory,
            1 => Kind::File(None),
            2 => Kind::File(Some(input.array().map(u64::from_le_bytes)?)),
            _ => return None,
        },
    })
}

fn decode_format(input: &mut Fields<'_>) -> Option<Format> {
    Format::ALL.get(usize::from(input.u8()?)).copied()
}

fn encode_pointer(pointer: &Pointer, output: &mut Vec<u8>) {
    let Pointer::Shape(shape) = pointer else {
        return output.push(2);
    };
    let (tag, parts): (u8, &[&[u8]]) = match &shape.pixels {
        Pixels::Alpha(pixels) => (3, &[pixels]),
        Pixels::Masked { mask, color } => (4, &[mask, color]),
    };
    output.push(tag);
    for number in [shape.width, shape.height, shape.hot.0, shape.hot.1] {
        output.extend_from_slice(&number.to_le_bytes());
    }
    for part in parts {
        put_bytes(output, part);
    }
}

fn decode_pointer(tag: u8, input: &mut Fields<'_>) -> Option<Pointer> {
    if tag == 2 {
        return Some(Pointer::Hidden);
    }
    let (width, height) = (input.u16()?, input.u16()?);
    let hot = (input.u16()?, input.u16()?);
    let pixels = match tag {
        3 => Pixels::Alpha(input.bytes()?),
        4 => Pixels::Masked {
            mask: input.bytes()?,
            color: input.bytes()?,
        },
        _ => return None,
    };
    Shape::new(width, height, hot, pixels).map(Pointer::Shape)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<M: Message>(message: &M) -> M {
        let mut bytes = Vec::new();
        send(&mut bytes, message).unwrap();
        receive(&mut bytes.as_slice()).unwrap()
    }

    #[test]
    fn input_survives_the_trip() {
        let held = [
            Held::Key {
                code: 0x53,
                extended: true,
            },
            Held::Key {
                code: 1,
                extended: false,
            },
            Held::Unicode(0x20AC),
            Held::Left,
            Held::Right,
            Held::Middle,
            Held::X1,
            Held::X2,
        ];
        let mut actions: Vec<_> = held
            .into_iter()
            .flat_map(|held| [Action::Down(held), Action::Up(held)])
            .collect();
        actions.extend([
            Action::MoveTo(65535, 0),
            Action::MoveBy(-3, 4),
            Action::Wheel(-120),
            Action::HorizontalWheel(120),
        ]);
        let message = ToConsole::Input(actions);
        assert_eq!(round_trip(&message), message);
        let message = ToConsole::Fit(1920, 1080);
        assert_eq!(round_trip(&message), message);
        for on in [false, true] {
            assert_eq!(round_trip(&ToConsole::Capture(on)), ToConsole::Capture(on));
        }
    }

    #[test]
    fn too_many_actions_are_refused() {
        let encoded = |count| {
            let mut bytes = Vec::new();
            ToConsole::Input(vec![Action::Down(Held::Left); count]).encode(&mut bytes);
            bytes
        };
        let decoded = |bytes: Vec<u8>| ToConsole::decode(&mut Fields(&bytes));
        assert!(decoded(encoded(ACTIONS_PER_MESSAGE)).is_some());
        assert!(encoded(ACTIONS_PER_MESSAGE + 1).len() < ToConsole::LIMIT);
        assert!(decoded(encoded(ACTIONS_PER_MESSAGE + 1)).is_none());
    }

    #[test]
    fn a_full_batch_of_input_fits() {
        let message = ToConsole::Input(vec![Action::MoveTo(1, 2); ACTIONS_PER_MESSAGE]);
        assert_eq!(round_trip(&message), message);
        let message = ToConsole::Input(vec![Action::MoveTo(1, 2); ACTIONS_PER_MESSAGE + 1]);
        assert!(send(&mut Vec::new(), &message).is_err());
    }

    #[test]
    fn other_messages_survive_the_trip() {
        for message in [
            FromNetwork::Log("ciao".to_owned()),
            FromNetwork::SecureAttention,
            FromNetwork::Left,
            FromNetwork::LogIn {
                login: 7,
                username: "u".to_owned(),
                domain: String::new(),
                password: "p".to_owned(),
            },
        ] {
            assert!(round_trip(&message) == message);
        }
        assert!(matches!(
            round_trip(&ToNetwork::Answer {
                login: 7,
                admitted: true
            }),
            ToNetwork::Answer {
                login: 7,
                admitted: true
            }
        ));
        let ToNetwork::Settings {
            certificate,
            key,
            with_nla: false,
        } = round_trip(&ToNetwork::Settings {
            certificate: vec![1],
            key: vec![2, 3],
            with_nla: false,
        })
        else {
            panic!("other message")
        };
        assert_eq!((certificate, key), (vec![1], vec![2, 3]));
        assert!(matches!(
            round_trip(&ToNetwork::Console { read: 5, write: 6 }),
            ToNetwork::Console { read: 5, write: 6 }
        ));
        assert!(matches!(
            round_trip(&ToNetwork::Session { read: 5, write: 6 }),
            ToNetwork::Session { read: 5, write: 6 }
        ));
        assert!(matches!(round_trip(&ToNetwork::End), ToNetwork::End));
        assert!(matches!(
            round_trip(&ToNetwork::NoConsole),
            ToNetwork::NoConsole
        ));
        assert!(round_trip(&FromNetwork::Listening) == FromNetwork::Listening);
        let welcome = ToNetwork::Welcome {
            arrival: 7,
            allowed: true,
        };
        assert!(matches!(
            round_trip(&welcome),
            ToNetwork::Welcome {
                arrival: 7,
                allowed: true
            }
        ));
        let arrived = FromNetwork::Arrived {
            arrival: 7,
            client: SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 50000),
        };
        assert!(round_trip(&arrived) == arrived);
        assert!(round_trip(&FromNetwork::Failed) == FromNetwork::Failed);
        let FromConsole::Image(frame) = round_trip(&FromConsole::Image(Frame {
            width: 2,
            height: 1,
            pixels: vec![7; 8],
        })) else {
            panic!("other message")
        };
        assert_eq!(
            (frame.width, frame.height, frame.pixels),
            (2, 1, vec![7; 8])
        );
    }

    #[test]
    fn pointers_survive_the_trip() {
        let shape =
            |pixels| Pointer::Shape(Shape::new(2, 1, (1, 0), pixels).expect("valid pointer"));
        for pointer in [
            Pointer::Hidden,
            shape(Pixels::Alpha(vec![7; 8])),
            shape(Pixels::Masked {
                mask: vec![1; 2],
                color: vec![2; 6],
            }),
        ] {
            let message = FromConsole::Pointer(pointer.clone());
            assert!(
                matches!(round_trip(&message), FromConsole::Pointer(other) if other == pointer)
            );
        }
        // A pixel is missing.
        let body = [3, 2, 0, 1, 0, 0, 0, 0, 0, 4, 0, 0, 0, 1, 2, 3, 4];
        assert!(FromConsole::decode(&mut Fields(&body)).is_none());
    }

    fn file(path: &str, kind: Kind) -> File {
        File {
            path: path.to_owned(),
            kind,
            modified: 5,
        }
    }

    #[test]
    fn dangerous_file_messages_are_refused() {
        let is_accepted = |share| {
            let mut bytes = Vec::new();
            send(&mut bytes, &ToSession::Share(share)).unwrap();
            receive::<ToSession>(&mut bytes.as_slice()).is_ok()
        };
        let list = |path, count| Share::Files {
            list: 0,
            files: vec![file(path, Kind::Directory); count],
        };
        assert!(is_accepted(list("a", FILE_LIMIT)));
        assert!(!is_accepted(list("a", FILE_LIMIT + 1)));
        assert!(!is_accepted(list("..\\a", 1)));
        for (length, expected) in [(0, false), (1, true), (u32::MAX, false)] {
            let read = Share::Read {
                id: 0,
                list: 0,
                index: 0,
                position: 0,
                length,
            };
            assert_eq!(is_accepted(read), expected, "{length}");
        }
    }

    #[test]
    fn clipboard_survives_the_trip() {
        for share in [
            Share::Offer(Vec::new()),
            Share::Offer(Format::ALL.to_vec()),
            Share::Request {
                id: 7,
                format: Format::Html,
            },
            Share::Content { id: 7, bytes: None },
            Share::Content {
                id: 7,
                bytes: Some(vec![1, 2]),
            },
            Share::Files {
                list: 3,
                files: vec![
                    file("a", Kind::Directory),
                    file("a\\è", Kind::File(Some(1 << 40))),
                    file("b", Kind::File(None)),
                ],
            },
            Share::Read {
                id: 7,
                list: 3,
                index: 1,
                position: 1 << 33,
                length: 512,
            },
        ] {
            let message = ToSession::Share(share.clone());
            assert_eq!(round_trip(&message), message);
            let message = FromSession::Share(share);
            assert_eq!(round_trip(&message), message);
        }
        for message in [
            FromSession::Log("ciao".to_owned()),
            FromSession::Sound(vec![1; 8]),
        ] {
            assert_eq!(round_trip(&message), message);
        }
        let message = ToSession::Listen(true);
        assert_eq!(round_trip(&message), message);
        // Half a sample, nothing, and too much.
        for length in [6, 0, BLOCK_LIMIT + FRAME] {
            let mut bytes = Vec::new();
            send(&mut bytes, &FromSession::Sound(vec![0; length])).unwrap();
            assert!(receive::<FromSession>(&mut bytes.as_slice()).is_err());
        }
        // The largest content fits.
        let largest = |length| {
            ToSession::Share(Share::Content {
                id: 1,
                bytes: Some(vec![0; length]),
            })
        };
        assert!(send(&mut Vec::new(), &largest(CONTENT_LIMIT)).is_ok());
        assert!(send(&mut Vec::new(), &largest(CONTENT_LIMIT + 16)).is_err());
        // Unknown, repeated and unordered formats.
        for body in [&[0, 9][..], &[0, 1, 1], &[0, 1, 0], &[1, 0, 0, 0, 0, 4]] {
            assert!(ToSession::decode(&mut Fields(body)).is_none(), "{body:?}");
        }
    }

    #[test]
    fn long_lines_are_cut_between_characters() {
        let line = "è".repeat(LOG_LIMIT);
        assert_eq!(shortened(&line).len(), LOG_LIMIT);
        assert_eq!(shortened(&format!("a{line}")).len(), LOG_LIMIT - 1);
        assert_eq!(shortened("a"), "a");
    }

    #[test]
    fn hostile_messages_are_refused() {
        let receive = |bytes: &[u8]| receive::<ToConsole>(&mut { bytes });
        // A length above the limit, before any body arrives.
        assert!(receive(&u32::MAX.to_le_bytes()).is_err());
        for body in [
            &[][..],
            &[9],                // unknown message
            &[0],                // missing field
            &[0, 2],             // neither true nor false
            &[0, 1, 0],          // trailing byte
            &[1, 9],             // unknown action
            &[1, 0, 0, 0, 1],    // scan code above one byte
            &[1, 0, 8, 0, 0],    // unknown button
            &[1, 0, 3, 32, 0],   // button with a value, found by fuzzing
            &[1, 2, 0, 0, 0, 0], // half a position
        ] {
            let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
            bytes.extend_from_slice(body);
            assert!(receive(&bytes).is_err(), "{body:?}");
        }
    }
}
