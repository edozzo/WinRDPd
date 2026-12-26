//! IronRDP client for tests over loopback. Shared by the server and the synthetic example.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest,
    FileContentsResponse, FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId,
    OwnedFormatDataResponse,
};
use ironrdp_cliprdr::{CliprdrClient, CliprdrSvcMessages};
use ironrdp_connector::connection_activation::{
    ConnectionActivationSequence, ConnectionActivationState,
};
use ironrdp_connector::{
    ClientConnector, Config, ConnectionOutcome, ConnectionResult, ConnectorResult, Credentials,
    DesktopSize,
};
use ironrdp_core::impl_as_any;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_graphics::pointer::DecodedPointer;
use ironrdp_pdu::Action;
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType, RdpVersion};
use ironrdp_pdu::ironrdp_core::WriteBuf;
use ironrdp_pdu::rdp::capability_sets::{MajorPlatformType, RailSupportLevel};
use ironrdp_rdpsnd::client::{Rdpsnd, RdpsndClientHandler};
use ironrdp_rdpsnd::pdu::{AudioFormat, AudioFormatFlags, PitchPdu, VolumePdu, WaveFormat};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use ironrdp_tokio::{FramedWrite as _, TokioFramed, single_sequence_step};
use tokio::net::TcpStream;
use tokio::time::timeout;

