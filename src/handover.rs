//! The credentials that the service hands to the Windows login screen, after it verified them.
//!
//! The service and the login library share this file. The service creates the pipe only while a
//! login is waiting, and only SYSTEM can open it.

pub const PIPE: &str = r"\\.\pipe\WinRDPd-login";
/// Of the encoded form.
pub const LIMIT: usize = 4096;

/// Without `Debug`, so that no password can reach a log.
#[derive(Clone, PartialEq, Eq)]
pub struct Handover {
    pub domain: String,
    pub username: String,
    pub password: String,
}

impl Handover {
    /// Three strings, each after its length in bytes. `None` if they are too long.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let mut output = Vec::new();
        for text in [&self.domain, &self.username, &self.password] {
            output.extend_from_slice(&u16::try_from(text.len()).ok()?.to_le_bytes());
            output.extend_from_slice(text.as_bytes());
        }
        (output.len() <= LIMIT).then_some(output)
    }

    pub fn decode(mut input: &[u8]) -> Option<Self> {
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
        }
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
