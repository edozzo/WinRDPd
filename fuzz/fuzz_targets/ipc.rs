//! Messages between the processes of the service. The network process may be hostile.
#![no_main]

#[path = "../../src/capture.rs"]
#[allow(dead_code, reason = "only the types are needed")]
mod capture;
#[path = "../../src/display.rs"]
#[allow(dead_code, reason = "only the capture needs it")]
mod display;
#[path = "../../src/input.rs"]
#[allow(dead_code, reason = "only the types are needed")]
mod input;
#[path = "../../src/ipc.rs"]
mod ipc;
#[path = "../../src/log.rs"]
#[allow(dead_code, reason = "only the capture needs it")]
mod log;
#[path = "../../src/pointer.rs"]
#[allow(dead_code, reason = "only the types are needed")]
mod pointer;
#[path = "../../src/viewing.rs"]
#[allow(dead_code, reason = "only the types are needed")]
mod viewing;

use ipc::{FromConsole, FromNetwork, Message, ToConsole, ToNetwork, receive, send};

/// Whatever is accepted must have exactly one encoding.
fn check<M: Message>(mut input: &[u8]) {
    let whole = input;
    if let Ok(message) = receive::<M>(&mut input) {
        let mut encoded = Vec::new();
        send(&mut encoded, &message).unwrap();
        assert_eq!(encoded, whole[..whole.len() - input.len()]);
    }
}

libfuzzer_sys::fuzz_target!(|input: &[u8]| {
    let Some((selector, body)) = input.split_first() else {
        return;
    };
    // The length is added here, because guessing it would waste most attempts.
    let mut message = (body.len() as u32).to_le_bytes().to_vec();
    message.extend_from_slice(body);
    match selector % 4 {
        0 => check::<ToConsole>(&message),
        1 => check::<FromNetwork>(&message),
        2 => check::<ToNetwork>(&message),
        _ => check::<FromConsole>(&message),
    }
});
