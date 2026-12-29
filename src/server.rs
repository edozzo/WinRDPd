//! RDP server that requires NLA and sends the desktop until the local user stops it.

mod clipboard;
mod connection;
mod gate;
mod sound;

use std::error::Error;
use std::net::{SocketAddr, TcpListener};
use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ironrdp_displaycontrol::pdu::DisplayControlMonitorLayout;
use ironrdp_pdu::rdp::capability_sets::BitmapCodecs;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_server::{
    BitmapUpdate, ColorPointer, ConnectionHandler, ConnectionInfo, ConnectionPolicy,
    CredentialDecision, CredentialOrigin, CredentialValidationError, CredentialValidator,
    Credentials, CredsspBackend, DEFAULT_REDRAW_INTERVAL, DesktopSize, DisplayContext,
    DisplayUpdate, ErrorInfoDisconnectHandle, NStatusCode, PixelFormat, PostConnectionAction,
    RGBAPointer, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, ServerError, ServerResult,
};
use rcgen::{CertifiedKey, KeyPair, generate_simple_self_signed};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

use crate::attempts::Door;
use crate::capture::{self, BYTES_PER_PIXEL, Frame, Update};
use crate::display;
use crate::input::{Control, Session};
use crate::log::log;
use crate::pointer::{Pixels, Pointer};
use crate::viewing::{Permission, Request};
pub use clipboard::Clipboard;
use connection::{Connection, Connections, Listener};
use gate::Gate;
pub use sound::Sound;

pub const USERNAME: &str = "winrdpd";
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);
/// Without NLA, from the arrival to the login. Longer than the form lasts, whose end is friendlier.
const LOGIN_LIMIT: Duration = Duration::from_secs(150);

/// 32 symbols that are hard to confuse, so that each random byte gives exactly five bits.
const PASSWORD_SYMBOLS: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";
const PASSWORD_LENGTH: usize = 20;

/// Returns a random password of 100 bits. It protects no account and dies with the process.
pub fn disposable_password() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; PASSWORD_LENGTH];
    getrandom::fill(&mut bytes)?;
    Ok(bytes
        .iter()
        .map(|byte| char::from(PASSWORD_SYMBOLS[usize::from(byte % 32)]))
        .collect())
}

/// What the server proves to its clients. Both parts are in DER form.
pub struct Identity {
    pub certificate: Vec<u8>,
    pub key: Vec<u8>,
}

impl Identity {
    /// Creates a self-signed certificate with a new key.
    pub fn new() -> Result<Self, rcgen::Error> {
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(["winrdpd".to_owned()])?;
        Ok(Self {
            certificate: cert.der().to_vec(),
            key: signing_key.serialize_der(),
        })
    }
}

/// Serves the desktop of this process until an error occurs. Every login sends a request,
/// which the window answers.
pub fn run(
    address: SocketAddr,
    password: String,
    requests: std::sync::mpsc::Sender<Request>,
    control: Control,
) -> Result<(), String> {
    let screen = Screen {
        size: || display::size().map_err(|error| error.to_string()),
        capture: capture::start,
        // Somebody else sits at this screen.
        resize: None,
        clipboard: None,
        sound: None,
    };
    let identity = Identity::new().map_err(|error| error.to_string())?;
    run_with(
        address,
        Login::Password(password),
        identity,
        requests,
        screen,
        control,
        || {},
    )
}

/// Like [`run`], but images and input go elsewhere. Calls `listening` once clients can connect.
pub fn run_with<S, C>(
    address: SocketAddr,
    login: Login,
    identity: Identity,
    requests: std::sync::mpsc::Sender<Request>,
    screen: Screen<S, C>,
    control: Control,
    listening: impl FnOnce(),
) -> Result<(), String>
where
    S: Fn() -> Result<(u32, u32), String> + Send + 'static,
    C: Fn() -> mpsc::Receiver<Update> + Clone + Send + Sync + 'static,
{
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|runtime| {
            let server = build(address, login, identity, requests, screen, control)?;
            listening();
            tokio::task::LocalSet::new().block_on(&runtime, server.run())?;
            Ok(())
        });
    // The error crosses a thread boundary, which the boxed type does not allow.
    result.map_err(|error: Box<dyn Error>| error.to_string())
}

