//! Offers verified credentials to the login library, which Windows runs in the login screen.

use std::fs::File;
use std::io::{self, Write as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_NO_DATA, ERROR_PIPE_CONNECTED, HANDLE};
use windows::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_OUTBOUND};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientSessionId, PIPE_NOWAIT,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
};
use windows::core::{Error, HSTRING, Result};

use super::security::with_rules;
use crate::handover::{Handover, LIMIT, PIPE};

/// Only SYSTEM, which is what the login screen runs as.
const RULES: &str = "D:P(A;;GA;;;SY)";
/// The login screen may first need Ctrl+Alt+Del before it loads the library.
const PATIENCE: Duration = Duration::from_millis(700);
const LIFETIME: Duration = Duration::from_secs(30);

/// Credentials on their way to the login screen. Dropping it withdraws them.
pub struct Offer {
    message: Vec<u8>,
    /// Missing while Windows still closes the previous one.
    pipe: Option<File>,
    since: Instant,
    taken: bool,
    attention: bool,
}

/// What the caller has to do now.
#[derive(Debug, PartialEq, Eq)]
pub enum Progress {
    Wait,
    /// Press Ctrl+Alt+Del. Happens once at most.
    Attention,
    GiveUp,
}

impl Offer {
    pub fn new(handover: &Handover) -> io::Result<Self> {
        Ok(Self {
            message: handover.encode().ok_or(io::ErrorKind::InvalidInput)?,
            pipe: None,
            since: Instant::now(),
            taken: false,
            attention: false,
        })
    }

    pub fn is_expired(&self) -> bool {
        self.since.elapsed() > LIFETIME
    }

    /// Hands the credentials over once a login screen in this session asks for them.
    pub fn advance(&mut self, session: u32) -> io::Result<Progress> {
        if self.is_expired() {
            return Ok(Progress::GiveUp);
        }
        if self.taken {
            return Ok(Progress::Wait);
        }
        let Some(pipe) = &mut self.pipe else {
            self.pipe = create(PIPE, RULES).ok();
            return Ok(Progress::Wait);
        };
        match client(pipe)? {
            Client::In(client) => {
                // Another session must not get the credentials.
                if client == session {
                    // The buffer of the pipe holds the whole message, so this does not wait.
                    pipe.write_all(&self.message)?;
                    self.taken = true;
                }
                // The reader still gets what is in the buffer, and then the end.
                self.pipe = None;
                Ok(Progress::Wait)
            }
            // The pipe is of no more use. The next login screen gets a new one.
            Client::Left => {
                self.pipe = None;
                Ok(Progress::Wait)
            }
            Client::None if !self.attention && self.since.elapsed() > PATIENCE => {
                self.attention = true;
                Ok(Progress::Attention)
            }
            Client::None => Ok(Progress::Wait),
        }
    }
}

/// The program at the other end of the pipe.
#[derive(Debug, PartialEq, Eq)]
enum Client {
    None,
    /// It runs in this session.
    In(u32),
    /// It closed the pipe, for example because the login screen restarted.
    Left,
}

fn client(pipe: &File) -> Result<Client> {
    let pipe = HANDLE(pipe.as_raw_handle());
    // SAFETY: the pipe is open. In its mode the call returns at once, and reports a connected
    // client as an error.
    match unsafe { ConnectNamedPipe(pipe, None) } {
        Err(error) if error.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
        Err(error) if error.code() == ERROR_NO_DATA.to_hresult() => return Ok(Client::Left),
        _ => return Ok(Client::None),
    }
    let mut session = 0;
    // SAFETY: the pipe is open and the out pointer is a live local.
    unsafe { GetNamedPipeClientSessionId(pipe, &mut session) }?;
    Ok(Client::In(session))
}

/// Fails if another program already has a pipe with this name.
fn create(name: &str, rules: &str) -> Result<File> {
    with_rules(rules, |security| {
        // SAFETY: the name is terminated, and the attributes are live during the call.
        let pipe = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(name),
                PIPE_ACCESS_OUTBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS,
                1,
                LIMIT as u32,
                0,
                0,
                Some(security),
            )
        };
        if pipe.is_invalid() {
            return Err(Error::from_thread());
        }
        // SAFETY: the handle is new and gets its only owner.
        Ok(unsafe { OwnedHandle::from_raw_handle(pipe.0) }.into())
    })
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;

    use super::*;

    #[test]
    fn a_client_that_left_is_not_mistaken_for_none() {
        let name = format!(r"\\.\pipe\WinRDPd-test-{}", std::process::id());
        // The real rules would keep out the test itself.
        let pipe = create(&name, "D:P(A;;GA;;;WD)").unwrap();
        assert!(create(&name, RULES).is_err(), "somebody else has the name");
        assert_eq!(client(&pipe).unwrap(), Client::None);

        let screen = OpenOptions::new().read(true).open(&name).unwrap();
        let mut session = 0;
        // SAFETY: the out pointer is a live local.
        unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.unwrap();
        assert_eq!(client(&pipe).unwrap(), Client::In(session));

        drop(screen);
        assert_eq!(client(&pipe).unwrap(), Client::Left);
    }
}
