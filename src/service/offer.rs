//! Offers verified credentials to the login library, which Windows runs in the login screen.

use std::fs::File;
use std::io::{self, Write as _};
use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{ERROR_PIPE_CONNECTED, HANDLE};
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

    /// Hands the credentials over once a login screen in this session asks for them.
    pub fn advance(&mut self, session: u32) -> io::Result<Progress> {
        if self.since.elapsed() > LIFETIME {
            return Ok(Progress::GiveUp);
        }
        if self.taken {
            return Ok(Progress::Wait);
        }
        let Some(pipe) = &mut self.pipe else {
            self.pipe = create().ok();
            return Ok(Progress::Wait);
        };
        match client(pipe)? {
            Some(client) => {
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
            None if !self.attention && self.since.elapsed() > PATIENCE => {
                self.attention = true;
                Ok(Progress::Attention)
            }
            None => Ok(Progress::Wait),
        }
    }
}

/// The session of the program that opened the pipe, if any did.
fn client(pipe: &File) -> Result<Option<u32>> {
    let pipe = HANDLE(pipe.as_raw_handle());
    // SAFETY: the pipe is open. In its mode the call returns at once, and reports a connected
    // client as an error.
    let connected = unsafe { ConnectNamedPipe(pipe, None) }
        .is_err_and(|error| error.code() == ERROR_PIPE_CONNECTED.to_hresult());
    if !connected {
        return Ok(None);
    }
    let mut session = 0;
    // SAFETY: the pipe is open and the out pointer is a live local.
    unsafe { GetNamedPipeClientSessionId(pipe, &mut session) }?;
    Ok(Some(session))
}

/// Fails if another program already has a pipe with this name.
fn create() -> Result<File> {
    with_rules(RULES, |security| {
        // SAFETY: the name is terminated, and the attributes are live during the call.
        let pipe = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(PIPE),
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