pub struct Client {
    pub framed: TokioFramed<ironrdp_tls::TlsStream<TcpStream>>,
    stage: ActiveStage,
    pub image: DecodedImage,
    /// The last shape of the pointer.
    #[allow(dead_code, reason = "not every test looks at it")]
    pub pointer: Option<Arc<DecodedPointer>>,
    #[allow(dead_code, reason = "not every test looks at it")]
    pub clipboard: Arc<Mutex<ClientClipboard>>,
    /// Everything that was played.
    #[allow(dead_code, reason = "not every test listens")]
    pub sound: Arc<Mutex<Vec<u8>>>,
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
        Self::connect_with(address, server_key, config(username, password, true, size)).await
    }

    /// Like [`Self::log_in`], for a server that asks after the connection.
    #[allow(dead_code, reason = "not every test does without NLA")]
    pub async fn connect_without_nla(
        address: SocketAddr,
        server_key: &[u8],
        username: &str,
        password: &str,
        size: DesktopSize,
    ) -> ConnectorResult<Self> {
        Self::connect_with(address, server_key, config(username, password, false, size)).await
    }

    async fn connect_with(
        address: SocketAddr,
        server_key: &[u8],
        config: Config,
    ) -> ConnectorResult<Self> {
        let tcp = TcpStream::connect(address).await.unwrap();
        let clipboard = Arc::new(Mutex::new(ClientClipboard::default()));
        let sound = Arc::new(Mutex::new(Vec::new()));
        let mut connector = ClientConnector::new(config.clone(), tcp.local_addr().unwrap())
            .with_static_channel(
                DrdynvcClient::new()
                    .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new()))),
            )
            .with_static_channel(CliprdrClient::new(Box::new(ClipboardBackend(Arc::clone(
                &clipboard,
            )))))
            .with_static_channel(Rdpsnd::new(Box::new(Speaker(Arc::clone(&sound)))));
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
            clipboard,
            sound,
        })
    }

    /// Processes the next server PDU into the image. The error tells how the session ended.
    pub async fn read(&mut self) -> Result<(), String> {
        let pdu = self.framed.read_pdu().await;
        self.process(pdu).await
    }

    /// Like [`Self::read`], but returns `None` if nothing arrives in time. A timeout around the
    /// whole method could also interrupt an answer to the server and lose it.
    #[allow(dead_code, reason = "not every test waits")]
    pub async fn read_within(&mut self, limit: Duration) -> Option<Result<(), String>> {
        let pdu = timeout(limit, self.framed.read_pdu()).await.ok()?;
        Some(self.process(pdu).await)
    }

    async fn process(&mut self, pdu: std::io::Result<(Action, BytesMut)>) -> Result<(), String> {
        let (action, payload) = pdu.map_err(|error| error.to_string())?;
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
        self.send_clipboard().await
    }

    /// Offers new content, which replaces the old.
    #[allow(dead_code, reason = "not every test uses the clipboard")]
    pub async fn copy(&mut self, content: Vec<(ClipboardFormat, Vec<u8>)>) {
        self.clipboard.lock().unwrap().copy(content);
        self.send_clipboard().await.unwrap();
    }

    /// Asks for what the server offered under this name or number, and waits for it.
    #[allow(dead_code, reason = "not every test uses the clipboard")]
    pub async fn paste(&mut self, wanted: ClipboardFormat) -> Option<Vec<u8>> {
        let is_wanted = |offered: &&ClipboardFormat| match wanted.name() {
            Some(name) => offered.name() == Some(name),
            None => offered.id() == wanted.id(),
        };
        loop {
            {
                let mut clipboard = self.clipboard.lock().unwrap();
                if let Some(format) = clipboard.offered.iter().find(is_wanted) {
                    let request = ClipboardMessage::SendInitiatePaste(format.id());
                    clipboard.outgoing.push_back(request);
                    break;
                }
            }
            self.read().await.unwrap();
        }
        self.next_answer().await
    }

    /// Offers files, which replace the old content.
    #[allow(dead_code, reason = "not every test uses files")]
    pub async fn copy_files(&mut self, files: Vec<(FileDescriptor, Vec<u8>)>) {
        {
            let mut clipboard = self.clipboard.lock().unwrap();
            let descriptions = files.iter().map(|(file, _)| file.clone()).collect();
            clipboard.files = files;
            let offer = ClipboardMessage::SendInitiateFileCopy(descriptions);
            clipboard.outgoing.push_back(offer);
        }
        self.send_clipboard().await.unwrap();
    }

    /// Reads a part of a file that the server offered, or its size.
    #[allow(dead_code, reason = "not every test uses files")]
    pub async fn read_file(
        &mut self,
        lock: Option<u32>,
        index: i32,
        part: Option<(u64, u32)>,
    ) -> Option<Vec<u8>> {
        let (position, requested_size) = part.unwrap_or((0, 8));
        let request = FileContentsRequest {
            stream_id: 77,
            index,
            flags: match part {
                Some(_) => FileContentsFlags::RANGE,
                None => FileContentsFlags::SIZE,
            },
            position,
            requested_size,
            data_id: lock,
        };
        let request = ClipboardMessage::SendFileContentsRequest(request);
        self.clipboard.lock().unwrap().outgoing.push_back(request);
        self.next_answer().await
    }

    async fn next_answer(&mut self) -> Option<Vec<u8>> {
        self.send_clipboard().await.unwrap();
        loop {
            if let Some(answer) = self.clipboard.lock().unwrap().answers.pop_front() {
                return answer;
            }
            self.read().await.unwrap();
        }
    }

    async fn send_clipboard(&mut self) -> Result<(), String> {
        loop {
            let Some(message) = self.clipboard.lock().unwrap().outgoing.pop_front() else {
                return Ok(());
            };
            let channel = self.stage.get_svc_processor_mut::<CliprdrClient>().unwrap();
            let messages: CliprdrSvcMessages<_> = match message {
                ClipboardMessage::SendInitiateCopy(formats) => channel.initiate_copy(&formats),
                ClipboardMessage::SendFormatData(data) => channel.submit_format_data(data),
                ClipboardMessage::SendInitiatePaste(format) => channel.initiate_paste(format),
                ClipboardMessage::SendInitiateFileCopy(files) => channel.initiate_file_copy(files),
                ClipboardMessage::SendFileContentsRequest(request) => {
                    channel.request_file_contents(request)
                }
                ClipboardMessage::SendFileContentsResponse(response) => {
                    channel.submit_file_contents(response)
                }
                other => panic!("unexpected {other:?}"),
            }
            .unwrap();
            let bytes = self.stage.process_svc_processor_messages(messages).unwrap();
            self.framed
                .write_all(&bytes)
                .await
                .map_err(|error| error.to_string())?;
        }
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

#[derive(Debug)]
struct Speaker(Arc<Mutex<Vec<u8>>>);

impl RdpsndClientHandler for Speaker {
    fn get_flags(&self) -> AudioFormatFlags {
        AudioFormatFlags::ALIVE
    }

    fn get_formats(&self) -> &[AudioFormat] {
        &[AudioFormat {
            format: WaveFormat::PCM,
            n_channels: 2,
            n_samples_per_sec: 44_100,
            n_avg_bytes_per_sec: 176_400,
            n_block_align: 4,
            bits_per_sample: 16,
            data: None,
        }]
    }

    fn wave(&mut self, _format: &AudioFormat, _time: u32, data: Cow<'_, [u8]>) {
        self.0.lock().unwrap().extend_from_slice(&data);
    }

    fn set_volume(&mut self, _volume: VolumePdu) {}
    fn set_pitch(&mut self, _pitch: PitchPdu) {}
    fn close(&mut self) {}
}

/// The clipboard of the client's computer.
#[derive(Debug, Default)]
pub struct ClientClipboard {
    content: Vec<(ClipboardFormat, Vec<u8>)>,
    files: Vec<(FileDescriptor, Vec<u8>)>,
    /// The last list of files of the server, and the lock that keeps them available.
    pub remote_files: (Vec<FileDescriptor>, Option<u32>),
    /// What the server offered last.
    pub offered: Vec<ClipboardFormat>,
    /// What the server sent for each request, in order.
    answers: VecDeque<Option<Vec<u8>>>,
    outgoing: VecDeque<ClipboardMessage>,
    /// Leaves requests of the server open.
    pub is_silent: bool,
}

impl ClientClipboard {
    fn copy(&mut self, content: Vec<(ClipboardFormat, Vec<u8>)>) {
        self.content = content;
        let formats = self.content.iter().map(|(format, _)| format.clone());
        let offer = ClipboardMessage::SendInitiateCopy(formats.collect());
        self.outgoing.push_back(offer);
    }
}

#[derive(Debug)]
struct ClipboardBackend(Arc<Mutex<ClientClipboard>>);

impl_as_any!(ClipboardBackend);

impl CliprdrBackend for ClipboardBackend {
    fn temporary_directory(&self) -> &str {
        ""
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {}

    fn on_request_format_list(&mut self) {
        let mut clipboard = self.0.lock().unwrap();
        let content = std::mem::take(&mut clipboard.content);
        clipboard.copy(content);
    }

    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.0.lock().unwrap().offered = available_formats.to_vec();
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let mut clipboard = self.0.lock().unwrap();
        if clipboard.is_silent {
            return;
        }
        let mut content = clipboard.content.iter();
        let data = content
            .find(|(format, _)| format.id() == request.format)
            .map_or_else(OwnedFormatDataResponse::new_error, |(_, bytes)| {
                OwnedFormatDataResponse::new_data(bytes.clone())
            });
        clipboard
            .outgoing
            .push_back(ClipboardMessage::SendFormatData(data));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let answer = (!response.is_error()).then(|| response.into_data().into_owned());
        self.0.lock().unwrap().answers.push_back(answer);
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], lock: Option<u32>) {
        let mut clipboard = self.0.lock().unwrap();
        clipboard.remote_files = (files.to_vec(), lock);
        clipboard.answers.push_back(Some(Vec::new()));
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let mut clipboard = self.0.lock().unwrap();
        if clipboard.is_silent {
            return;
        }
        let content = &clipboard.files[request.index as usize].1;
        let start = content.len().min(request.position as usize);
        let end = content.len().min(start + request.requested_size as usize);
        let part = content[start..end].to_vec();
        let response = FileContentsResponse::new_data_response(request.stream_id, part);
        let response = ClipboardMessage::SendFileContentsResponse(response);
        clipboard.outgoing.push_back(response);
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let answer = (!response.is_error()).then(|| response.data().to_vec());
        self.0.lock().unwrap().answers.push_back(answer);
    }

    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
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
        enable_audio_playback: true,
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
