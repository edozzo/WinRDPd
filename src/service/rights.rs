//! Whether the administrator forbade an account to log on from afar.

use windows::Win32::Foundation::STATUS_NO_MORE_ENTRIES;
use windows::Win32::Security::Authentication::Identity::{
    LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING, LsaClose,
    LsaEnumerateAccountsWithUserRight, LsaFreeMemory, LsaOpenPolicy, POLICY_LOOKUP_NAMES,
    POLICY_VIEW_LOCAL_INFORMATION,
};
use windows::Win32::Security::PSID;
use windows::core::{PWSTR, Result};

use crate::account::Account;

/// "Deny log on through Remote Desktop Services". The name is that of Microsoft's server, but an
/// administrator who sets it expects that the account cannot use the computer from afar.
const DENIAL: &str = "SeDenyRemoteInteractiveLogonRight";

/// Whether the denial applies to the account itself or to one of its groups.
pub fn is_remote_logon_denied(account: &Account) -> Result<bool> {
    any_holder(DENIAL, |sid| account.has(sid))
}

/// Asks about each account and group with this right, until the answer is yes.
fn any_holder(right: &str, mut check: impl FnMut(PSID) -> Result<bool>) -> Result<bool> {
    let mut name: Vec<u16> = right.encode_utf16().collect();
    let length = size_of_val(name.as_slice()) as u16;
    let name = LSA_UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: PWSTR(name.as_mut_ptr()),
    };
    let policy = Policy::open()?;
    let mut holders = std::ptr::null_mut();
    let mut count = 0;
    // SAFETY: the policy is open, the name is live during the call, and the out pointers are live
    // locals.
    let status = unsafe {
        LsaEnumerateAccountsWithUserRight(policy.0, Some(&name), &mut holders, &mut count)
    };
    if status == STATUS_NO_MORE_ENTRIES {
        return Ok(false);
    }
    status.ok()?;
    // SAFETY: on success the function returns an array of structures that hold one pointer to a
    // SID each. The array stays until it is freed below.
    let sids = unsafe { std::slice::from_raw_parts(holders.cast::<PSID>(), count as usize) };
    let mut result = Ok(false);
    for sid in sids {
        result = check(*sid);
        if !matches!(result, Ok(false)) {
            break;
        }
    }
    // SAFETY: nothing uses the array any more.
    let _ = unsafe { LsaFreeMemory(Some(holders)) };
    result
}

struct Policy(LSA_HANDLE);

impl Policy {
    fn open() -> Result<Self> {
        let mut policy = LSA_HANDLE::default();
        let access = POLICY_LOOKUP_NAMES | POLICY_VIEW_LOCAL_INFORMATION;
        // SAFETY: no name means this computer, and the pointers refer to live locals.
        unsafe {
            LsaOpenPolicy(
                None,
                &LSA_OBJECT_ATTRIBUTES::default(),
                access as u32,
                &mut policy,
            )
        }
        .ok()?;
        Ok(Self(policy))
    }
}

impl Drop for Policy {
    fn drop(&mut self) {
        // SAFETY: the handle is open and has no other owner.
        let _ = unsafe { LsaClose(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs an administrator, like the service.
    #[test]
    fn holders_of_a_right_are_found() {
        // Administrators have this right on every computer with default policies.
        let mut count = 0;
        let found = any_holder("SeRemoteInteractiveLogonRight", |sid| {
            assert!(!sid.is_invalid());
            count += 1;
            Ok(false)
        });
        assert_eq!(found, Ok(false));
        assert!(count > 0);
        assert_eq!(
            any_holder("SeRemoteInteractiveLogonRight", |_| Ok(true)),
            Ok(true)
        );
        // A name that Windows does not know is an error, and never means that nobody has it.
        assert!(any_holder("SeNoSuchRight", |_| Ok(false)).is_err());
        // Most computers have no account with this one. That must not be an error.
        assert!(any_holder(DENIAL, |_| Ok(false)).is_ok());
    }
}
