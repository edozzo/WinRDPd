//! Access rules for new objects, written as security descriptor strings.

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::core::{HSTRING, Result};

/// The attributes are valid only during the call of `create`.
pub fn with_rules<T>(
    rules: &str,
    create: impl FnOnce(&SECURITY_ATTRIBUTES) -> Result<T>,
) -> Result<T> {
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the string is terminated and the out pointer is a live local.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(rules),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )
    }?;
    let result = create(&SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: false.into(),
    });
    // SAFETY: this is the documented way to free the descriptor, which nothing uses any more.
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    result
}