/// Who may log in.
pub enum Login {
    /// The user [`USERNAME`] with this password. Needs NLA.
    Password(String),
    /// Windows accounts. Needs NLA.
    Windows(Arc<dyn Accounts>),
    /// Windows accounts, without NLA. Clients that send no password get a login form.
    Form(Arc<dyn Accounts>),
}

/// Decides about clients that Windows already authenticated.
#[async_trait::async_trait]
pub trait Accounts: Send + Sync {
    /// The name in the credentials is only a claim, which their password must prove.
    async fn admit(&self, credentials: &Credentials) -> bool;
    /// A client connected. Returns whether it may try to log in. Nobody else is served meanwhile, so
    /// this may wait for a short time.
    fn arrived(&self, client: SocketAddr) -> bool;
    /// NLA refused the client without a call of [`Self::admit`].
    fn failed(&self);
    /// The client passed NLA.
    fn passed(&self) {}
    /// Runs after every connection, admitted or not.
    fn left(&self);
}

/// The only account of [`Login::Password`], which IronRDP checks.
#[derive(Default)]
struct Disposable(Mutex<Door>);

impl Disposable {
    fn door(&self) -> MutexGuard<'_, Door> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait::async_trait]
impl Accounts for Disposable {
    async fn admit(&self, _credentials: &Credentials) -> bool {
        false
    }

    fn arrived(&self, client: SocketAddr) -> bool {
        self.door().arrived(client.ip(), Instant::now())
    }

    fn failed(&self) {
        self.door().may_try("", USERNAME, Instant::now());
    }

    fn passed(&self) {
        self.door().succeeded("", USERNAME, Instant::now());
    }

    fn left(&self) {
        self.door().left();
    }
}

/// Remembers whether the current client was already counted.
struct Validator {
    accounts: Arc<dyn Accounts>,
    asked: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl CredentialValidator for Validator {
    async fn validate(
        &self,
        credentials: &Credentials,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        self.asked.store(true, Ordering::Relaxed);
        let admitted = self.accounts.admit(credentials).await;
        // The client must not learn whether the password or the authorization failed.
        Ok(if admitted {
            CredentialDecision::Accept
        } else {
            CredentialDecision::Reject
        })
    }

    async fn validate_received(
        &self,
        credentials: &Credentials,
        origin: CredentialOrigin,
    ) -> Result<CredentialDecision, CredentialValidationError> {
        match origin {
            CredentialOrigin::CredSspDelegated => self.validate(credentials).await,
            CredentialOrigin::ClientInfo => Ok(CredentialDecision::Reject),
        }
    }
}

/// The desktop, as far as the server needs it.
pub struct Screen<S, C> {
    pub size: S,
    /// Starts a capture that ends when the receiver is dropped. A closed channel ends the session.
    pub capture: C,
    /// Asks for the best resolution for a client of this size. A later image shows the result.
    pub resize: Option<Resize>,
    pub clipboard: Option<Clipboard>,
    pub sound: Option<Sound>,
}

pub type Resize = Arc<dyn Fn(u32, u32) + Send + Sync>;

struct Server {
    rdp: RdpServer,
    listener: TcpListener,
    connections: Connections,
    /// Raw subject public key of the TLS certificate, which tests pin.
    #[cfg_attr(not(test), expect(dead_code, reason = "tests observe this field"))]
    public_key: Vec<u8>,
}

impl Server {
    async fn run(self) -> Result<(), Box<dyn Error>> {
        let mut rdp = self.rdp;
        let mut listener = Listener::new(self.listener, self.connections)?;
        Ok(rdp.serve(&mut listener).await?)
    }
}

fn build<S, C>(
    address: SocketAddr,
    login: Login,
    identity: Identity,
    requests: std::sync::mpsc::Sender<Request>,
    screen: Screen<S, C>,
    control: Control,
) -> Result<Server, Box<dyn Error>>
where
    S: Fn() -> Result<(u32, u32), String> + Send + 'static,
    C: Fn() -> mpsc::Receiver<Update> + Clone + Send + Sync + 'static,
{
    let key = PrivatePkcs8KeyDer::from(identity.key);
    let public_key = KeyPair::try_from(&key)?.public_key_raw().to_vec();

    // TlsIdentityCtx::make_acceptor is avoided because it honors SSLKEYLOGFILE, which
    // writes TLS session secrets to disk.
    let tls = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![CertificateDer::from(identity.certificate)], key.into())?;

