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
use crate::server::{self, NEGOTIATION_TIMEOUT, USERNAME};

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
    let mut server = server::build(0, &password, negotiation_timeout).unwrap();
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
        let tcp = TcpStream::connect(lab.address).await.unwrap();
        let mut connector =
            ClientConnector::new(client_config(password, true), tcp.local_addr().unwrap());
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
fn client_config(password: &str, enable_credssp: bool) -> Config {
    Config {
        credentials: Credentials::UsernamePassword {
            username: USERNAME.to_owned(),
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
        let config = client_config(&lab.password, false);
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
