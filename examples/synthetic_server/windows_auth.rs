//! Authorizes one Windows account by SID.
//!
//! The Windows CredSSP backend reports the name inside the delegated credentials without
//! comparing it to the account that authenticated. The name alone proves nothing, so
//! Windows must first confirm the delegated password for it.

#![allow(
    unsafe_code,
    reason = "Windows logon and token APIs are only reachable through FFI"
)]

use ironrdp_server::{
    CredentialDecision, CredentialOrigin, CredentialValidationError, CredentialValidator,
    Credentials,
};
use windows::Win32::Foundation::{ERROR_LOGON_FAILURE, HANDLE};
use windows::Win32::Security::{
    GetLengthSid, GetTokenInformation, LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW,
    TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{Error, HSTRING, Owned, PCWSTR, Result};

/// Binary form of a security identifier. Equal bytes mean equal SIDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sid(Vec<u8>);

impl Sid {
    /// Returns the account that runs this process.
    pub fn of_current_user() -> Result<Self> {
        let mut token = HANDLE::default();
        // SAFETY: the pseudo handle is always valid and the out pointer is a live local.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }?;
        // SAFETY: the call succeeded, so this is an open handle that nothing else owns.
        Self::of_token(&unsafe { Owned::new(token) })
    }

    /// Asks Windows to check a password and returns the account it belongs to.
    ///
    /// A wrong password counts towards the account lockout policy.
    pub fn of_verified_account(credentials: &Credentials) -> Result<Self> {
        let domain = credentials.domain.as_deref().unwrap_or_default();
        // Windows would silently ignore everything after an embedded NUL.
        if [&credentials.username, &credentials.password, domain]
            .iter()
            .any(|value| value.contains('\0'))
        {
            return Err(ERROR_LOGON_FAILURE.into());
        }
        let username = HSTRING::from(&credentials.username);
        let password = HSTRING::from(&credentials.password);
        let domain = HSTRING::from(match domain {
            "" => ".", // The local account database.
            domain => domain,
        });
        // LogonUserW requires a null domain for user principal names.
        let domain = if credentials.username.contains('@') {
            PCWSTR::null()
        } else {
            PCWSTR(domain.as_ptr())
        };

        let mut token = HANDLE::default();
        // SAFETY: every string is NUL terminated and outlives the call, and the out pointer
        // is a live local. A network logon creates no session and caches no credentials.
        unsafe {
            LogonUserW(
                &username,
                domain,
                &password,
                LOGON32_LOGON_NETWORK,
                LOGON32_PROVIDER_DEFAULT,
                &mut token,
            )
        }?;
        // SAFETY: the call succeeded, so this is an open handle that nothing else owns.
        Self::of_token(&unsafe { Owned::new(token) })
    }

    fn of_token(token: &Owned<HANDLE>) -> Result<Self> {
        let mut size = 0;
        // SAFETY: a null buffer of length zero only asks for the size. The expected failure is
        // ignored because the second call reports any real error.
        let _ = unsafe { GetTokenInformation(**token, TokenUser, None, 0, &mut size) };
        // Elements of u64 satisfy the alignment of TOKEN_USER.
        let mut buffer = vec![0_u64; (size as usize).div_ceil(size_of::<u64>())];
        if size_of_val(buffer.as_slice()) < size_of::<TOKEN_USER>() {
            return Err(Error::from_thread());
        }
        // SAFETY: the buffer is writable and holds at least `size` bytes.
        unsafe {
            GetTokenInformation(
                **token,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                size,
                &mut size,
            )
        }?;
        // SAFETY: Windows filled the aligned buffer with a TOKEN_USER whose SID lies in the same
        // buffer, which outlives both reads. GetLengthSid gives the size of that valid SID.
        let bytes = unsafe {
            let sid = (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            std::slice::from_raw_parts(sid.0.cast::<u8>(), GetLengthSid(sid) as usize).to_vec()
        };
        Ok(Self(bytes))
    }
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
        let account = tokio::task::spawn_blocking(move || Sid::of_verified_account(&credentials))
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
        let Sid(bytes) = Sid::of_current_user().unwrap();
        // Revision, then the number of four byte subauthorities after the eight byte header.
        assert_eq!(bytes[0], 1);
        assert_eq!(bytes.len(), 8 + 4 * usize::from(bytes[1]));
    }

    #[test]
    fn unknown_account_is_not_verified() {
        assert!(Sid::of_verified_account(&credentials("winrdpd-no-such-user")).is_err());
    }

    #[test]
    fn embedded_nul_is_refused() {
        let error = Sid::of_verified_account(&credentials("user\0ignored")).unwrap_err();
        assert_eq!(error.code(), ERROR_LOGON_FAILURE.to_hresult());
    }

    #[tokio::test]
    async fn credentials_outside_credssp_are_refused() {
        let policy = SingleAccountPolicy {
            allowed: Sid::of_current_user().unwrap(),
        };
        let decision = policy
            .validate_received(&credentials("any"), CredentialOrigin::ClientInfo)
            .await
            .unwrap();
        assert!(matches!(decision, CredentialDecision::Reject));
    }
}
