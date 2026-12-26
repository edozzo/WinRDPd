//! End-to-end tests over loopback TCP with the IronRDP client.
//!
//! Client and server share protocol crates, so these tests do not replace checks with
//! independent clients such as mstsc and FreeRDP.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ironrdp_connector::{
    ClientConnector, Config, ConnectionOutcome, ConnectionResult, ConnectorErrorKind,
    ConnectorResult, Credentials, DesktopSize,
};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType, RdpVersion};
use ironrdp_pdu::nego::FailureCode;
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use ironrdp_tokio::{FramedWrite as _, TokioFramed};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::display::{BIT_WIDTH, COUNTER_BITS, COUNTER_TOP, HEIGHT, WIDTH};
use crate::server::{self, Authentication, NEGOTIATION_TIMEOUT, USERNAME};
use crate::windows_auth::{Sid, SingleAccountPolicy};

const TEST_TIMEOUT: Duration = Duration::from_secs(30);
const RECONNECTS: usize = 10;

struct Lab {
    address: SocketAddr,
    password: String,
    public_key: Vec<u8>,
    streams_opened: Arc<std::sync::atomic::AtomicUsize>,
}

/// Runs `scenario` against a new server, and fails if either side stalls.
async fn with_server(negotiation_timeout: Duration, scenario: impl AsyncFnOnce(Lab)) {
    let password = server::disposable_password().unwrap();
    let authentication = Authentication::Disposable(password.clone());
    run_scenario(authentication, password, negotiation_timeout, scenario).await;
}

async fn run_scenario(
    authentication: Authentication,
    password: String,
    negotiation_timeout: Duration,
    scenario: impl AsyncFnOnce(Lab),
) {
    let mut server = server::build(0, authentication, negotiation_timeout).unwrap();
    let handle = server.rdp.handle().clone();
    let client = async {
        let address = handle.local_addr().await.unwrap().unwrap();
        scenario(Lab {
            address,
            password,
            public_key: server.public_key,
            streams_opened: server.streams_opened,
        })
        .await;
    };
    tokio::task::LocalSet::new()
        .run_until(timeout(TEST_TIMEOUT, async {
            tokio::select! {
                result = server.rdp.run() => panic!("server stopped early: {result:?}"),
                () = client => {}
            }
        }))
        .await
        .expect("scenario timed out");
}

struct Client {
    framed: TokioFramed<ironrdp_tls::TlsStream<TcpStream>>,
    stage: ActiveStage,
    image: DecodedImage,
}

impl Client {
    async fn connect(lab: &Lab, password: &str) -> ConnectorResult<Self> {
        Self::connect_as(lab, USERNAME, password).await
    }

    async fn connect_as(lab: &Lab, username: &str, password: &str) -> ConnectorResult<Self> {
        let tcp = TcpStream::connect(lab.address).await.unwrap();
        let mut connector = ClientConnector::new(
            client_config(username, password, true),
            tcp.local_addr().unwrap(),
        );
        let mut framed = TokioFramed::new(tcp);
        let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await?;

        let (tls, certificate) = ironrdp_tls::upgrade_with_certificate_validation(
            framed.into_inner_no_leftover(),
            "localhost",
            ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate,
        )
        .await
        .unwrap();
        let public_key = ironrdp_tls::extract_tls_server_public_key(&certificate)
            .unwrap()
            .to_vec();
        // The certificate is self-signed, so the client pins its key before logging in.
        assert_eq!(public_key, lab.public_key);

        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
        let mut framed = TokioFramed::new(tls);
        let result = ironrdp_tokio::connect_finalize(
            upgraded,
            connector,
            &mut framed,
            &mut ReqwestNetworkClient::new(),
            "localhost".into(),
            public_key,
            None,
        )
        .await
        .and_then(ConnectionOutcome::into_connected)?;

        let image = DecodedImage::new(
            PixelFormat::RgbA32,
            result.desktop_size.width,
            result.desktop_size.height,
        );
        Ok(Self {
            framed,
            stage: active_stage(result),
            image,
        })
    }

    /// Processes server output until the displayed counter differs from `previous`.
    async fn next_counter(&mut self, previous: u32) -> u32 {
        loop {
            let (action, payload) = self.framed.read_pdu().await.unwrap();
            let outputs = self
                .stage
                .process(&mut self.image, action, &payload, None)
                .unwrap();
            for output in outputs {
                match output {
                    ActiveStageOutput::ResponseFrame(frame) => {
                        self.framed.write_all(&frame).await.unwrap();
                    }
                    ActiveStageOutput::Terminate(reason) => panic!("session ended: {reason:?}"),
                    _ => {}
                }
            }
            let counter = self.displayed_counter();
            if counter != previous {
                return counter;
            }
        }
    }