    let listener = TcpListener::bind(address)?;
    let connections = Connections::default();
    let size = checked_size((screen.size)()?).ok_or("unsupported display size")?;
    let (peer, viewer) = watch::channel(None);
    // The handle exists only once the server that owns the display is built.
    let disconnect = Arc::new(OnceLock::new());
    let resized = Resized::default();
    let asked = Arc::new(AtomicBool::new(false));
    let resize = screen.resize.clone();
    let clipboard = screen.clipboard.clone();
    let sound = screen.sound.clone();
    let gate = match &login {
        Login::Form(accounts) => Some(Gate::new(
            Arc::clone(accounts),
            control.clone(),
            connections.clone(),
        )),
        _ => None,
    };
    let screen = Screen {
        capture: {
            let (gate, capture) = (gate.clone(), screen.capture);
            move |size: Size| match &gate {
                Some(gate) => {
                    gate.capture((size.0.get().into(), size.1.get().into()), capture.clone())
                }
                None => capture(),
            }
        },
        size: screen.size,
        resize: screen.resize,
        clipboard: screen.clipboard,
        sound: screen.sound,
    };
    let tls = TlsAcceptor::from(Arc::new(tls));
    let builder = RdpServer::builder().with_addr(listener.local_addr()?);
    let builder = match &login {
        Login::Form(_) => builder.with_tls(tls),
        _ => builder.with_hybrid(tls, public_key.clone()),
    };
    let mut rdp = builder
        .with_input_handler(control.clone())
        .with_display_handler(Display {
            screen,
            size,
            viewer,
            requests,
            control,
            disconnect: Arc::clone(&disconnect),
            resized: resized.clone(),
            connections: connections.clone(),
        })
        // Without optional codecs, updates use the baseline lossless bitmap encoding.
        .with_bitmap_codecs(BitmapCodecs::default())
        // The upstream default lets a second authenticated client evict the first.
        .with_connection_policy(ConnectionPolicy::Reject)
        .with_negotiation_timeout(NEGOTIATION_TIMEOUT)
        .with_cliprdr_factory(clipboard.map(|clipboard| Box::new(clipboard) as _))
        .with_sound_factory(sound.map(|sound| Box::new(sound) as _))
        .with_connection_handler(Some(Box::new(Handler {
            connections: connections.clone(),
            peer,
            resized,
            refused: false,
            asked: Arc::clone(&asked),
            accounts: match &login {
                Login::Password(_) => Arc::new(Disposable::default()),
                Login::Windows(accounts) | Login::Form(accounts) => Arc::clone(accounts),
            },
            resize,
            gate: gate.clone(),
        })))
        .build();
    disconnect.get_or_init(|| rdp.error_info_disconnect_handle());
    // A client can ask for a full redraw as often as it likes.
    rdp.enable_redraw_pacing(DEFAULT_REDRAW_INTERVAL);
    match login {
        Login::Password(password) => rdp.set_credentials(Some(Credentials {
            username: USERNAME.to_owned(),
            password,
            domain: None,
        })),
        Login::Windows(accounts) => {
            rdp.set_credssp_backend(CredsspBackend::Windows);
            rdp.set_credential_validator(Some(Arc::new(Validator { accounts, asked })));
        }
        Login::Form(_) => {
            let gate = gate.ok_or("no login form")?;
            rdp.set_credential_validator(Some(Arc::new(gate)));
        }
    }
    Ok(Server {
        rdp,
        listener,
        connections,
        public_key,
    })
}

/// Remembers the current peer and prints outcomes. Credentials never reach these callbacks.
struct Handler {
    connections: Connections,
    peer: watch::Sender<Option<SocketAddr>>,
    resized: Resized,
    /// The current client may not try to log in.
    refused: bool,
    /// Set by the [`Validator`], which passes the credentials on.
    asked: Arc<AtomicBool>,
    accounts: Arc<dyn Accounts>,
    resize: Option<Resize>,
    /// Exists only without NLA.
    gate: Option<Gate>,
}

impl ConnectionHandler for Handler {
    fn on_accept(&mut self, peer: SocketAddr) -> bool {
        let connection = self.connections.serve_latest();
        self.refused = !self.accounts.arrived(peer);
        if self.refused {
            log(&format!("refused: peer={peer}"));
        }
        if let Some(gate) = &self.gate {
            // With NLA the login itself is refused, and the client learns why.
            if self.refused {
                self.accounts.left();
                return false;
            }
            gate.reset();
            connection.must_log_in_within(LOGIN_LIMIT);
        }
        self.peer.send_replace(Some(peer));
        self.asked.store(false, Ordering::Relaxed);
        true
    }

