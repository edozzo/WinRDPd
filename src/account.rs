//! Windows accounts: who a password belongs to, and whether that account may connect.
//!
//! The Windows CredSSP backend reports the name inside the delegated credentials without
//! comparing it to the account that authenticated. The name alone proves nothing, so
//! Windows must first confirm the delegated password for it.

#![allow(
    unsafe_code,
    reason = "Windows logon and token APIs are only reachable through FFI"
)]

use ironrdp_server::Credentials;
use windows::Win32::Foundation::{ERROR_LOGON_FAILURE, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, GetLengthSid, GetTokenInformation,
    LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW, LookupAccountSidW, PSID,
    SECURITY_MAX_SID_SIZE, SID_NAME_USE, TOKEN_USER, TokenUser, WELL_KNOWN_SID_TYPE,
    WinBuiltinAdministratorsSid, WinBuiltinRemoteDesktopUsersSid,
};
use windows::core::{BOOL, Error, HSTRING, Owned, PCWSTR, PWSTR, Result};

/// Asks Windows to check a password and returns proof of the account it belongs to.
///
/// A wrong password counts towards the account lockout policy.
pub fn verify(credentials: &Credentials) -> Result<Account> {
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
    Ok(Account(unsafe { Owned::new(token) }))
}

/// The token of an account.
pub struct Account(Owned<HANDLE>);

impl Account {
    /// Takes over a token that Windows returned.
    pub fn from_token(token: Owned<HANDLE>) -> Self {
        Self(token)
    }

    /// The account that runs the tests: a real token of Windows, and no password is needed. Without
    /// its rights, neither of the groups that may connect counts any more, as for a user who is in none
    /// of them. Only the copy changes.
    #[cfg(test)]
    #[allow(dead_code, reason = "not every program that shares this file needs it")]
    pub fn for_test(with_rights: bool) -> Self {
        use windows::Win32::Security::{
            CREATE_RESTRICTED_TOKEN_FLAGS, CreateRestrictedToken, DuplicateToken,
            SID_AND_ATTRIBUTES, SecurityImpersonation, TOKEN_DUPLICATE, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        let mut groups = [WinBuiltinAdministratorsSid, WinBuiltinRemoteDesktopUsersSid]
            .map(|group| well_known(group).unwrap());
        let disabled = groups.each_mut().map(|group| SID_AND_ATTRIBUTES {
            Sid: PSID(group.as_mut_ptr().cast()),
            Attributes: 0,
        });
        let disabled = if with_rights { &[][..] } else { &disabled };
        let (mut own, mut restricted, mut token) = Default::default();
        // SAFETY: the out pointers are live locals, and the groups outlive the calls. Each handle is
        // open after its successful call and gets a single owner.
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_DUPLICATE | TOKEN_QUERY, &mut own).unwrap();
            let own = Owned::new(own);
            CreateRestrictedToken(
                *own,
                CREATE_RESTRICTED_TOKEN_FLAGS(0),
                Some(disabled),
                None,
                None,
                &mut restricted,
            )
            .unwrap();
            let restricted = Owned::new(restricted);
            // Like the token of a network logon.
            DuplicateToken(*restricted, SecurityImpersonation, &mut token).unwrap();
            Self(Owned::new(token))
        }
    }

    pub fn token(&self) -> HANDLE {
        *self.0
    }

    /// Whether the account may use this computer from elsewhere: administrators and the members
    /// of the group that Windows itself uses for that.
    pub fn may_connect(&self) -> Result<bool> {
        Ok(self.is_member(WinBuiltinAdministratorsSid)?
            || self.is_member(WinBuiltinRemoteDesktopUsersSid)?)
    }

    /// Whether the token contains this account or group.
    pub fn has(&self, sid: PSID) -> Result<bool> {
        let mut member = BOOL::default();
        // SAFETY: the caller got the SID from Windows, and the out pointer is a live local. The token
        // comes from a network logon, which gives the impersonation token needed here.
        unsafe { CheckTokenMembership(Some(*self.0), sid, &mut member) }?;
        Ok(member.as_bool())
    }

    fn is_member(&self, group: WELL_KNOWN_SID_TYPE) -> Result<bool> {
        let mut group = well_known(group)?;
        self.has(PSID(group.as_mut_ptr().cast()))
    }

    pub fn sid(&self) -> Result<Sid> {
        Sid::of_token(&self.0)
    }
}

