//! Logs a user in at the Windows login screen after the service verified the credentials.
//!
//! This is a credential provider: a library that Windows loads into the login screen. It shows
//! nothing until the service hands over credentials, and uses them once. A fault here would hurt
//! every login, so it must stay small, must not panic, and leaves all decisions to the service.

#![allow(unsafe_code, reason = "Windows calls this library through COM")]

#[path = "../handover.rs"]
#[allow(dead_code, reason = "the service writes what this library reads")]
mod handover;
mod serialization;

use std::fs::OpenOptions;
use std::io::Read as _;
use std::os::windows::fs::OpenOptionsExt as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::{
    CLASS_E_CLASSNOTAVAILABLE, CLASS_E_NOAGGREGATION, E_INVALIDARG, E_NOTIMPL, E_POINTER,
    E_UNEXPECTED, NTSTATUS, S_FALSE,
};
use windows::Win32::Graphics::Gdi::HBITMAP;
use windows::Win32::Storage::FileSystem::SECURITY_IDENTIFICATION;
use windows::Win32::System::Com::{IClassFactory, IClassFactory_Impl};
use windows::Win32::UI::Shell::{
    CPFIS_NONE, CPFS_DISPLAY_IN_BOTH, CPFT_LARGE_TEXT, CPGSR_NO_CREDENTIAL_NOT_FINISHED,
    CPGSR_RETURN_CREDENTIAL_FINISHED, CPUS_LOGON, CPUS_UNLOCK_WORKSTATION,
    CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION, CREDENTIAL_PROVIDER_FIELD_DESCRIPTOR,
    CREDENTIAL_PROVIDER_FIELD_INTERACTIVE_STATE, CREDENTIAL_PROVIDER_FIELD_STATE,
    CREDENTIAL_PROVIDER_GET_SERIALIZATION_RESPONSE, CREDENTIAL_PROVIDER_NO_DEFAULT,
    CREDENTIAL_PROVIDER_STATUS_ICON, CREDENTIAL_PROVIDER_USAGE_SCENARIO, ICredentialProvider,
    ICredentialProvider_Impl, ICredentialProviderCredential, ICredentialProviderCredential_Impl,
    ICredentialProviderCredentialEvents, ICredentialProviderEvents, SHStrDupW,
};
use windows::core::{
    BOOL, GUID, HRESULT, IUnknown, Interface as _, PCWSTR, PWSTR, Ref, Result, implement, w,
};

use handover::{Handover, LIMIT, PIPE};

/// The installer registers the same identifier.
pub const CLASS: GUID = GUID::from_u128(0x7a0c3f52_9b1e_4f0d_8c55_2f6d1be4a9c7);

const POLL: Duration = Duration::from_millis(200);
/// How long the login screen may have to wait for its own answer to a message, before it goes on
/// without. It could otherwise wait forever, if the answer needs the thread that waits.
const CALL_LIMIT: Duration = Duration::from_millis(500);

/// The entry point that COM looks for.
///
/// # Safety
///
/// COM passes valid pointers.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllGetClassObject(
    class: *const GUID,
    interface: *const GUID,
    object: *mut *mut std::ffi::c_void,
) -> HRESULT {
    if class.is_null() || interface.is_null() || object.is_null() {
        return E_POINTER;
    }
    // SAFETY: the pointers are not null, and the caller guarantees that they are valid.
    unsafe {
        *object = std::ptr::null_mut();
        if *class != CLASS {
            return CLASS_E_CLASSNOTAVAILABLE;
        }
        IClassFactory::from(Factory).query(interface, object)
    }
}

/// Never, because a thread of this library may still be running.
#[unsafe(no_mangle)]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    S_FALSE
}

#[implement(IClassFactory)]
struct Factory;

impl IClassFactory_Impl for Factory_Impl {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        interface: *const GUID,
        object: *mut *mut std::ffi::c_void,
    ) -> Result<()> {
        if interface.is_null() || object.is_null() {
            return Err(E_POINTER.into());
        }
        // SAFETY: the pointers are not null, and COM guarantees that they are valid.
        unsafe {
            *object = std::ptr::null_mut();
            if outer.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            ICredentialProvider::from(Provider::default())
                .query(interface, object)
                .ok()
        }
    }

    fn LockServer(&self, _lock: BOOL) -> Result<()> {
        Ok(())
    }
}

/// What the provider, its tile and the waiting thread share.
#[derive(Default)]
struct State {
    unlocking: bool,
    /// Credentials that nobody used yet.
    waiting: Option<Handover>,
    listener: Option<Listener>,
    /// Set while a thread tells the listener something.
    calling: bool,
}

impl State {
    fn has_credentials(&self) -> bool {
        self.waiting.as_ref().is_some_and(Handover::is_current)
    }
}