    fn logon_refusal(&mut self, _peer: SocketAddr) -> Option<NStatusCode> {
        self.refused.then_some(NStatusCode::ACCOUNT_LOCKED_OUT)
    }

    fn on_authenticated(&mut self, success: bool, reason: Option<&str>) {
        if success {
            self.accounts.passed();
        } else if !self.refused && !self.asked.load(Ordering::Relaxed) {
            self.accounts.failed();
        }
        let peer = *self.peer.borrow();
        log(&format!(
            "login: peer={peer:?} success={success} reason={reason:?}"
        ));
    }

    /// Runs after the login, before the first image.
    fn on_connection_info(&mut self, info: &ConnectionInfo) {
        if let Some(gate) = &self.gate {
            gate.set_keyboard_layout(info.keyboard_layout);
        }
        if let Some(resize) = &self.resize {
            let size = info.client_desktop_size;
            resize(size.width.into(), size.height.into());
        }
    }

    fn on_disconnected(
        &mut self,
        peer: SocketAddr,
        duration: Duration,
        error: Option<&ServerError>,
    ) -> PostConnectionAction {
        // The client may have left in the middle of a change of size.
        self.resized.take();
        self.accounts.left();
        // Clients that close their window often end with a reset, so an error is not a fault.
        log(&format!(
            "closed: peer={peer} duration={duration:.1?} error={error:?}"
        ));
        PostConnectionAction::Continue
    }
}

type Size = (NonZeroU16, NonZeroU16);

fn checked_size((width, height): (u32, u32)) -> Option<Size> {
    let side = |length| NonZeroU16::new(u16::try_from(length).ok()?);
    Some((side(width)?, side(height)?))
}

struct Display<S, C> {
    screen: Screen<S, C>,
    /// The size last announced to the client.
    size: Size,
    viewer: watch::Receiver<Option<SocketAddr>>,
    requests: std::sync::mpsc::Sender<Request>,
    control: Control,
    disconnect: Arc<OnceLock<ErrorInfoDisconnectHandle>>,
    resized: Resized,
    connections: Connections,
}

#[async_trait::async_trait]
impl<S, C> RdpServerDisplay for Display<S, C>
where
    S: Fn() -> Result<(u32, u32), String> + Send,
    C: Fn(Size) -> mpsc::Receiver<Update> + Clone + Send + Sync + 'static,
{
    async fn size(&mut self) -> DesktopSize {
        // On failure the old size stays, and the next image corrects it.
        let size = self.resized.size();
        if let Some(size) = size.or_else(|| (self.screen.size)().ok().and_then(checked_size)) {
            self.size = size;
        }
        DesktopSize {
            width: self.size.0.get(),
            height: self.size.1.get(),
        }
    }

    /// Runs after a client authenticated, and again after each change of size.
    async fn updates(
        &mut self,
        _context: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let live = match self.resized.take() {
            Some(old) => {
                if let Some(size) = old.waiting_size() {
                    self.size = size;
                }
                // First, because the end of the old input session would also end a new one.
                drop(old.input);
                Live {
                    input: self.control.begin(old.permission.clone(), self.size),
                    permission: old.permission,
                    size: self.size,
                    frames: old.frames,
                    waiting: old.waiting,
                    _end: old._end,
                }
            }
            None => {
                let (request, permission) = Request::new(*self.viewer.borrow());
                // Without a window nobody can answer. The dropped request then refuses the client.
                let _ = self.requests.send(request);
                Live {
                    input: self.control.begin(permission.clone(), self.size),
                    _end: End::follow(permission.clone(), self.connections.served()),
                    permission,
                    size: self.size,
                    frames: None,
                    waiting: None,
                }
            }
        };
        Ok(Box::new(Updates {
            live: Some(live),
            capture: self.screen.capture.clone(),
            disconnect: self.disconnect.get().cloned(),
            resized: self.resized.clone(),
        }))
    }

    fn request_layout(&mut self, layout: DisplayControlMonitorLayout) {
        if let Some(resize) = &self.screen.resize
            && let Some(monitor) = layout
                .monitors()
                .iter()
                .find(|monitor| monitor.is_primary())
        {
            let (width, height) = monitor.dimensions();
            resize(width, height);
        }
    }

    async fn offers_display_control(&mut self) -> bool {
        self.screen.resize.is_some()
    }
}

/// A session in progress. It moves through [`Resized`] while the client changes its size.
struct Live {
    /// Input passes only while this exists.
    input: Session,
    permission: Permission,
    size: Size,
    /// Exists only after the window admitted the viewer.
    frames: Option<mpsc::Receiver<Update>>,
    /// The first image of a new size.
    waiting: Option<Frame>,
    _end: End,
}

/// Limits the time of the connection as soon as the permission ends or this is dropped. The server
/// may not notice either of them while it waits for a client that does not read.
struct End {
    connection: Arc<Connection>,
    watcher: JoinHandle<()>,
}

impl End {
    fn follow(mut permission: Permission, connection: Arc<Connection>) -> Self {
        let watcher = tokio::spawn({
            let connection = Arc::clone(&connection);
            async move {
                permission.ended().await;
                connection.end();
            }
        });
        Self {
            connection,
            watcher,
        }
    }
}

impl Drop for End {
    fn drop(&mut self) {
        self.watcher.abort();
        self.connection.end();
    }
}

/// Holds the session between the last image of the old size and the first of the new one.
#[derive(Clone, Default)]
struct Resized(Arc<Mutex<Option<Live>>>);

impl Resized {
    fn put(&self, live: Live) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(live);
    }

