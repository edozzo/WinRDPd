//! Runs the IronRDP server on bytes held in memory, without sockets or TLS.
//!
//! TLS is skipped because fuzzed bytes would not get past it. Whoever completes the
//! handshake controls the bytes inside it, so nothing is lost.

use std::cell::RefCell;
use std::panic::{AssertUnwindSafe, catch_unwind, set_hook};
use std::sync::{Arc, LazyLock};

use ironrdp_server::{
    ConnectionPolicy, Credentials, DesktopSize, DisplayContext, DisplayUpdate, RdpServer,
    RdpServerDisplay, RdpServerDisplayUpdates, ServerResult, TransportTls,
};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite};
use tokio::runtime::Runtime;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

pub const USERNAME: &str = "winrdpd-fuzz";
/// Not a secret: it protects a server that no one can reach.
pub const PASSWORD: &str = "fuzz";
pub const DESKTOP_SIZE: DesktopSize = DesktopSize {
    width: 64,
    height: 64,
};

#[derive(Clone, Copy, Debug)]
pub enum Stage {
    /// NLA is required, as in the real server.
    PreAuth,
    /// NLA is replaced by plain TLS. CredSSP answers a random challenge, so recorded or
    /// mutated bytes could never complete it and reach the code behind it.
    PostAuth,
}

struct TlsIdentity {
    acceptor: TlsAcceptor,
    public_key: Vec<u8>,
}

static TLS: LazyLock<TlsIdentity> = LazyLock::new(|| {
    let CertifiedKey { cert, signing_key } =
        generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let config = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
        )
        .unwrap();
    TlsIdentity {
        acceptor: TlsAcceptor::from(Arc::new(config)),
        public_key: signing_key.public_key_raw().to_vec(),
    }
});

pub fn public_key() -> Vec<u8> {
    TLS.public_key.clone()
}

/// A desktop that never changes, so runs depend on the input alone.
struct StillDisplay;

#[async_trait::async_trait]
impl RdpServerDisplay for StillDisplay {
    async fn size(&mut self) -> DesktopSize {
        DESKTOP_SIZE
    }

    async fn updates(
        &mut self,
        _context: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(StillDisplay))
    }

    async fn offers_display_control(&mut self) -> bool {
        false
    }
}

#[async_trait::async_trait]
impl RdpServerDisplayUpdates for StillDisplay {
    async fn next_update(&mut self) -> ServerResult<Option<DisplayUpdate>> {
        std::future::pending().await
    }
}

fn server(stage: Stage) -> RdpServer {
    let builder = RdpServer::builder().with_addr(([127, 0, 0, 1], 0));
    let builder = match stage {
        Stage::PreAuth => builder.with_hybrid(TLS.acceptor.clone(), public_key()),
        Stage::PostAuth => builder.with_tls(TLS.acceptor.clone()),
    };
    let mut server = builder
        .with_no_input()
        .with_display_handler(StillDisplay)
        .with_bitmap_codecs(Default::default())
        .with_connection_policy(ConnectionPolicy::Reject)
        .build();
    if matches!(stage, Stage::PreAuth) {
        server.set_credentials(Some(Credentials {
            username: USERNAME.to_owned(),
            password: PASSWORD.to_owned(),
            domain: None,
        }));
    }
    server
}

/// Serves one connection over a stream that needs no TLS handshake.
pub async fn run<S>(stage: Stage, stream: S) -> ServerResult<()>
where
    S: AsyncRead + AsyncWrite + Send + Sync + Unpin,
{
    let mut server = server(stage);
    tokio::task::LocalSet::new()
        .run_until(server.run_connection_with(stream, TransportTls::AlreadyDone))
        .await
}

unsafe extern "C" {
    /// The C function raises a signal, which lets libFuzzer save the input. On Windows the
    /// Rust equivalent ends the process without one.
    safe fn abort() -> !;
}

thread_local! {
    static LAST_PANIC: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Lets the fuzzer continue after a panic that the server itself catches.
///
/// `ironrdp-acceptor` wraps CredSSP in `catch_unwind` because the parsers below it panic on
/// malformed tokens. The hook that libFuzzer installs would stop at each of those.
pub fn ignore_caught_panics() {
    set_hook(Box::new(|info| LAST_PANIC.set(info.to_string())));
}

/// Serves `input` as everything the client sends before it disconnects.
pub fn serve(stage: Stage, input: &[u8]) {
    thread_local! {
        // Paused time turns every timeout into an immediate one instead of a wait.
        static RUNTIME: Runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
    }
    // Real clients wait for the negotiation response, so the first PDU arrives alone. Data
    // that follows it at once trips a debug assertion upstream, which hides everything else.
    let first_pdu = match input {
        [3, _, high, low, ..] => usize::from(u16::from_be_bytes([*high, *low])).min(input.len()),
        _ => input.len(),
    };
    let (first, rest) = input.split_at(first_pdu);
    let stream = tokio::io::join(first.chain(rest), tokio::io::sink());
    // Errors are the expected outcome. Only panics, hangs and excessive memory matter.
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        RUNTIME.with(|runtime| runtime.block_on(run(stage, stream)))
    }));
    if outcome.is_err() {
        eprintln!("the server did not catch: {}", LAST_PANIC.take());
        abort();
    }
}
