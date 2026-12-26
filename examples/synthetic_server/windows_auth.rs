//! Authorizes one Windows account by SID.
//!
//! `account` explains why the name alone proves nothing.

#![allow(
    unsafe_code,
    reason = "Windows logon and token APIs are only reachable through FFI"
)]

use ironrdp_server::{
    CredentialDecision, CredentialOrigin, CredentialValidationError, CredentialValidator,
    Credentials,
};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::TOKEN_QUERY;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{Owned, Result};

pub use crate::account::Sid;
use crate::account::{Account, verify};

/// Returns the account that runs this process.
pub fn current_user() -> Result<Sid> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo handle is always valid and the out pointer is a live local. On success
    // this is an open handle that nothing else owns.
    let token = unsafe {
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)?;
        Owned::new(token)
    };
    Account::from_token(token).sid()
}

/// Admits a single account and refuses everyone else.
pub struct SingleAccountPolicy {
    pub allowed: Sid,
}

#[async_trait::async_trait]
impl CredentialValidator for SingleAccountPolicy {
    async fn validate(
        &self,
        credentials: &Credentials,
    ) -> std::result::Result<CredentialDecision, CredentialValidationError> {
        let credentials = credentials.clone();
        // LogonUserW blocks, for example while it contacts a domain controller.
        let account = tokio::task::spawn_blocking(move || verify(&credentials)?.sid())
            .await
            .map_err(CredentialValidationError::new)?;
        Ok(match account {
            Ok(account) if account == self.allowed => CredentialDecision::Accept,
            // The client must not learn whether the password or the authorization failed.
            Ok(_) | Err(_) => CredentialDecision::Reject,
        })
    }

    async fn validate_received(
        &self,
        credentials: &Credentials,
        origin: CredentialOrigin,
    ) -> std::result::Result<CredentialDecision, CredentialValidationError> {
        match origin {
            CredentialOrigin::CredSspDelegated => self.validate(credentials).await,
            CredentialOrigin::ClientInfo => Ok(CredentialDecision::Reject),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn credentials(username: &str) -> Credentials {
        Credentials {
            username: username.to_owned(),
            password: "not a real password".to_owned(),
            domain: None,
        }
    }

    #[test]
    fn current_user_has_a_well_formed_sid() {
        let bytes = current_user().unwrap().as_bytes().to_vec();
        // Revision, then the number of four byte subauthorities after the eight byte header.
        assert_eq!(bytes[0], 1);
        assert_eq!(bytes.len(), 8 + 4 * usize::from(bytes[1]));
    }

    #[tokio::test]
    async fn credentials_outside_credssp_are_refused() {
        let policy = SingleAccountPolicy {
            allowed: current_user().unwrap(),
        };
        let decision = policy
            .validate_received(&credentials("any"), CredentialOrigin::ClientInfo)
            .await
            .unwrap();
        assert!(matches!(decision, CredentialDecision::Reject));
    }
}