    fn displayed_counter(&self) -> u32 {
        let row = (COUNTER_TOP + usize::from(HEIGHT.get())) / 2;
        (0..COUNTER_BITS).fold(0, |counter, bit| {
            let x = bit * BIT_WIDTH + BIT_WIDTH / 2;
            let offset = (row * usize::from(WIDTH.get()) + x) * 4;
            // The client may use a lower color depth, so white is only approximate.
            counter << 1 | u32::from(self.image.data()[offset] > 127)
        })
    }
}

/// Negotiates NLA and completes the TLS handshake, but sends no CredSSP message.
async fn connect_until_credssp(lab: &Lab, config: Config) -> ironrdp_tls::TlsStream<TcpStream> {
    let tcp = TcpStream::connect(lab.address).await.unwrap();
    let mut connector = ClientConnector::new(config, tcp.local_addr().unwrap());
    let mut framed = TokioFramed::new(tcp);
    ironrdp_tokio::connect_begin(&mut framed, &mut connector)
        .await
        .unwrap();
    ironrdp_tls::upgrade_with_certificate_validation(
        framed.into_inner_no_leftover(),
        "localhost",
        ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate,
    )
    .await
    .unwrap()
    .0
}

fn active_stage(result: ConnectionResult) -> ActiveStage {
    ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build()
}

