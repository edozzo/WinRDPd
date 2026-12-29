//! What the service keeps on disk.
//!
//! Everything lives below Program Files, where only administrators can write. The TLS key and
//! the log are in a directory of their own, which other users cannot even read.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::HSTRING;

use super::security::with_rules;
use crate::server::Identity;

/// Full access for SYSTEM and administrators, inherited by the files, and nothing from above.
const PRIVATE: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// Where the service is installed. The environment is not asked, because a user can change it.
pub fn installation() -> windows::core::Result<PathBuf> {
    // SAFETY: the identifier is static. The string is copied before it is freed, as documented.
    unsafe {
        let path = SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        Ok(PathBuf::from(text?).join("WinRDPd"))
    }
}

pub fn own_directory() -> io::Result<PathBuf> {
    let mut path = std::env::current_exe()?;
    path.pop();
    Ok(path)
}

pub fn log_file(directory: &Path) -> PathBuf {
    directory.join("private").join("log.txt")
}

pub fn read_identity(directory: &Path) -> io::Result<Identity> {
    let directory = directory.join("private");
    Ok(Identity {
        certificate: fs::read(directory.join("certificate.der"))?,
        key: fs::read(directory.join("key.der"))?,
    })
}

/// Creates the certificate, unless there is one, so that an update changes nothing for clients.
pub fn ensure_identity(directory: &Path) -> Result<(), Box<dyn Error>> {
    let private = directory.join("private");
    if !private.exists() {
        create_private_directory(&private)?;
    }
    // Earlier versions had a password of their own.
    let _ = fs::remove_file(private.join("password.txt"));
    let (certificate, key) = (private.join("certificate.der"), private.join("key.der"));
    // An installation that was interrupted left at most one of them.
    if certificate.exists() && key.exists() {
        return Ok(());
    }
    let identity = Identity::new()?;
    for (path, content) in [(&certificate, &identity.certificate), (&key, &identity.key)] {
        if path.exists() {
            fs::remove_file(path)?;
        }
        fs::write(path.with_extension("new"), content)?;
    }
    // Only complete files get their names.
    for path in [&certificate, &key] {
        fs::rename(path.with_extension("new"), path)?;
    }
    Ok(())
}

/// The access rules apply from the first moment, so that nobody can open a file in between.
fn create_private_directory(path: &Path) -> windows::core::Result<()> {
    with_rules(PRIVATE, |security| {
        // SAFETY: the path is terminated, and the attributes are live during the call.
        unsafe { CreateDirectoryW(&HSTRING::from(path), Some(security)) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_stays_unless_a_part_is_missing() {
        let name = format!("winrdpd-identity-{}", std::process::id());
        let directory = std::env::temp_dir().join(name);
        fs::create_dir_all(&directory).unwrap();
        let read = || {
            ensure_identity(&directory).unwrap();
            let identity = read_identity(&directory).unwrap();
            (identity.certificate, identity.key)
        };
        let first = read();
        assert_eq!(read(), first);
        for file in ["key.der", "certificate.der"] {
            let before = read();
            fs::remove_file(directory.join("private").join(file)).unwrap();
            let after = read();
            // Both are new, because they belong together.
            assert!(after.0 != before.0 && after.1 != before.1);
        }
        fs::remove_dir_all(directory).unwrap();
    }
}
