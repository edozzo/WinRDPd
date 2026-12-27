//! The credentials that the service hands to the Windows login screen, after it verified them.
//!
//! The service and the login library share this file. The service creates the pipe only while a
//! login is waiting, and only SYSTEM can open it.

use std::time::Duration;

use windows::Win32::System::SystemInformation::GetTickCount64;

pub const PIPE: &str = r"\\.\pipe\WinRDPd-login";
/// Of the encoded form.
pub const LIMIT: usize = 4096;
/// From the check of the password to the login. Unused credentials must not log anybody in later.
pub const LIFETIME: Duration = Duration::from_secs(30);

/// Milliseconds since the computer started. The same for all processes, and nobody can set it.
#[allow(
    unsafe_code,
    reason = "the standard library has no clock for several processes"
)]
fn now() -> u64 {
    // SAFETY: the function has no preconditions.
    unsafe { GetTickCount64() }
}

/// When credentials that were checked right now must be used.
pub fn expiry() -> u64 {
    now() + LIFETIME.as_millis() as u64
}

/// Without `Debug`, so that no password can reach a log.
#[derive(Clone, PartialEq, Eq)]
pub struct Handover {
    pub domain: String,
    pub username: String,
    pub password: String,
    /// See [`expiry`]. Every process that holds the credentials obeys the same moment.
    pub expires: u64,
}

impl Handover {
    pub fn is_current(&self) -> bool {
        // Nothing honest lives longer than the limit.
        (1..=LIFETIME.as_millis() as u64).contains(&self.expires.saturating_sub(now()))
    }

    /// The expiry and three strings, each after its length in bytes. `None` if they are too long.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut output = self.expires.to_le_bytes().to_vec();
        for text in [&self.domain, &self.username, &self.password] {
            output.extend_from_slice(&u16::try_from(text.len()).ok()?.to_le_bytes());
            output.extend_from_slice(text.as_bytes());
        }
        (output.len() <= LIMIT).then_some(output)
    }

    pub fn decode(input: &[u8]) -> Option<Self> {
        let (expires, mut input) = input.split_first_chunk()?;
        let mut text = || {
            let (length, rest) = input.split_first_chunk()?;
            let (text, rest) = rest.split_at_checked(u16::from_le_bytes(*length).into())?;
            input = rest;
            String::from_utf8(text.to_vec()).ok()
        };
        let handover = Self {
            domain: text()?,
            username: text()?,
            password: text()?,
            expires: u64::from_le_bytes(*expires),
        };
        input.is_empty().then_some(handover)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn handover(password: &str) -> Handover {
        Handover {
            domain: "PC".to_owned(),
            username: "è".to_owned(),
            password: password.to_owned(),
            expires: expiry(),
        }
    }

    #[test]
    fn credentials_expire_at_the_same_moment_everywhere() {
        let mut handover = handover("p");
        assert!(handover.is_current());
        handover.expires = now();
        assert!(!handover.is_current());
        handover.expires = expiry() + 60_000;
        assert!(!handover.is_current());
        // Handed over in the last moment, they do not get more time.
        handover.expires = now() + 50;
        let late = Handover::decode(&handover.encode().unwrap()).unwrap();
        assert!(late.is_current());
        std::thread::sleep(Duration::from_millis(100));
        assert!(!late.is_current());
    }

    #[test]
    fn credentials_survive_the_trip() {
        let original = handover("p");
        let encoded = original.encode().unwrap();
        assert!(Handover::decode(&encoded).unwrap() == original);
        for length in 0..encoded.len() {
            assert!(Handover::decode(&encoded[..length]).is_none());
        }
        assert!(Handover::decode(&[encoded, vec![0]].concat()).is_none());
    }

    #[test]
    fn long_credentials_are_refused() {
        assert!(handover(&"p".repeat(LIMIT)).encode().is_none());
    }
}
