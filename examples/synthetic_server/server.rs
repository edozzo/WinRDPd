//! Loopback RDP server that requires NLA.

use std::error::Error;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use ironrdp_pdu::rdp::capability_sets::BitmapCodecs;
use ironrdp_server::{
    ConnectionHandler, ConnectionPolicy, CredentialValidator, Credentials, CredsspBackend,
    PostConnectionAction, RdpServer, ServerError,
};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::crypto::aws_lc_rs::default_provider;
use tokio_rustls::rustls::pki_types::PrivatePkcs8KeyDer;

use crate::display::SyntheticDisplay;

pub const USERNAME: &str = "winrdpd-lab";
pub const NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg_attr(not(test), expect(dead_code, reason = "tests observe these fields"))]
pub struct SyntheticServer {
    pub rdp: RdpServer,
    /// Raw subject public key of the TLS certificate, which tests pin.
    pub public_key: Vec<u8>,
    pub streams_opened: Arc<AtomicUsize>,
}

pub enum Authentication {
    /// Accepts [`USERNAME`] with this password. Involves no Windows account.
    Disposable(String),
    /// Lets Windows authenticate the client, then asks the validator to authorize it.
    Windows(Arc<dyn CredentialValidator>),
}

/// Builds a server with a new in-memory TLS identity.
///
/// The address is always loopback: this experiment must not be reachable from a network.
pub fn build(
    port: u16,
    authentication: Authentication,
    negotiation_timeout: Duration,
) -> Result<SyntheticServer, Box<dyn Error>> {
    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(["localhost".to_owned()])?;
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

    let streams_opened = Arc::new(AtomicUsize::new(0));
    let mut rdp = RdpServer::builder()
        .with_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .with_hybrid(TlsAcceptor::from(Arc::new(tls)), public_key.clone())
        .with_no_input()
        .with_display_handler(SyntheticDisplay {
            streams_opened: Arc::clone(&streams_opened),
        })
        // Without optional codecs, updates use the baseline lossless bitmap encoding.
        .with_bitmap_codecs(BitmapCodecs::default())
        // The upstream default lets a second authenticated client evict the first.
        .with_connection_policy(ConnectionPolicy::Reject)
        .with_negotiation_timeout(negotiation_timeout)
        .with_connection_handler(Some(Box::new(OutcomeReport)))
        .build();
    match authentication {
        Authentication::Disposable(password) => rdp.set_credentials(Some(Credentials {
            username: USERNAME.to_owned(),
            password,
            domain: None,
        })),
        Authentication::Windows(validator) => {
            rdp.set_credssp_backend(CredsspBackend::Windows);
            rdp.set_credential_validator(Some(validator));
        }
    }

    Ok(SyntheticServer {
        rdp,
        public_key,
        streams_opened,
    })
}

/// Prints connection outcomes for the operator. Credentials never reach these callbacks.
struct OutcomeReport;

impl ConnectionHandler for OutcomeReport {
    fn on_authenticated(&mut self, success: bool, reason: Option<&str>) {
        println!("nla: success={success} reason={reason:?}");
    }

    fn on_disconnected(
        &mut self,
        peer: SocketAddr,
        duration: Duration,
        error: Option<&ServerError>,
    ) -> PostConnectionAction {
        println!("closed: peer={peer} duration={duration:.1?} error={error:?}");
        PostConnectionAction::Continue
    }
}

/// Returns a random password that lives only as long as the process.
pub fn disposable_password() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}