    fn take(&self) -> Option<Live> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).take()
    }

    fn size(&self) -> Option<Size> {
        let live = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        live.as_ref()?.waiting_size()
    }
}

struct Updates<C> {
    /// Exists until the session ends or changes its size.
    live: Option<Live>,
    capture: C,
    disconnect: Option<ErrorInfoDisconnectHandle>,
    resized: Resized,
}

impl Live {
    fn waiting_size(&self) -> Option<Size> {
        let frame = self.waiting.as_ref()?;
        checked_size((frame.width, frame.height))
    }

    /// Returns the next update, or `None` when the viewer must leave. Cancel safe.
    async fn next<C>(&mut self, capture: &C) -> Option<Update>
    where
        C: Fn(Size) -> mpsc::Receiver<Update>,
    {
        if self.permission.is_valid()
            && let Some(frame) = self.waiting.take()
        {
            return Some(Update::Image(frame));
        }
        let frames = match &mut self.frames {
            Some(frames) => frames,
            None => {
                if !self.permission.granted().await {
                    return None;
                }
                self.frames.insert(capture(self.size))
            }
        };
        tokio::select! {
            // First, so that an update already waiting is not sent after the user stopped.
            biased;
            () = self.permission.ended() => None,
            update = frames.recv() => update,
        }
    }
}

