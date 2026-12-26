//! Which user the console shows.

use windows::Win32::Foundation::{ERROR_NO_TOKEN, HANDLE};
use windows::Win32::System::RemoteDesktop::{
    WTS_SESSION_INFOW, WTS_SESSIONSTATE_LOCK, WTSConnectSessionW, WTSDisconnectSession,
    WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId, WTSINFOEXW,
    WTSQuerySessionInformationW, WTSQueryUserToken, WTSSessionInfoEx,
};
use windows::core::{Error, Owned, PWSTR, Result, w};

use crate::account::{Account, Sid};
use crate::log::log;

const NO_SESSION: u32 = u32::MAX;

/// Whether a user may see the console.
pub enum Access {
    /// Nobody is logged in there, so it shows the login screen.
    LoginScreen(u32),
    /// The user is logged in there. The screen may be locked.
    Own(u32),
    OtherUser,
    /// Windows is just changing the session.
    Changing,
}

/// The console is open to its own user, and to everybody admitted while nobody is logged in.
pub fn open_to(user: &Sid) -> Result<Access> {
    let Some(session) = console() else {
        return Ok(Access::Changing);
    };
    Ok(match owner(session)? {
        None => Access::LoginScreen(session),
        Some(owner) if owner == *user => Access::Own(session),
        Some(_) => Access::OtherUser,
    })
}

fn console() -> Option<u32> {
    // SAFETY: the function has no preconditions.
    let session = unsafe { WTSGetActiveConsoleSessionId() };
    (session != NO_SESSION).then_some(session)
}

/// Brings the session of a user to the console, or the login screen if the user has none.
///
/// Whoever was there before keeps the session, with all programs, in the background.
pub fn show(user: &Sid) -> Result<()> {
    let console = console().ok_or_else(Error::empty)?;
    let owner = owner(console)?;
    if owner.as_ref() == Some(user) {
        return Ok(());
    }
    for session in all()? {
        // Sessions that just end, or only listen, may have no owner to ask for.
        let owner = self::owner(session).unwrap_or_else(|error| {
            log(&format!("ignoring session {session}: {error}"));
            None
        });
        if session != console && owner.as_ref() == Some(user) {
            // SAFETY: the password is a static string. SYSTEM needs none.
            return unsafe { WTSConnectSessionW(session, console, w!(""), true) };
        }
    }
    if owner.is_some() {
        // Windows then creates a session with the login screen.
        // SAFETY: the function has no preconditions.
        unsafe { WTSDisconnectSession(None, console, true) }?;
    }
    Ok(())
}

/// Whether the console shows the desktop of this user right now. Unclear cases count as closed.
pub fn is_open_to(user: &Sid) -> bool {
    matches!(open_to(user), Ok(Access::Own(session))
        if shows_desktop(session, user).unwrap_or(false))
}

/// Whether the console shows the desktop of this user, and not the lock or login screen.
pub fn shows_desktop(session: u32, user: &Sid) -> Result<bool> {
    Ok(owner(session)?.as_ref() == Some(user) && !is_locked(session)?)
}

fn is_locked(session: u32) -> Result<bool> {
    let mut buffer = PWSTR::null();
    let mut size = 0;
    // SAFETY: the out pointers are live locals. This class returns a WTSINFOEXW, whose only level
    // has this form. It is copied before it is freed.
    unsafe {
        WTSQuerySessionInformationW(None, session, WTSSessionInfoEx, &mut buffer, &mut size)?;
        let flags = (*buffer.0.cast::<WTSINFOEXW>())
            .Data
            .WTSInfoExLevel1
            .SessionFlags;
        WTSFreeMemory(buffer.0.cast());
        Ok(flags == WTS_SESSIONSTATE_LOCK as i32)
    }
}

/// The user who is logged in to a session, if any.
fn owner(session: u32) -> Result<Option<Sid>> {
    token(session)?.map(|account| account.sid()).transpose()
}

/// The token with which the programs of the session run, if its user is logged in there.
pub fn token_of(user: &Sid, session: u32) -> Result<Account> {
    match token(session)? {
        // The user may have changed since the last look.
        Some(account) if account.sid()? == *user => Ok(account),
        _ => Err(ERROR_NO_TOKEN.into()),
    }
}

fn token(session: u32) -> Result<Option<Account>> {
    let mut token = HANDLE::default();
    // SAFETY: the out pointer is a live local.
    match unsafe { WTSQueryUserToken(session, &mut token) } {
        // SAFETY: the call succeeded, so this is an open handle that nothing else owns.
        Ok(()) => Ok(Some(Account::from_token(unsafe { Owned::new(token) }))),
        Err(error) if error.code() == ERROR_NO_TOKEN.to_hresult() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Every session but the one of the services.
fn all() -> Result<Vec<u32>> {
    let mut sessions: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: the out pointers are live locals. On success they describe an array, which is
    // copied before it is freed.
    unsafe {
        WTSEnumerateSessionsW(None, 0, 1, &mut sessions, &mut count)?;
        let numbers = std::slice::from_raw_parts(sessions, count as usize)
            .iter()
            .map(|session| session.SessionId)
            .filter(|session| *session != 0)
            .collect();
        WTSFreeMemory(sessions.cast());
        Ok(numbers)
    }
}