/// Whom to tell about new credentials.
#[derive(Clone)]
struct Listener {
    events: ICredentialProviderEvents,
    context: usize,
    stop: Arc<AtomicBool>,
}

// SAFETY: Microsoft's sample of a provider that reacts to events calls this interface from its
// own thread too. COM reference counts of the login screen are atomic.
unsafe impl Send for Listener {}

#[derive(Default)]
struct Common {
    state: Mutex<State>,
    /// Signals the end of `calling`.
    called: Condvar,
}

type Shared = Arc<Common>;

fn lock(common: &Common) -> MutexGuard<'_, State> {
    common.state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Common {
    /// Nothing is told to the listener after this, and nothing new is accepted from the service.
    fn stop(&self) {
        let mut state = lock(self);
        if let Some(listener) = state.listener.take() {
            listener.stop.store(true, Ordering::Relaxed);
        }
        let _ = self
            .called
            .wait_timeout_while(state, CALL_LIMIT, |state| state.calling);
    }

    /// Keeps the credentials and tells the listener, unless the thread was stopped.
    fn accept(&self, handover: Handover, stop: &AtomicBool, tell: impl FnOnce(&Listener)) {
        let mut state = lock(self);
        // Checked under the lock, so that nothing begins after `stop` returned.
        if stop.load(Ordering::Relaxed) {
            return;
        }
        state.waiting = Some(handover);
        let Some(listener) = state.listener.clone() else {
            return;
        };
        state.calling = true;
        // The login screen may call back at once.
        drop(state);
        tell(&listener);
        lock(self).calling = false;
        self.called.notify_all();
    }
}

#[implement(ICredentialProvider)]
#[derive(Default)]
struct Provider(Shared);

impl ICredentialProvider_Impl for Provider_Impl {
    fn SetUsageScenario(
        &self,
        scenario: CREDENTIAL_PROVIDER_USAGE_SCENARIO,
        _flags: u32,
    ) -> Result<()> {
        // Not for UAC prompts, which must stay a decision of the user.
        if ![CPUS_LOGON, CPUS_UNLOCK_WORKSTATION].contains(&scenario) {
            return Err(E_NOTIMPL.into());
        }
        lock(&self.0).unlocking = scenario == CPUS_UNLOCK_WORKSTATION;
        Ok(())
    }

    fn SetSerialization(
        &self,
        _credentials: *const CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION,
    ) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Advise(&self, events: Ref<ICredentialProviderEvents>, context: usize) -> Result<()> {
        let events = events.ok()?.clone();
        self.0.stop();
        let stop = Arc::new(AtomicBool::new(false));
        lock(&self.0).listener = Some(Listener {
            events,
            context,
            stop: Arc::clone(&stop),
        });
        let common = Arc::clone(&self.0);
        // Unlike thread::spawn, this reports a failure instead of panicking.
        let thread = thread::Builder::new().spawn(move || wait_for_credentials(&common, &stop));
        if thread.is_err() {
            // The login screen takes the error as a refusal and will not end the call.
            self.0.stop();
            return Err(E_UNEXPECTED.into());
        }
        Ok(())
    }

    fn UnAdvise(&self) -> Result<()> {
        self.0.stop();
        Ok(())
    }

    fn GetFieldDescriptorCount(&self) -> Result<u32> {
        Ok(1)
    }

    fn GetFieldDescriptorAt(
        &self,
        index: u32,
    ) -> Result<*mut CREDENTIAL_PROVIDER_FIELD_DESCRIPTOR> {
        if index != 0 {
            return Err(E_INVALIDARG.into());
        }
        // SAFETY: the string is static. The login screen frees it.
        let label = unsafe { SHStrDupW(w!("WinRDPd")) }?;
        serialization::allocate(CREDENTIAL_PROVIDER_FIELD_DESCRIPTOR {
            dwFieldID: 0,
            cpft: CPFT_LARGE_TEXT,
            pszLabel: label,
            guidFieldType: GUID::zeroed(),
        })
    }

    fn GetCredentialCount(
        &self,
        count: *mut u32,
        default: *mut u32,
        log_in_with_default: *mut BOOL,
    ) -> Result<()> {
        let ready = lock(&self.0).has_credentials();
        // SAFETY: the login screen passes valid pointers.
        unsafe {
            *count = ready.into();
            *default = if ready {
                0
            } else {
                CREDENTIAL_PROVIDER_NO_DEFAULT
            };
            *log_in_with_default = ready.into();
        }
        Ok(())
    }

    fn GetCredentialAt(&self, index: u32) -> Result<ICredentialProviderCredential> {
        if index != 0 {
            return Err(E_INVALIDARG.into());
        }
        Ok(Tile(Arc::clone(&self.0)).into())
    }
}

