//! Keeps clients without NLA at a login form until their credentials are verified.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use ironrdp_server::{
    CredentialDecision, CredentialOrigin, CredentialValidationError, CredentialValidator,
    Credentials,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::Accounts;
use super::connection::Connections;
use crate::capture::Update;
use crate::form::{Form, Step};
use crate::input::{Action, Control};
use crate::log::log;

/// Strangers can hold the only connection for this long. A client that does not read may not see
/// the end of the form, and then [`super::LOGIN_LIMIT`] ends the connection.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(120);
/// For each connection. The limit for the address counts all of them.
const TRIES: u32 = 3;

/// Clones share the state of the current connection.
#[derive(Clone)]
pub struct Gate {
    accounts: Arc<dyn Accounts>,
    control: Control,
    failures: Arc<AtomicU32>,
    client: Arc<Mutex<Client>>,
    connections: Connections,
}

#[derive(Default)]
struct Client {
    is_admitted: bool,
    /// The name that the client sent, if any.
    user: String,
    keyboard_layout: u32,
}

impl Gate {
    pub fn new(accounts: Arc<dyn Accounts>, control: Control, connections: Connections) -> Self {
        Self {
            accounts,
            control,
            failures: Arc::default(),
            client: Arc::default(),
            connections,
        }
    }

    fn client(&self) -> MutexGuard<'_, Client> {
        self.client.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Must run before anything else of a new connection.
    pub fn reset(&self) {
        *self.client() = Client::default();
        self.failures.store(0, Ordering::Relaxed);
        // Nobody receives it, so no input passes before the login.
        drop(self.control.divert());
    }

    pub fn set_keyboard_layout(&self, layout: u32) {
        self.client().keyboard_layout = layout;
    }

    pub fn is_admitted(&self) -> bool {
        self.client().is_admitted
    }

    pub fn failures(&self) -> u32 {
        self.failures.load(Ordering::Relaxed)
    }

    async fn try_credentials(&self, credentials: &Credentials) -> bool {
        // Counted first, because a client that leaves before the answer cancels this function.
        self.failures.fetch_add(1, Ordering::Relaxed);
        let admitted = self.accounts.admit(credentials).await;
        log(&format!("login without NLA: success={admitted}"));
        if admitted {
            self.failures.fetch_sub(1, Ordering::Relaxed);
            self.client().is_admitted = true;
            self.connections.served().logged_in();
        }
        admitted
    }

    /// Shows the form first if necessary, and the desktop only after the login. Must run inside a
    /// Tokio runtime.
    pub fn capture(
        &self,
        size: (u32, u32),
        desktop: impl Fn() -> mpsc::Receiver<Update> + Send + 'static,
    ) -> mpsc::Receiver<Update> {
        if self.is_admitted() {
            self.control.restore();
            return desktop();
        }
        let (updates, receiver) = mpsc::channel(1);
        let gate = self.clone();
        // Input goes to the form from this moment on, and never to the desktop.
        let input = self.control.divert();
        tokio::spawn(async move {
            let is_admitted = tokio::select! {
                // First, so that nobody is logged in for a client that already left.
                biased;
                () = updates.closed() => false,
                result = timeout(LOGIN_TIMEOUT, gate.ask(size, input, &updates)) => {
                    result.unwrap_or(false)
                }
            };
            if !is_admitted {
                // The closed channel ends the session. The input stays away from the desktop.
                return;
            }
            gate.control.restore();
            let mut desktop = desktop();
            loop {
                tokio::select! {
                    () = updates.closed() => return,
                    update = desktop.recv() => {
                        let Some(update) = update else { return };
                        if updates.send(update).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        receiver
    }

    /// Returns whether the client is admitted.
    async fn ask(
        &self,
        size: (u32, u32),
        mut input: mpsc::Receiver<Action>,
        updates: &mpsc::Sender<Update>,
    ) -> bool {
        let mut form = {
            let client = self.client();
            Form::new(client.user.clone(), client.keyboard_layout, size)
        };
        if self.failures() > 0 {
            form.failed();
        }
        loop {
            match form.draw() {
                Ok(frame) => {
                    if updates.send(Update::Image(frame)).await.is_err() {
                        return false;
                    }
                }
                Err(error) => {
                    log(&format!("no login form: {error}"));
                    return false;
                }
            }
            // Everything that waits becomes one picture.
            let mut is_current = true;
            while is_current || !input.is_empty() {
                let Some(action) = input.recv().await else {
                    return false;
                };
                match form.apply(action) {
                    Step::Nothing => {}
                    Step::Changed => is_current = false,
                    Step::Submit(credentials) => {
                        if let Ok(frame) = form.draw()
                            && updates.send(Update::Image(frame)).await.is_err()
                        {
                            return false;
                        }
                        if self.try_credentials(&credentials).await {
                            return true;
                        }
                        if self.failures() >= TRIES {
                            return false;
                        }
                        form.failed();
                        is_current = false;
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl CredentialValidator for Gate {
    /// Every client gets in as far as the form.
    async fn validate(
        &self,
        credentials: &Credentials,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        // Many clients send only a name, or nothing.
        if !credentials.password.is_empty() {
            self.try_credentials(credentials).await;
        }
        self.client().user = match credentials.domain.as_deref() {
            Some(domain) if !domain.is_empty() => format!("{domain}\\{}", credentials.username),
            _ => credentials.username.clone(),
        };
        Ok(CredentialDecision::Accept)
    }

    async fn validate_received(
        &self,
        credentials: &Credentials,
        _origin: CredentialOrigin,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        self.validate(credentials).await
    }
}
