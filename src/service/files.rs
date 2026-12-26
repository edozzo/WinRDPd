//! What the service keeps on disk.
//!
//! Everything lives below Program Files, where only administrators can write. The secrets are in
//! a directory of their own, which other users cannot even read.

use std::error::Error;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::CreateDirectoryW;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
use windows::core::HSTRING;

use super::security::with_rules;
use crate::server::{Identity, disposable_password};

/// Full access for SYSTEM and administrators, inherited by the files, and nothing from above.
const PRIVATE: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

pub struct Secrets {
    pub password: String,
    pub identity: Identity,
}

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

pub fn read_secrets(directory: &Path) -> io::Result<Secrets> {
    let directory = directory.join("private");
    Ok(Secrets {
        password: fs::read_to_string(directory.join("password.txt"))?,
        identity: Identity {
            certificate: fs::read(directory.join("certificate.der"))?,
            key: fs::read(directory.join("key.der"))?,
        },
    })
}

/// Returns the existing secrets, or creates them, so that an update changes nothing for clients.
pub fn ensure_secrets(directory: &Path) -> Result<Secrets, Box<dyn Error>> {
    let private = directory.join("private");
    if private.exists() {
        return Ok(read_secrets(directory)?);
    }
    let secrets = Secrets {
        password: disposable_password()?,
        identity: Identity::new()?,
    };
    create_private_directory(&private)?;
    fs::write(private.join("password.txt"), &secrets.password)?;
    fs::write(
        private.join("certificate.der"),
        &secrets.identity.certificate,
    )?;
    fs::write(private.join("key.der"), &secrets.identity.key)?;
    Ok(secrets)
}

/// The access rules apply from the first moment, so that nobody can open a file in between.
fn create_private_directory(path: &Path) -> windows::core::Result<()> {
    with_rules(PRIVATE, |security| {
        // SAFETY: the path is terminated, and the attributes are live during the call.
        unsafe { CreateDirectoryW(&HSTRING::from(path), Some(security)) }
    })
}
