//! Puts credentials into the form that the login screen passes on to Windows.

use windows::Win32::Foundation::{E_OUTOFMEMORY, HANDLE};
use windows::Win32::Security::Authentication::Identity::{
    KERB_INTERACTIVE_UNLOCK_LOGON, KerbInteractiveLogon, KerbWorkstationUnlockLogon, LSA_STRING,
    LsaConnectUntrusted, LsaDeregisterLogonProcess, LsaLookupAuthenticationPackage,
};
use windows::Win32::System::Com::CoTaskMemAlloc;
use windows::core::{PSTR, Result};

use crate::handover::Handover;

const HEADER: usize = 64;
// The layout written below. Other processors would need another one.
const _: () = assert!(size_of::<KERB_INTERACTIVE_UNLOCK_LOGON>() == HEADER);

/// Writes a `KERB_INTERACTIVE_UNLOCK_LOGON` whose strings follow it. The pointers inside are
/// offsets from the start, as the login screen requires. `None` if a string is too long.
pub fn pack(handover: &Handover, unlocking: bool) -> Option<Vec<u8>> {
    let kind = if unlocking {
        KerbWorkstationUnlockLogon
    } else {
        KerbInteractiveLogon
    };
    let mut header = Vec::with_capacity(HEADER);
    let mut strings: Vec<u8> = Vec::new();
    header.extend_from_slice(&kind.0.to_le_bytes());
    header.extend_from_slice(&[0; 4]);
    for text in [&handover.domain, &handover.username, &handover.password] {
        let bytes: Vec<u8> = text.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let length = u16::try_from(bytes.len()).ok()?.to_le_bytes();
        header.extend_from_slice(&length);
        header.extend_from_slice(&length);
        header.extend_from_slice(&[0; 4]);
        header.extend_from_slice(&((HEADER + strings.len()) as u64).to_le_bytes());
        strings.extend_from_slice(&bytes);
    }
    // The logon identifier, which Windows fills in.
    header.extend_from_slice(&[0; 8]);
    header.extend_from_slice(&strings);
    Some(header)
}

/// Windows chooses between Kerberos and NTLM.
pub fn negotiate_package() -> Result<u32> {
    let mut name = *b"Negotiate";
    let name = LSA_STRING {
        Length: name.len() as u16,
        MaximumLength: name.len() as u16,
        Buffer: PSTR(name.as_mut_ptr()),
    };
    let mut connection = HANDLE::default();
    let mut package = 0;
    // SAFETY: the name and the out pointers are live locals, and the connection is closed once.
    unsafe {
        LsaConnectUntrusted(&mut connection).ok()?;
        let result = LsaLookupAuthenticationPackage(connection, &name, &mut package);
        let _ = LsaDeregisterLogonProcess(connection);
        result.ok()?;
    }
    Ok(package)
}

/// Copies a value into memory that the receiver frees with `CoTaskMemFree`.
pub fn allocate<T: Copy>(value: T) -> Result<*mut T> {
    // SAFETY: the memory is checked, large enough and aligned to 16 bytes.
    unsafe {
        let memory = CoTaskMemAlloc(size_of::<T>()).cast::<T>();
        if memory.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        memory.write(value);
        Ok(memory)
    }
}

/// Like [`allocate`], for bytes.
pub fn allocate_bytes(bytes: &[u8]) -> Result<*mut u8> {
    // SAFETY: the memory is checked, new and as long as the slice.
    unsafe {
        let memory = CoTaskMemAlloc(bytes.len()).cast::<u8>();
        if memory.is_null() {
            return Err(E_OUTOFMEMORY.into());
        }
        memory.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        Ok(memory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strings_are_where_the_header_says() {
        let handover = Handover {
            domain: "PC".to_owned(),
            username: "è".to_owned(),
            password: "pw".to_owned(),
            expires: 0,
        };
        let packed = pack(&handover, true).unwrap();
        // SAFETY: the buffer holds the whole structure, which has no invalid bit patterns.
        let header = unsafe {
            packed
                .as_ptr()
                .cast::<KERB_INTERACTIVE_UNLOCK_LOGON>()
                .read_unaligned()
        };
        assert_eq!(header.Logon.MessageType, KerbWorkstationUnlockLogon);
        let text =
            |string: windows::Win32::Security::Authentication::Identity::LSA_UNICODE_STRING| {
                let start = string.Buffer.0 as usize;
                let units: Vec<u16> = packed[start..start + usize::from(string.Length)]
                    .chunks(2)
                    .map(|unit| u16::from_le_bytes([unit[0], unit[1]]))
                    .collect();
                String::from_utf16(&units).unwrap()
            };
        assert_eq!(text(header.Logon.LogonDomainName), "PC");
        assert_eq!(text(header.Logon.UserName), "è");
        assert_eq!(text(header.Logon.Password), "pw");
    }

    #[test]
    fn windows_knows_the_package() {
        negotiate_package().unwrap();
    }
}
