//! Tells Windows about the login library.

use std::path::Path;

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
use windows::Win32::System::Registry::{
    HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_DWORD, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW,
};
use windows::core::{HSTRING, PCWSTR, Result, w};

/// The library has the same identifier.
const PROVIDER: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Authentication\Credential Providers\{7a0c3f52-9b1e-4f0d-8c55-2f6d1be4a9c7}";
const CLASS: &str = r"SOFTWARE\Classes\CLSID\{7a0c3f52-9b1e-4f0d-8c55-2f6d1be4a9c7}";

pub fn add(library: &Path) -> Result<()> {
    let server = format!(r"{CLASS}\InprocServer32");
    set(&server, PCWSTR::null(), &HSTRING::from(library))?;
    set(&server, w!("ThreadingModel"), &HSTRING::from("Apartment"))?;
    // Last, because from here on the login screen loads the library.
    set(PROVIDER, PCWSTR::null(), &HSTRING::from("WinRDPd"))
}

pub fn remove() -> Result<()> {
    for key in [PROVIDER, CLASS] {
        // SAFETY: the path is terminated.
        match unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, &HSTRING::from(key)) } {
            WIN32_ERROR(0) | ERROR_FILE_NOT_FOUND => {}
            error => return Err(error.into()),
        }
    }
    Ok(())
}

/// Who may press Ctrl+Alt+Del by program: bit 0 stands for services. Nobody without a policy.
pub fn secure_attention_policy() -> u32 {
    let (mut value, mut size) = (0_u32, size_of::<u32>() as u32);
    // SAFETY: the strings are static, and the out pointers are live locals of the given size.
    let result = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System"),
            w!("SoftwareSASGeneration"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut size),
        )
    };
    if result.is_ok() { value } else { 0 }
}

fn set(key: &str, name: PCWSTR, value: &HSTRING) -> Result<()> {
    // The size includes the terminator, which an HSTRING has.
    let size = (value.len() + 1) * size_of::<u16>();
    // SAFETY: the strings are terminated, and the value has the given size.
    unsafe {
        RegSetKeyValueW(
            HKEY_LOCAL_MACHINE,
            &HSTRING::from(key),
            name,
            REG_SZ.0,
            Some(value.as_ptr().cast()),
            size as u32,
        )
    }
    .ok()
}