#[expect(deprecated, reason = "a Config literal must name every field")]
fn client_config(username: &str, password: &str, enable_credssp: bool) -> Config {
    Config {
        credentials: Credentials::UsernamePassword {
            username: username.to_owned(),
            password: password.to_owned(),
        },
        domain: None,
        enable_tls: !enable_credssp,
        enable_credssp,
        enable_standard_rdp_security: false,
        desktop_size: DesktopSize {
            width: WIDTH.get(),
            height: HEIGHT.get(),
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        client_build: 0,
        client_name: "winrdpd-test".to_owned(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: MajorPlatformType::WINDOWS,
        hardware_id: None,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        enable_audio_capture: false,
        redirect_multiple_audio_devices: false,
        audio_playback_mode: None,
        license_cache: None,
        compression_type: None,
        enable_server_pointer: false,
        pointer_software_rendering: true,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: RdpVersion::V5_PLUS,
        performance_flags: Default::default(),
        timezone_info: Default::default(),
        dynamic_time_zone: None,
    }
}

#[tokio::test]
async fn authenticated_client_sees_the_counter_advance() {
    with_server(NEGOTIATION_TIMEOUT, async |lab| {
        let mut client = Client::connect(&lab, &lab.password).await.unwrap();
        let first = client.next_counter(0).await;
        let second = client.next_counter(first).await;
        let third = client.next_counter(second).await;
        assert!(first < second && second < third, "{first} {second} {third}");
    })
    .await;
}

#[tokio::test]
async fn wrong_password_never_reaches_the_display() {
    with_server(NEGOTIATION_TIMEOUT, async |lab| {
        assert!(Client::connect(&lab, "wrong").await.is_err());
        assert_eq!(lab.streams_opened.load(Ordering::Relaxed), 0);

        // The refusal must not stop the server.
        let mut client = Client::connect(&lab, &lab.password).await.unwrap();
        client.next_counter(0).await;
    })
    .await;
}

#[tokio::test]
async fn client_without_nla_is_refused() {
    with_server(NEGOTIATION_TIMEOUT, async |lab| {
        let tcp = TcpStream::connect(lab.address).await.unwrap();
        let config = client_config(USERNAME, &lab.password, false);
        let mut connector = ClientConnector::new(config, tcp.local_addr().unwrap());
        let mut framed = TokioFramed::new(tcp);
        let result = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await;
        let error = result.err().unwrap();
        let ConnectorErrorKind::Negotiation(failure) = error.kind() else {
            panic!("unexpected error: {error:?}");
        };
        assert_eq!(failure.code(), FailureCode::HYBRID_REQUIRED_BY_SERVER);
        assert_eq!(lab.streams_opened.load(Ordering::Relaxed), 0);
    })
    .await;
}

#[tokio::test]
async fn silent_client_is_dropped_at_the_negotiation_timeout() {
    with_server(Duration::from_millis(300), async |lab| {
        let mut silent = TcpStream::connect(lab.address).await.unwrap();
        // A reset and an orderly close both mean that the server let go.
        let read = silent.read(&mut [0; 1]).await;
        assert!(!matches!(read, Ok(1..)), "unexpected data: {read:?}");
    })
    .await;
}

#[tokio::test]
async fn malformed_negotiation_does_not_stop_the_server() {
    with_server(NEGOTIATION_TIMEOUT, async |lab| {
        for input in [
            &[0xff; 64][..],
            // TPKT headers that declare an impossible length, then a truncated request.
            &[3, 0, 0, 0],
            &[3, 0, 0xff, 0xff, 0xe0],
        ] {
            let mut stream = TcpStream::connect(lab.address).await.unwrap();
            stream.write_all(input).await.unwrap();
        }
        let mut client = Client::connect(&lab, &lab.password).await.unwrap();
        client.next_counter(0).await;
    })
    .await;
}

/// A client must wait for the negotiation response before it starts TLS. Upstream only
/// checks this with a debug assertion, which let one stray byte stop a debug build.
#[tokio::test]
async fn data_sent_before_the_negotiation_response_does_not_stop_the_server() {
    with_server(NEGOTIATION_TIMEOUT, async |lab| {
        // An X.224 connection request for HYBRID and HYBRID_EX, then a stray byte.
        let request = [
            3, 0, 0, 19, 14, 0xe0, 0, 0, 0, 0, 0, 1, 0, 8, 0, 10, 0, 0, 0, b'A',
        ];
        let mut stream = TcpStream::connect(lab.address).await.unwrap();
        stream.write_all(&request).await.unwrap();
        // The response proves that the server read the request.
        stream.read_u8().await.unwrap();
        drop(stream);

        let mut client = Client::connect(&lab, &lab.password).await.unwrap();
        client.next_counter(0).await;
    })
    .await;
}

/// The SPNEGO parser panics on this token. Upstream catches the panic, which only works
/// while panics unwind.
#[tokio::test]
async fn malformed_spnego_token_does_not_stop_the_server() {
    with_server(NEGOTIATION_TIMEOUT, async |lab| {
        let config = client_config(USERNAME, &lab.password, true);
        let mut tls = connect_until_credssp(&lab, config).await;
        // A version 6 TSRequest whose only token is an empty GSS-API initial token.
        let request = [
            0x30, 17, 0xa0, 3, 2, 1, 6, 0xa1, 10, 0x30, 8, 0x30, 6, 0xa0, 4, 4, 2, 0x60, 0,
        ];
        tls.write_all(&request).await.unwrap();
        tls.flush().await.unwrap();
        // Whether the server answers or hangs up does not matter, only that it is done.
        let _ = tls.read_to_end(&mut Vec::new()).await;
        assert_eq!(lab.streams_opened.load(Ordering::Relaxed), 0);

        let mut client = Client::connect(&lab, &lab.password).await.unwrap();
        client.next_counter(0).await;
    })
    .await;
}

#[tokio::test]
async fn second_client_cannot_evict_the_first() {
    with_server(NEGOTIATION_TIMEOUT, async |lab| {
        let mut first = Client::connect(&lab, &lab.password).await.unwrap();
        let counter = first.next_counter(0).await;

        let mut second = TcpStream::connect(lab.address).await.unwrap();
        let read = second.read(&mut [0; 1]).await;
        assert!(!matches!(read, Ok(1..)), "unexpected data: {read:?}");

        first.next_counter(counter).await;
        assert_eq!(lab.streams_opened.load(Ordering::Relaxed), 1);
    })
    .await;
}

#[tokio::test]
async fn server_survives_repeated_abrupt_disconnects() {
    with_server(NEGOTIATION_TIMEOUT, async |lab| {
        for _ in 0..RECONNECTS {
            // The previous session may still be ending, and Reject refuses overlap.
            let mut client = loop {
                match timeout(Duration::from_secs(5), Client::connect(&lab, &lab.password)).await {
                    Ok(Ok(client)) => break client,
                    _ => tokio::time::sleep(Duration::from_millis(50)).await,
                }
            };
            client.next_counter(0).await;
        }
        assert_eq!(lab.streams_opened.load(Ordering::Relaxed), RECONNECTS);
    })
    .await;
}

/// Tests with real Windows accounts.
///
/// They need two unprivileged local accounts, passed through `WINRDPD_LAB_USER_A`,
/// `WINRDPD_LAB_PASSWORD_A`, `WINRDPD_LAB_USER_B` and `WINRDPD_LAB_PASSWORD_B`.
/// Run them with `cargo test --example synthetic_server -- --ignored`.
mod windows_accounts {
    use std::sync::Mutex;

    use ironrdp_connector::sspi::credssp::{CredSspMode, TsRequest, write_ts_credentials};
    use ironrdp_connector::sspi::ntlm::NtlmConfig;
    use ironrdp_connector::sspi::{
        AuthIdentity, BufferType, ClientRequestFlags, CredentialUse, CredentialsBuffers,
        DataRepresentation, EncryptionFlags, Ntlm, SecurityBuffer, SecurityBufferRef, Sspi as _,
        SspiImpl as _, Username,
    };
    use ironrdp_server::{
        CredentialDecision, CredentialValidationError, CredentialValidator,
        Credentials as ServerCredentials,
    };
    use sha2::{Digest as _, Sha256};

    use super::*;

    const EARLY_AUTH_SUCCESS: u32 = 0;
    const EARLY_AUTH_DENIED: u32 = 5;

    struct Account {
        username: String,
        password: String,
    }

    impl Account {
        fn from_env(suffix: char) -> Self {
            let read = |name: &str| {
                let name = format!("WINRDPD_LAB_{name}_{suffix}");
                std::env::var(&name).unwrap_or_else(|_| panic!("{name} is not set"))
            };
            Self {
                username: read("USER"),
                password: read("PASSWORD"),
            }
        }

        fn sid(&self) -> Sid {
            Sid::of_verified_account(&ServerCredentials {
                username: self.username.clone(),
                password: self.password.clone(),
                domain: None,
            })
            .unwrap()
        }
    }

    async fn with_policy(validator: Arc<dyn CredentialValidator>, scenario: impl AsyncFnOnce(Lab)) {
        let authentication = Authentication::Windows(validator);
        run_scenario(authentication, String::new(), NEGOTIATION_TIMEOUT, scenario).await;
    }

    #[tokio::test]
    #[ignore = "needs two local Windows accounts"]
    async fn only_the_allowed_account_reaches_the_display() {
        let (allowed, other) = (Account::from_env('A'), Account::from_env('B'));
        let policy = SingleAccountPolicy {
            allowed: allowed.sid(),
        };
        with_policy(Arc::new(policy), async |lab| {
            for (username, password) in [
                (&other.username, &other.password),
                (&allowed.username, &other.password),
            ] {
                assert!(Client::connect_as(&lab, username, password).await.is_err());
            }
            assert_eq!(lab.streams_opened.load(Ordering::Relaxed), 0);

            let mut client = Client::connect_as(&lab, &allowed.username, &allowed.password)
                .await
                .unwrap();
            client.next_counter(0).await;
        })
        .await;
    }

    /// Accepts everyone and records the name that the server believes.
    #[derive(Default)]
    struct TrustingPolicy(Mutex<Option<String>>);

    #[async_trait::async_trait]
    impl CredentialValidator for TrustingPolicy {
        async fn validate(
            &self,
            credentials: &ServerCredentials,
        ) -> Result<CredentialDecision, CredentialValidationError> {
            *self.0.lock().unwrap() = Some(credentials.username.clone());
            Ok(CredentialDecision::Accept)
        }
    }

    /// Documents the upstream behavior that makes `SingleAccountPolicy` verify passwords.
    /// If this fails after an upgrade, upstream may have started to bind the identity.
    #[tokio::test]
    #[ignore = "needs two local Windows accounts"]
    async fn upstream_reports_the_claimed_name_instead_of_the_authenticated_one() {
        let (attacker, victim) = (Account::from_env('B'), Account::from_env('A'));
        let policy = Arc::new(TrustingPolicy::default());
        with_policy(policy.clone(), async |lab| {
            let verdict = log_in_with_forged_name(&lab, &attacker, &victim.username).await;
            assert_eq!(verdict, EARLY_AUTH_SUCCESS);
        })
        .await;
        assert_eq!(*policy.0.lock().unwrap(), Some(victim.username));
    }

    #[tokio::test]
    #[ignore = "needs two local Windows accounts"]
    async fn forged_name_is_refused() {
        let (attacker, victim) = (Account::from_env('B'), Account::from_env('A'));
        let policy = SingleAccountPolicy {
            allowed: victim.sid(),
        };
        with_policy(Arc::new(policy), async |lab| {
            let verdict = log_in_with_forged_name(&lab, &attacker, &victim.username).await;
            assert_eq!(verdict, EARLY_AUTH_DENIED);
            assert_eq!(lab.streams_opened.load(Ordering::Relaxed), 0);
        })
        .await;
    }

    /// Authenticates as `attacker`, delegates `claimed` with a wrong password, and returns
    /// the server's Early User Authorization Result ([MS-RDPBCGR] 5.4.2.2).
    async fn log_in_with_forged_name(lab: &Lab, attacker: &Account, claimed: &str) -> u32 {
        let config = client_config(&attacker.username, &attacker.password, true);
        let mut tls = connect_until_credssp(lab, config).await;

        let identity = |username: &str, password: &str| AuthIdentity {
            username: Username::new(username, None).unwrap(),
            password: password.to_owned().into(),
        };
        let mut ntlm = Ntlm::with_config(NtlmConfig::new("winrdpd-test".to_owned()));
        let mut handle = ntlm
            .acquire_credentials_handle()
            .with_credential_use(CredentialUse::Outbound)
            .with_auth_data(&identity(&attacker.username, &attacker.password))
            .execute(&mut ntlm)
            .unwrap()
            .credentials_handle;

        let mut request = TsRequest {
            nego_tokens: Some(ntlm_step(&mut ntlm, &mut handle, Vec::new())),
            ..TsRequest::default()
        };
        send(&mut tls, &request).await;
        let challenge = receive(&mut tls).await.nego_tokens.unwrap();

        let nonce = [7; 32];
        let binding = Sha256::new()
            .chain_update(b"CredSSP Client-To-Server Binding Hash\0")
            .chain_update(nonce)
            .chain_update(&lab.public_key)
            .finalize();
        request.nego_tokens = Some(ntlm_step(&mut ntlm, &mut handle, challenge));
        request.pub_key_auth = Some(seal(&mut ntlm, &binding));
        request.client_nonce = Some(nonce);
        send(&mut tls, &request).await;
        assert!(receive(&mut tls).await.pub_key_auth.is_some());

        let forged = CredentialsBuffers::AuthIdentity(identity(claimed, "wrong password").into());
        let forged = write_ts_credentials(&forged, CredSspMode::WithCredentials).unwrap();
        let request = TsRequest {
            auth_info: Some(seal(&mut ntlm, &forged)),
            ..TsRequest::default()
        };
        send(&mut tls, &request).await;
        tls.read_u32_le().await.unwrap()
    }

    type NtlmCredentials = <Ntlm as ironrdp_connector::sspi::SspiImpl>::CredentialsHandle;

    fn ntlm_step(ntlm: &mut Ntlm, handle: &mut NtlmCredentials, input: Vec<u8>) -> Vec<u8> {
        let mut input = [SecurityBuffer::new(input, BufferType::Token)];
        let mut output = vec![SecurityBuffer::new(Vec::new(), BufferType::Token)];
        let mut builder = ntlm
            .initialize_security_context()
            .with_credentials_handle(handle)
            .with_context_requirements(
                ClientRequestFlags::USE_SESSION_KEY
                    | ClientRequestFlags::INTEGRITY
                    | ClientRequestFlags::CONFIDENTIALITY,
            )
            .with_target_data_representation(DataRepresentation::Native)
            .with_input(&mut input)
            .with_output(&mut output);
        ntlm.initialize_security_context_impl(&mut builder)
            .unwrap()
            .resolve_to_result()
            .unwrap();
        output.remove(0).buffer
    }

    fn seal(ntlm: &mut Ntlm, plaintext: &[u8]) -> Vec<u8> {
        let mut signature = [0; 16];
        let mut data = plaintext.to_vec();
        let mut buffers = [
            SecurityBufferRef::token_buf(&mut signature),
            SecurityBufferRef::data_buf(&mut data),
        ];
        ntlm.encrypt_message(EncryptionFlags::empty(), &mut buffers)
            .unwrap();
        [&signature[..], &data].concat()
    }

    async fn send(tls: &mut ironrdp_tls::TlsStream<TcpStream>, request: &TsRequest) {
        let mut bytes = Vec::new();
        request.encode_ts_request(&mut bytes).unwrap();
        tls.write_all(&bytes).await.unwrap();
        tls.flush().await.unwrap();
    }

    async fn receive(tls: &mut ironrdp_tls::TlsStream<TcpStream>) -> TsRequest {
        let mut bytes = Vec::new();
        loop {
            bytes.push(tls.read_u8().await.unwrap());
            if let Ok(length) = TsRequest::read_length(bytes.as_slice()) {
                bytes.resize(length, 0);
                break;
            }
        }
        // `read_length` succeeds on the DER header, whose size is what has been read so far.
        let header = der_header_length(&bytes);
        tls.read_exact(&mut bytes[header..]).await.unwrap();
        TsRequest::from_buffer(&bytes).unwrap()
    }

    fn der_header_length(bytes: &[u8]) -> usize {
        match bytes[1] {
            short if short < 0x80 => 2,
            long => 2 + usize::from(long & 0x7f),
        }
    }
}
