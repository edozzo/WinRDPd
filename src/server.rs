//! RDP server that requires NLA and sends the desktop until the local user stops it.

use std::error::Error;
use std::net::SocketAddr;
use std::num::{NonZeroU16, NonZeroUsize};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ironrdp_pdu::rdp::capability_sets::BitmapCodecs;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_server::{
    BitmapUpdate, ConnectionHandler, ConnectionPolicy, Credentials, DEFAULT_REDRAW_INTERVAL,
    DesktopSize, DisplayContext, DisplayUpdate, ErrorInfoDisconnectHandle, PixelFormat,
    PostConnectionAction, RdpServer, RdpServerDisplay, RdpServerDisplayUpdates, ServerError,
    ServerResult,
};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tokio::sync::{mpsc, watch};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

use crate::capture::{self, BYTES_PER_PIXEL, Frame};
use crate::input::{self, Control, Session};
use crate::viewing::{Permission, Request};

pub const USERNAME: &str = "winrdpd";
const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Serves until an error occurs. Every login sends a request, which the window answers.
pub fn run(
    address: SocketAddr,
    password: String,
    requests: std::sync::mpsc::Sender<Request>,
) -> Result<(), String> {
    let screen = Screen {
        size: || capture::display_size().map_err(|error| error.to_string()),
        capture: capture::start,
    };
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|runtime| {
            let mut server = build(
                address,
                password,
                requests,
                screen,
                Control::new(input::send),
            )?;
            tokio::task::LocalSet::new().block_on(&runtime, server.rdp.run())?;
            Ok(())
        });
    // The error crosses a thread boundary, which the boxed type does not allow.
    result.map_err(|error: Box<dyn Error>| error.to_string())
}

/// Where the images come from. Tests replace it.
#[derive(Clone, Copy)]
struct Screen<S, C> {
    size: S,
    capture: C,
}

struct Server {
    rdp: RdpServer,
    /// Raw subject public key of the TLS certificate, which tests pin.
    #[cfg_attr(not(test), expect(dead_code, reason = "tests observe this field"))]
    public_key: Vec<u8>,
}

fn build<S, C>(
    address: SocketAddr,
    password: String,
    requests: std::sync::mpsc::Sender<Request>,
    screen: Screen<S, C>,
    control: Control,
) -> Result<Server, Box<dyn Error>>
where
    S: Fn() -> Result<(u32, u32), String> + Send + 'static,
    C: Fn() -> mpsc::Receiver<Frame> + Clone + Send + 'static,
{
    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(["winrdpd".to_owned()])?;
    let public_key = signing_key.public_key_raw().to_vec();

    // TlsIdentityCtx::make_acceptor is avoided because it honors SSLKEYLOGFILE, which
    // writes TLS session secrets to disk.
    let tls = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
        )?;

    let size = checked_size((screen.size)()?).ok_or("unsupported display size")?;
    let (peer, viewer) = watch::channel(None);
    // The handle exists only once the server that owns the display is built.
    let disconnect = Arc::new(OnceLock::new());
    let mut rdp = RdpServer::builder()
        .with_addr(address)
        .with_hybrid(TlsAcceptor::from(Arc::new(tls)), public_key.clone())
        .with_input_handler(control.clone())
        .with_display_handler(Display {
            screen,
            size,
            viewer,
            requests,
            control,
            disconnect: Arc::clone(&disconnect),
        })
        // Without optional codecs, updates use the baseline lossless bitmap encoding.
        .with_bitmap_codecs(BitmapCodecs::default())
        // The upstream default lets a second authenticated client evict the first.
        .with_connection_policy(ConnectionPolicy::Reject)
        .with_negotiation_timeout(NEGOTIATION_TIMEOUT)
        .with_connection_handler(Some(Box::new(Connections { peer })))
        .build();
    disconnect.get_or_init(|| rdp.error_info_disconnect_handle());
    // A client can ask for a full redraw as often as it likes.
    rdp.enable_redraw_pacing(DEFAULT_REDRAW_INTERVAL);
    rdp.set_credentials(Some(Credentials {
        username: USERNAME.to_owned(),
        password,
        domain: None,
    }));
    Ok(Server { rdp, public_key })
}

