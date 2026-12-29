//! Limits that the network process sets for itself, before it reads anything from a client.

#![allow(
    unsafe_code,
    reason = "mitigation policies are only reachable through FFI"
)]

use windows::Win32::System::SystemServices::{
    PROCESS_MITIGATION_DYNAMIC_CODE_POLICY, PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY,
    PROCESS_MITIGATION_IMAGE_LOAD_POLICY,
};
use windows::Win32::System::Threading::{
    PROCESS_MITIGATION_POLICY, ProcessDynamicCodePolicy, ProcessExtensionPointDisablePolicy,
    ProcessImageLoadPolicy, SetProcessMitigationPolicy,
};
use windows::core::Result;

/// Nobody can take these back while the process runs.
pub fn apply() -> Result<()> {
    // No code but that of files: neither new nor changed.
    let mut code = PROCESS_MITIGATION_DYNAMIC_CODE_POLICY::default();
    code.Anonymous.Flags = 1;
    set(ProcessDynamicCodePolicy, &code)?;
    // No old mechanisms that load foreign libraries.
    let mut points = PROCESS_MITIGATION_EXTENSION_POINT_DISABLE_POLICY::default();
    points.Anonymous.Flags = 1;
    set(ProcessExtensionPointDisablePolicy, &points)?;
    // No libraries from other computers, or from files that a process like this one could write.
    let mut images = PROCESS_MITIGATION_IMAGE_LOAD_POLICY::default();
    images.Anonymous.Flags = 0b11;
    set(ProcessImageLoadPolicy, &images)
}

fn set<T>(policy: PROCESS_MITIGATION_POLICY, value: &T) -> Result<()> {
    // SAFETY: the callers pass the structure that belongs to the policy, and it is live during the
    // call.
    unsafe { SetProcessMitigationPolicy(policy, (&raw const *value).cast(), size_of::<T>()) }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use windows::Win32::System::Memory::{
        MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc,
    };

    const MARK: &str = "WINRDPD_TEST_HARDENING";

    fn can_make_code() -> bool {
        // SAFETY: the call only reserves new memory, which stays until the process ends.
        let memory =
            unsafe { VirtualAlloc(None, 4096, MEM_COMMIT | MEM_RESERVE, PAGE_EXECUTE_READWRITE) };
        !memory.is_null()
    }

    /// Runs itself again, because the limits cannot be removed from the process of the tests.
    #[test]
    fn hardened_process_makes_no_code() {
        if std::env::var_os(MARK).is_some() {
            assert!(can_make_code());
            super::apply().unwrap();
            assert!(!can_make_code());
            return;
        }
        let name = "hardening::tests::hardened_process_makes_no_code";
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(MARK, "1")
            .status();
        assert!(status.unwrap().success());
    }
}