#[async_trait::async_trait]
impl<C> RdpServerDisplayUpdates for Updates<C>
where
    C: Fn(Size) -> mpsc::Receiver<Update> + Send + Sync,
{
    /// The server drops this future whenever something else happens, then calls again.
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        if let Some(live) = &mut self.live {
            let frame = match live.next(&self.capture).await {
                Some(Update::Pointer(pointer)) => return Ok(Some(pointer_update(pointer))),
                Some(Update::Image(frame)) => Some(frame),
                None => None,
            };
            let size = live.size;
            let new_size = frame
                .as_ref()
                .and_then(|frame| checked_size((frame.width, frame.height)))
                .filter(|new_size| *new_size != size);
            if let Some((width, height)) = new_size
                && let Some(mut live) = self.live.take()
            {
                live.waiting = frame;
                self.resized.put(live);
                // The server now negotiates the size with the client and calls `updates` again.
                return Ok(Some(DisplayUpdate::Resize(DesktopSize {
                    width: width.get(),
                    height: height.get(),
                })));
            }
            if let Some(image) = frame.and_then(|frame| bitmap(frame, size)) {
                return Ok(Some(image));
            }
            // Stops the capture and releases held keys.
            self.live = None;
            // Without a reason, a client may take the end for a network fault and reconnect by
            // itself right after the user stopped it.
            let reason =
                ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::RpcInitiatedDisconnect);
            let told = self
                .disconnect
                .as_ref()
                .is_some_and(|handle| handle.disconnect(reason).is_ok());
            if !told {
                return Ok(None);
            }
        }
        // The server is about to handle the disconnect. Returning now would overtake it.
        std::future::pending().await
    }
}

/// Always uses the first place of the client's cache, because shapes are small.
fn pointer_update(pointer: Pointer) -> DisplayUpdate {
    let Pointer::Shape(shape) = pointer else {
        return DisplayUpdate::HidePointer;
    };
    let (hot_x, hot_y) = shape.hot;
    match shape.pixels {
        Pixels::Alpha(data) => DisplayUpdate::RGBAPointer(RGBAPointer {
            cache_index: 0,
            width: shape.width,
            height: shape.height,
            hot_x,
            hot_y,
            data,
        }),
        Pixels::Masked { mask, color } => DisplayUpdate::ColorPointer(ColorPointer {
            cache_index: 0,
            width: shape.width,
            height: shape.height,
            hot_x,
            hot_y,
            and_mask: mask,
            xor_mask: color,
        }),
    }
}

/// Converts an image, or returns `None` if it does not have the announced size.
fn bitmap(frame: Frame, (width, height): Size) -> Option<DisplayUpdate> {
    let stride = NonZeroUsize::from(width).checked_mul(NonZeroUsize::new(BYTES_PER_PIXEL)?)?;
    let length = stride.get().checked_mul(usize::from(height.get()))?;
    if checked_size((frame.width, frame.height)) != Some((width, height))
        || frame.pixels.len() != length
    {
        return None;
    }
    Some(DisplayUpdate::Bitmap(BitmapUpdate {
        x: 0,
        y: 0,
        width,
        height,
        format: PixelFormat::BgrX32,
        data: frame.pixels.into(),
        stride,
    }))
}

#[cfg(test)]
#[path = "../tests/support/client.rs"]
mod client;
#[cfg(test)]
mod tests;