/// Remembers the current peer and prints outcomes. Credentials never reach these callbacks.
struct Connections {
    peer: watch::Sender<Option<SocketAddr>>,
}

impl ConnectionHandler for Connections {
    fn on_accept(&mut self, peer: SocketAddr) -> bool {
        self.peer.send_replace(Some(peer));
        true
    }

    fn on_authenticated(&mut self, success: bool, reason: Option<&str>) {
        let peer = *self.peer.borrow();
        println!("login: peer={peer:?} success={success} reason={reason:?}");
    }

    fn on_disconnected(
        &mut self,
        peer: SocketAddr,
        duration: Duration,
        error: Option<&ServerError>,
    ) -> PostConnectionAction {
        // Clients that close their window often end with a reset, so an error is not a fault.
        println!("closed: peer={peer} duration={duration:.1?} error={error:?}");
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
}

#[async_trait::async_trait]
impl<S, C> RdpServerDisplay for Display<S, C>
where
    S: Fn() -> Result<(u32, u32), String> + Send,
    C: Fn() -> mpsc::Receiver<Frame> + Clone + Send + 'static,
{
    async fn size(&mut self) -> DesktopSize {
        // On failure the old size stays. Images of another size end the session.
        if let Some(size) = (self.screen.size)().ok().and_then(checked_size) {
            self.size = size;
        }
        DesktopSize {
            width: self.size.0.get(),
            height: self.size.1.get(),
        }
    }

    /// Runs once for each client, after it authenticated.
    async fn updates(
        &mut self,
        _context: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        let (request, permission) = Request::new(*self.viewer.borrow());
        // Without a window nobody can answer. The dropped request then refuses the client.
        let _ = self.requests.send(request);
        Ok(Box::new(Updates {
            input: Some(self.control.begin(permission.clone(), self.size)),
            permission,
            size: self.size,
            capture: self.screen.capture.clone(),
            frames: None,
            disconnect: self.disconnect.get().cloned(),
            ended: false,
        }))
    }

    async fn offers_display_control(&mut self) -> bool {
        false
    }
}

struct Updates<C> {
    /// Input passes only while this exists.
    input: Option<Session>,
    permission: Permission,
    size: Size,
    capture: C,
    /// Exists only after the window admitted the viewer.
    frames: Option<mpsc::Receiver<Frame>>,
    disconnect: Option<ErrorInfoDisconnectHandle>,
    ended: bool,
}

impl<C> Updates<C>
where
    C: Fn() -> mpsc::Receiver<Frame> + Send,
{
    /// Returns the next image, or `None` when the viewer must leave. Cancel safe.
    async fn next_image(&mut self) -> Option<DisplayUpdate> {
        let frames = match &mut self.frames {
            Some(frames) => frames,
            None => {
                if !self.permission.granted().await {
                    return None;
                }
                self.frames.insert((self.capture)())
            }
        };
        let frame = tokio::select! {
            // First, so that an image already waiting is not sent after the user stopped.
            biased;
            () = self.permission.ended() => None,
            frame = frames.recv() => frame,
        };
        frame.and_then(|frame| bitmap(frame, self.size))
    }
}

#[async_trait::async_trait]
impl<C> RdpServerDisplayUpdates for Updates<C>
where
    C: Fn() -> mpsc::Receiver<Frame> + Send,
{
    /// The server drops this future whenever something else happens, then calls again.
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        if !self.ended {
            if let Some(image) = self.next_image().await {
                return Ok(Some(image));
            }
            self.ended = true;
            // Stops the capture and releases held keys.
            self.frames = None;
            self.input = None;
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
