//! Pipes to a process in another session.
//!
//! Windows does not support that a process inherits handles from another session, so the process
//! opens pipes by name. The name is random, the rules let in only the account of the process, and
//! the number of the process is checked.

use std::io;
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_PIPE_CONNECTED, HANDLE};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, PIPE_ACCESS_DUPLEX,
    PIPE_ACCESS_OUTBOUND,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, NAMED_PIPE_MODE, PIPE_NOWAIT,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
    SetNamedPipeHandleState,
};
use windows::core::{Error, HSTRING};

use super::process::Child;
use super::security::with_rules;
use crate::PIPE_PREFIX;

/// How long the new process may take to open both pipes.
const PATIENCE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(5);
const BUFFER: u32 = 64 * 1024;

/// Two pipes that wait for one process.
pub struct Channel {
    name: String,
    /// The process reads from this one and writes to the other.
    orders: OwnedHandle,
    answers: OwnedHandle,
}

impl Channel {
    /// `account` is the SID of the process, or nothing for SYSTEM.
    pub fn new(account: Option<&str>) -> Result<Self, Box<dyn std::error::Error>> {
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random)?;
        let name = format!("{:032x}", u128::from_le_bytes(random));
        let rules = match account {
            Some(sid) => format!("D:P(A;;GA;;;SY)(A;;GRGW;;;{sid})"),
            None => "D:P(A;;GA;;;SY)".to_owned(),
        };
        Ok(Self {
            orders: create(&format!("{name}-in"), PIPE_ACCESS_OUTBOUND, &rules)?,
            // Only used for reading, but changing its mode needs the right to write.
            answers: create(&format!("{name}-out"), PIPE_ACCESS_DUPLEX, &rules)?,
            name,
        })
    }

    /// What the process gets on its command line.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Waits until the process opened both pipes. Returns what this side reads from and writes to.
    pub fn connect(self, process: &Child) -> io::Result<(OwnedHandle, OwnedHandle)> {
        let id = process.id();
        self.connect_to(id, || process.is_running())
    }

    fn connect_to(
        self,
        id: u32,
        is_running: impl Fn() -> bool,
    ) -> io::Result<(OwnedHandle, OwnedHandle)> {
        let start = Instant::now();
        for pipe in [&self.orders, &self.answers] {
            while !is_connected(pipe) {
                if !is_running() {
                    return Err(io::Error::other("the process ended at once"));
                }
                if start.elapsed() > PATIENCE {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                thread::sleep(POLL);
            }
            let pipe = HANDLE(pipe.as_raw_handle());
            let mut client = 0;
            // SAFETY: the pipe is open and the out pointer is a live local.
            unsafe { GetNamedPipeClientProcessId(pipe, &mut client) }?;
            if client != id {
                return Err(io::Error::other("another program opened the pipe"));
            }
            let mode = PIPE_READMODE_BYTE | PIPE_WAIT;
            // SAFETY: the pipe is open and the mode is a live local.
            unsafe { SetNamedPipeHandleState(pipe, Some(&mode), None, None) }?;
        }
        Ok((self.answers, self.orders))
    }
}

/// In its first mode the pipe answers at once.
fn is_connected(pipe: &OwnedHandle) -> bool {
    // SAFETY: the pipe is open.
    let result = unsafe { ConnectNamedPipe(HANDLE(pipe.as_raw_handle()), None) };
    result.is_err_and(|error| error.code() == ERROR_PIPE_CONNECTED.to_hresult())
}

fn create(
    name: &str,
    direction: FILE_FLAGS_AND_ATTRIBUTES,
    rules: &str,
) -> windows::core::Result<OwnedHandle> {
    let mode: NAMED_PIPE_MODE =
        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS;
    with_rules(rules, |security| {
        // SAFETY: the name is terminated, and the attributes are live during the call.
        let pipe = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(format!("{PIPE_PREFIX}{name}")),
                direction | FILE_FLAG_FIRST_PIPE_INSTANCE,
                mode,
                1,
                BUFFER,
                BUFFER,
                0,
                Some(security),
            )
        };
        if pipe.is_invalid() {
            return Err(Error::from_thread());
        }
        // SAFETY: the handle is new and gets its only owner.
        Ok(unsafe { OwnedHandle::from_raw_handle(pipe.0) })
    })
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::io::{Read as _, Write as _};

    use super::*;

    /// The rules for SYSTEM alone would keep out the test itself.
    fn channel() -> Channel {
        Channel::new(Some("WD")).unwrap()
    }

    #[test]
    fn both_directions_work_and_closing_ends_the_other_side() {
        let channel = channel();
        let name = channel.name().to_owned();
        let far = thread::spawn(move || crate::named_pipes(&name).unwrap());
        let (input, output) = channel.connect_to(std::process::id(), || true).unwrap();
        let (mut input, mut output) = (File::from(input), File::from(output));
        let (mut orders, mut answers) = far.join().unwrap();
        // More than the buffer holds, so that both sides must wait for each other.
        let long = vec![7; 5 * BUFFER as usize];
        thread::scope(|scope| {
            scope.spawn(|| output.write_all(&long).unwrap());
            let mut read = vec![0; long.len()];
            orders.read_exact(&mut read).unwrap();
            assert!(read == long);
        });
        answers.write_all(b"yes").unwrap();
        let mut answer = [0; 3];
        input.read_exact(&mut answer).unwrap();
        assert_eq!(&answer, b"yes");
        // What was written before the end still arrives.
        output.write_all(b"last").unwrap();
        drop(output);
        let mut rest = Vec::new();
        let _ = orders.read_to_end(&mut rest);
        assert_eq!(rest, b"last");
        drop((orders, answers));
        assert!(input.read_exact(&mut answer).is_err());
    }

    #[test]
    fn another_process_is_refused() {
        let channel = channel();
        let name = channel.name().to_owned();
        let far = thread::spawn(move || crate::named_pipes(&name));
        assert!(channel.connect_to(std::process::id() + 1, || true).is_err());
        drop(far.join());
    }

    #[test]
    fn a_process_that_ended_is_not_waited_for() {
        let start = Instant::now();
        assert!(channel().connect_to(1, || false).is_err());
        assert!(start.elapsed() < PATIENCE);
    }

    #[test]
    fn strange_names_are_refused() {
        for name in [
            "",
            "x",
            r"..\WinRDPd-login",
            &"g".repeat(32),
            &"a".repeat(33),
        ] {
            assert!(crate::named_pipes(name).is_err(), "{name}");
        }
    }
}