/// Polls, so that a login screen that goes away never keeps the credentials for itself.
fn wait_for_credentials(common: &Common, stop: &AtomicBool) {
    while !stop.load(Ordering::Relaxed) {
        if let Some(handover) = receive() {
            common.accept(handover, stop, |listener| {
                // SAFETY: the interface is alive, and the context belongs to it.
                let _ = unsafe { listener.events.CredentialsChanged(listener.context) };
            });
        }
        thread::sleep(POLL);
    }
}

fn receive() -> Option<Handover> {
    let mut message = Vec::new();
    OpenOptions::new()
        .read(true)
        // Another program could have created the pipe. It must not act as SYSTEM through us.
        .security_qos_flags(SECURITY_IDENTIFICATION.0)
        .open(PIPE)
        .ok()?
        .take(LIMIT as u64)
        .read_to_end(&mut message)
        .ok()?;
    Handover::decode(&message)
}

/// The entry on the login screen while credentials are waiting.
#[implement(ICredentialProviderCredential)]
struct Tile(Shared);

impl ICredentialProviderCredential_Impl for Tile_Impl {
    fn Advise(&self, _events: Ref<ICredentialProviderCredentialEvents>) -> Result<()> {
        Ok(())
    }

    fn UnAdvise(&self) -> Result<()> {
        Ok(())
    }

    fn SetSelected(&self) -> Result<BOOL> {
        Ok(lock(&self.0).has_credentials().into())
    }

    fn SetDeselected(&self) -> Result<()> {
        Ok(())
    }

    fn GetFieldState(
        &self,
        _field: u32,
        state: *mut CREDENTIAL_PROVIDER_FIELD_STATE,
        interactive: *mut CREDENTIAL_PROVIDER_FIELD_INTERACTIVE_STATE,
    ) -> Result<()> {
        // SAFETY: the login screen passes valid pointers.
        unsafe {
            *state = CPFS_DISPLAY_IN_BOTH;
            *interactive = CPFIS_NONE;
        }
        Ok(())
    }

    fn GetStringValue(&self, _field: u32) -> Result<PWSTR> {
        // SAFETY: the string is static. The login screen frees the copy.
        unsafe { SHStrDupW(w!("WinRDPd")) }
    }

    fn GetSerialization(
        &self,
        response: *mut CREDENTIAL_PROVIDER_GET_SERIALIZATION_RESPONSE,
        credentials: *mut CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION,
        _status_text: *mut PWSTR,
        _status_icon: *mut CREDENTIAL_PROVIDER_STATUS_ICON,
    ) -> Result<()> {
        let mut state = lock(&self.0);
        let ready = state.has_credentials();
        let unlocking = state.unlocking;
        // Taken in any case, so that they serve once at most.
        let handover = state.waiting.take().filter(|_| ready);
        drop(state);
        let Some(handover) = handover else {
            // SAFETY: the login screen passes a valid pointer.
            unsafe { *response = CPGSR_NO_CREDENTIAL_NOT_FINISHED };
            return Ok(());
        };
        let packed = serialization::pack(&handover, unlocking).ok_or(E_INVALIDARG)?;
        let serialization = CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION {
            ulAuthenticationPackage: serialization::negotiate_package()?,
            clsidCredentialProvider: CLASS,
            cbSerialization: packed.len() as u32,
            rgbSerialization: serialization::allocate_bytes(&packed)?,
        };
        // SAFETY: the login screen passes valid pointers, and frees the buffer.
        unsafe {
            *credentials = serialization;
            *response = CPGSR_RETURN_CREDENTIAL_FINISHED;
        }
        Ok(())
    }

    fn ReportResult(
        &self,
        _status: NTSTATUS,
        _substatus: NTSTATUS,
        _status_text: *mut PWSTR,
        _status_icon: *mut CREDENTIAL_PROVIDER_STATUS_ICON,
    ) -> Result<()> {
        // Windows shows its own message.
        Err(E_NOTIMPL.into())
    }

    // The tile has a single text field. Nothing below applies to it.

    fn GetBitmapValue(&self, _field: u32) -> Result<HBITMAP> {
        Err(E_NOTIMPL.into())
    }

    fn GetCheckboxValue(&self, _: u32, _: *mut BOOL, _: *mut PWSTR) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetSubmitButtonValue(&self, _field: u32) -> Result<u32> {
        Err(E_NOTIMPL.into())
    }

    fn GetComboBoxValueCount(&self, _: u32, _: *mut u32, _: *mut u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetComboBoxValueAt(&self, _field: u32, _item: u32) -> Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }

    fn SetStringValue(&self, _field: u32, _value: &PCWSTR) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn SetCheckboxValue(&self, _field: u32, _checked: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn SetComboBoxSelectedValue(&self, _field: u32, _item: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn CommandLinkClicked(&self, _field: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider() -> (ICredentialProvider, Shared) {
        let provider = Provider::default();
        let state = Arc::clone(&provider.0);
        (provider.into(), state)
    }

    fn count(provider: &ICredentialProvider) -> (u32, bool) {
        let (mut count, mut default, mut automatic) = (9, 9, BOOL::default());
        // SAFETY: the pointers refer to live locals.
        unsafe { provider.GetCredentialCount(&mut count, &mut default, &mut automatic) }.unwrap();
        (count, automatic.as_bool())
    }

    fn handover() -> Handover {
        Handover {
            domain: "PC".to_owned(),
            username: "user".to_owned(),
            password: "password".to_owned(),
            expires: handover::expiry(),
        }
    }

    /// Does nothing when told something.
    #[implement(ICredentialProviderEvents)]
    struct Screen;

    impl windows::Win32::UI::Shell::ICredentialProviderEvents_Impl for Screen_Impl {
        fn CredentialsChanged(&self, _context: usize) -> Result<()> {
            Ok(())
        }
    }

    /// Like a login screen that called `Advise`, but without a thread that looks for the service.
    fn listen(common: &Common) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        lock(common).listener = Some(Listener {
            events: Screen.into(),
            context: 1,
            stop: Arc::clone(&stop),
        });
        stop
    }

    #[test]
    fn credentials_that_come_after_the_end_are_dropped() {
        let common = Common::default();
        let stop = listen(&common);
        common.stop();
        common.accept(handover(), &stop, |_| panic!("told after the end"));
        assert!(lock(&common).waiting.is_none());
        // Another login screen is not affected by the old thread.
        let new = listen(&common);
        common.accept(handover(), &stop, |_| panic!("told by the old thread"));
        assert!(lock(&common).waiting.is_none());
        let mut told = false;
        common.accept(handover(), &new, |_| told = true);
        assert!(told && lock(&common).has_credentials());
    }

    #[test]
    fn end_waits_for_a_message_that_is_under_way_but_not_forever() {
        for (length, waits) in [(50, true), (1500, false)] {
            let common = Shared::default();
            let stop = listen(&common);
            let (started, start) = std::sync::mpsc::channel();
            let over = Arc::new(AtomicBool::new(false));
            let caller = thread::spawn({
                let (common, over) = (Arc::clone(&common), Arc::clone(&over));
                move || {
                    common.accept(handover(), &stop, |_| {
                        started.send(()).unwrap();
                        thread::sleep(Duration::from_millis(length));
                        over.store(true, Ordering::Relaxed);
                    });
                }
            });
            start.recv().unwrap();
            common.stop();
            assert_eq!(over.load(Ordering::Relaxed), waits);
            caller.join().unwrap();
        }
    }

    #[test]
    fn credentials_serve_once() {
        let (provider, state) = provider();
        assert_eq!(count(&provider), (0, false));
        lock(&state).waiting = Some(Handover {
            expires: 0,
            ..handover()
        });
        assert_eq!(count(&provider), (0, false), "expired");
        lock(&state).waiting = Some(handover());
        assert_eq!(count(&provider), (1, true));

        // SAFETY: the provider is live.
        let tile = unsafe { provider.GetCredentialAt(0) }.unwrap();
        let serialize = || {
            let mut response = CPGSR_NO_CREDENTIAL_NOT_FINISHED;
            let mut credentials = CREDENTIAL_PROVIDER_CREDENTIAL_SERIALIZATION::default();
            let (mut text, mut icon) = (PWSTR::null(), CREDENTIAL_PROVIDER_STATUS_ICON::default());
            // SAFETY: the pointers refer to live locals.
            unsafe { tile.GetSerialization(&mut response, &mut credentials, &mut text, &mut icon) }
                .unwrap();
            (response, credentials.cbSerialization)
        };
        let (response, length) = serialize();
        assert_eq!(response, CPGSR_RETURN_CREDENTIAL_FINISHED);
        assert!(length > 64);
        assert_eq!(serialize(), (CPGSR_NO_CREDENTIAL_NOT_FINISHED, 0));
        assert_eq!(count(&provider), (0, false));
    }

    #[test]
    fn uac_prompts_are_left_alone() {
        let (provider, _) = provider();
        // SAFETY: the provider is live.
        unsafe {
            assert!(provider.SetUsageScenario(CPUS_LOGON, 0).is_ok());
            assert!(
                provider
                    .SetUsageScenario(windows::Win32::UI::Shell::CPUS_CREDUI, 0)
                    .is_err()
            );
        }
    }
}