/// Elements of u32 satisfy the alignment of a SID.
type SidBuffer = [u32; (SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<u32>())];

fn well_known(group: WELL_KNOWN_SID_TYPE) -> Result<SidBuffer> {
    let mut buffer = SidBuffer::default();
    let mut size = size_of_val(&buffer) as u32;
    let sid = PSID(buffer.as_mut_ptr().cast());
    // SAFETY: the buffer has the maximum size of a SID, and the size is a live local.
    unsafe { CreateWellKnownSid(group, None, Some(sid), &mut size) }?;
    Ok(buffer)
}

/// Binary form of a security identifier. Equal bytes mean equal SIDs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sid(Vec<u8>);

impl Sid {
    #[cfg(test)]
    #[allow(dead_code, reason = "not every program that shares this file needs it")]
    pub fn for_test(number: u8) -> Self {
        Self(vec![number])
    }

    #[allow(dead_code, reason = "tests of the synthetic server look inside")]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// The form that access rules use, such as `S-1-5-18`.
    pub fn text(&self) -> Result<String> {
        let mut bytes = self.0.clone();
        let mut text = PWSTR::null();
        // SAFETY: the bytes are a valid SID, and the out pointer is a live local. The string is copied
        // before it is freed in the documented way.
        unsafe {
            ConvertSidToStringSidW(PSID(bytes.as_mut_ptr().cast()), &mut text)?;
            let copy = text.to_string();
            LocalFree(Some(HLOCAL(text.0.cast())));
            Ok(copy?)
        }
    }

    /// The domain and the name that Windows uses for the account.
    pub fn names(&self) -> Result<(String, String)> {
        let mut bytes = self.0.clone();
        // Longer than any account or domain name.
        let (mut name, mut domain) = ([0_u16; 512], [0_u16; 512]);
        let (mut name_size, mut domain_size) = (name.len() as u32, domain.len() as u32);
        let mut kind = SID_NAME_USE::default();
        // SAFETY: the bytes are a valid SID, and the buffers have the given sizes.
        unsafe {
            LookupAccountSidW(
                PCWSTR::null(),
                PSID(bytes.as_mut_ptr().cast()),
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_size,
                Some(PWSTR(domain.as_mut_ptr())),
                &mut domain_size,
                &mut kind,
            )
        }?;
        let text = |buffer: &[u16], size: u32| String::from_utf16_lossy(&buffer[..size as usize]);
        Ok((text(&domain, domain_size), text(&name, name_size)))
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
    fn unknown_account_is_not_verified() {
        assert!(verify(&credentials("winrdpd-no-such-user")).is_err());
    }

    /// Needs an administrator, like the service.
    #[test]
    fn only_members_of_the_two_groups_may_connect() {
        let (member, other) = (Account::for_test(true), Account::for_test(false));
        // The same user, so only the groups make the difference.
        assert_eq!(member.sid().unwrap(), other.sid().unwrap());
        assert_eq!(member.may_connect(), Ok(true));
        assert_eq!(other.may_connect(), Ok(false));
    }

    #[test]
    fn identifiers_have_a_text() {
        let system = Sid(vec![1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0]);
        assert_eq!(system.text().unwrap(), "S-1-5-18");
        // Complete, because Windows reads as many bytes as the second one announces. Only the revision
        // is wrong.
        let unknown = Sid(vec![0, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0]);
        assert!(unknown.text().is_err());
    }

    #[test]
    fn embedded_nul_is_refused() {
        let error = verify(&credentials("user\0ignored")).err().unwrap();
        assert_eq!(error.code(), ERROR_LOGON_FAILURE.to_hresult());
    }
}
