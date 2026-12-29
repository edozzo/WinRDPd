//! Records what the IronRDP client sends, to give the fuzzer valid starting points.
//!
//! Usage: `cargo run --example record_seeds`, from the `fuzz` directory.

use std::error::Error;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use ironrdp_connector::{ClientConnector, Config, ConnectionOutcome, Credentials, DesktopSize};
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType, RdpVersion};
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_tokio::TokioFramed;
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use winrdpd_fuzz::{DESKTOP_SIZE, PASSWORD, Stage, USERNAME, public_key, run};

/// Keeps a copy of everything written to the inner stream.
struct Recorder {
    inner: DuplexStream,
    written: Arc<Mutex<Vec<u8>>>,
}

impl AsyncRead for Recorder {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(context, buffer)
    }
}

impl AsyncWrite for Recorder {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(context, bytes);
        if let Poll::Ready(Ok(length)) = result {
            self.written.lock().unwrap().extend(&bytes[..length]);
        }
        result
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    for (stage, name) in [(Stage::PreAuth, "pre_auth"), (Stage::PostAuth, "post_auth")] {
        let bytes = record(stage)?;
        let directory = format!("{}/seeds/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::create_dir_all(&directory)?;
        std::fs::write(format!("{directory}/ironrdp_client"), &bytes)?;
        println!("{name}: {} bytes", bytes.len());
    }
    Ok(())
}

/// Everything that the client sends in one connection.
#[tokio::main(flavor = "current_thread")]
async fn record(stage: Stage) -> Result<Vec<u8>, Box<dyn Error>> {
    let (client, server) = tokio::io::duplex(64 * 1024);
    let written = Arc::new(Mutex::new(Vec::new()));
    let recorder = Recorder {
        inner: client,
        written: Arc::clone(&written),
    };
    let (_, connected) = tokio::join!(run(stage, server), connect(stage, recorder));
    connected?;
    Ok(std::mem::take(&mut *written.lock().unwrap()))
}

/// Connects, then disconnects as soon as the session is active.
async fn connect(stage: Stage, stream: Recorder) -> Result<(), Box<dyn Error>> {
    let config = client_config(matches!(stage, Stage::PreAuth));
    let mut connector = ClientConnector::new(config, ([127, 0, 0, 1], 0).into());
    let mut framed = TokioFramed::new(stream);
    let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await?;
    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
    ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut ReqwestNetworkClient::new(),
        "localhost".into(),
        public_key(),
        None,
    )
    .await
    .and_then(ConnectionOutcome::into_connected)?;
    Ok(())
}

#[expect(deprecated, reason = "a Config literal must name every field")]
fn client_config(enable_credssp: bool) -> Config {
    Config {
        credentials: Credentials::UsernamePassword {
            username: USERNAME.to_owned(),
            password: PASSWORD.to_owned(),
        },
        domain: None,
        enable_tls: !enable_credssp,
        enable_credssp,
        enable_standard_rdp_security: false,
        desktop_size: DesktopSize {
            width: DESKTOP_SIZE.width,
            height: DESKTOP_SIZE.height,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        client_build: 0,
        client_name: "winrdpd-fuzz".to_owned(),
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
