//! IronRDP client for tests over loopback. Shared by the server and the synthetic example.

use std::net::SocketAddr;

use ironrdp_connector::connection_activation::{
    ConnectionActivationSequence, ConnectionActivationState,
};
use ironrdp_connector::{
    ClientConnector, Config, ConnectionOutcome, ConnectionResult, ConnectorResult, Credentials,
    DesktopSize,
};
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType, RdpVersion};
use ironrdp_pdu::ironrdp_core::WriteBuf;
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use ironrdp_tokio::{FramedWrite as _, TokioFramed, single_sequence_step};
use tokio::net::TcpStream;

pub struct Client {
    pub framed: TokioFramed<ironrdp_tls::TlsStream<TcpStream>>,
    stage: ActiveStage,
    pub image: DecodedImage,
    /// The last shape of the pointer.
    #[allow(dead_code, reason = "not every test looks at it")]
    pub pointer: Option<std::sync::Arc<DecodedPointer>>,
    /// Repeats the part of the connection sequence that a change of size needs.
    activation: (Config, u16, u16),
}

impl Client {
    pub async fn log_in(
        address: SocketAddr,
        server_key: &[u8],
        username: &str,
        password: &str,
        size: DesktopSize,
    ) -> ConnectorResult<Self> {
        let tcp = TcpStream::connect(address).await.unwrap();
        let config = config(username, password, true, size);
        let mut connector = ClientConnector::new(config.clone(), tcp.local_addr().unwrap())
            .with_static_channel(
                DrdynvcClient::new()
                    .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new()))),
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
        assert_eq!(public_key, server_key);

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
        let activation = (config, result.io_channel_id, result.user_channel_id);
        Ok(Self {
            activation,
            framed,
            stage: active_stage(result),
            image,
            pointer: None,
        })
    }

    /// Processes the next server PDU into the image. The error tells how the session ended.
    pub async fn read(&mut self) -> Result<(), String> {
        let (action, payload) = self
            .framed
            .read_pdu()
            .await
            .map_err(|error| error.to_string())?;
        let outputs = self
            .stage
            .process(&mut self.image, action, &payload, None)
            .unwrap();
        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => {
                    self.framed
                        .write_all(&frame)
                        .await
                        .map_err(|error| error.to_string())?;
                }
                ActiveStageOutput::DeactivateAll => self.reactivate().await?,
                ActiveStageOutput::PointerBitmap(pointer) => self.pointer = Some(pointer),
                ActiveStageOutput::Terminate(reason) => return Err(reason.to_string()),
                _ => {}
            }
        }
        Ok(())
    }

    /// Asks for a desktop of this size, as a resized window does. Returns false if the server is not
    /// ready yet.
    #[allow(dead_code, reason = "not every test changes the size")]
    pub async fn ask_for_size(&mut self, width: u32, height: u32) -> bool {
        let Some(request) = self.stage.encode_resize(width, height, None, None) else {
            return false;
        };
        self.framed.write_all(&request.unwrap()).await.unwrap();
        true
    }

    /// Follows a change of the desktop size.
    async fn reactivate(&mut self) -> Result<(), String> {
        let (config, io_channel_id, user_channel_id) = self.activation.clone();
        let mut sequence =
            ConnectionActivationSequence::new(config, io_channel_id, user_channel_id);
        let mut buffer = WriteBuf::new();
        loop {
            single_sequence_step(&mut self.framed, &mut sequence, &mut buffer)
                .await
                .map_err(|error| error.to_string())?;
            if let ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                static_channel_chunk_size,
                enable_server_pointer,
                pointer_software_rendering,
                ..
            } = sequence.connection_activation_state()
            {
                assert!(self.stage.reactivate(
                    io_channel_id,
                    user_channel_id,
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                ));
                self.image =
                    DecodedImage::new(PixelFormat::RgbA32, desktop_size.width, desktop_size.height);
                return Ok(());
            }
        }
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
pub fn config(
    username: &str,
    password: &str,
    enable_credssp: bool,
    desktop_size: DesktopSize,
) -> Config {
    Config {
        credentials: Credentials::UsernamePassword {
            username: username.to_owned(),
            password: password.to_owned(),
        },
        domain: None,
        enable_tls: !enable_credssp,
        enable_credssp,
        enable_standard_rdp_security: false,
        desktop_size,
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
        enable_server_pointer: true,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: false,
        rdp_version: RdpVersion::V5_PLUS,
        performance_flags: Default::default(),
        timezone_info: Default::default(),
        dynamic_time_zone: None,
    }
}
