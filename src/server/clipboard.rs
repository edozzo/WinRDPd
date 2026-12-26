//! The clipboard channel of the client.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, ClipboardGeneralCapabilityFlags,
    FileContentsRequest, FileContentsResponse, FormatDataRequest, FormatDataResponse, LockDataId,
    OwnedFormatDataResponse,
};
use ironrdp_core::impl_as_any;
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc::UnboundedSender;

use crate::share::{CONTENT_LIMIT, Format, Identity, Share};

/// More than any program asks for at once. Each answer may be large.
const REQUEST_LIMIT: usize = 8;
/// The numbers are private to this server. The client goes by the names.
const FIRST_NAMED_FORMAT: u32 = 0xC000;

type Desktop = Box<dyn Fn(Share) -> bool + Send + Sync>;

/// Connects the clipboard of the client to the one of the desktop. Clones share the connection.
#[derive(Clone)]
pub struct Clipboard(Arc<Shared>);

struct Shared {
    /// Returns false if there is no desktop at the moment.
    desktop: Desktop,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    events: Option<UnboundedSender<ServerEvent>>,
    /// What the client copied, with its own numbers. `None` until its channel is ready.
    client: Option<Vec<(Format, ClipboardFormatId)>>,
    /// What the desktop copied.
    desktop: Vec<Format>,
    /// Requests of the client that wait for the desktop. The client expects answers in order.
    of_client: VecDeque<u32>,
    last_of_client: u32,
    /// Requests of the desktop that wait for the client, which answers in order.
    of_desktop: VecDeque<u32>,
}

impl Clipboard {
    pub fn new(desktop: impl Fn(Share) -> bool + Send + Sync + 'static) -> Self {
        Self(Arc::new(Shared {
            desktop: Box::new(desktop),
            state: Mutex::default(),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.0.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Never call this while holding the state, because the desktop may be slow.
    fn tell_desktop(&self, message: Share) -> bool {
        (self.0.desktop)(message)
    }

    /// Handles a message of the desktop.
    pub fn receive(&self, message: Share) {
        let mut state = self.state();
        match message {
            Share::Offer(formats) => {
                state.desktop = formats;
                state.offer_to_client();
            }
            Share::Request { id, format } => {
                let copied = state.client.iter().flatten();
                let number = copied
                    .filter(|(offered, _)| *offered == format)
                    .map(|(_, number)| *number)
                    .next();
                if let Some(number) = number {
                    state.of_desktop.push_back(id);
                    state.send(ClipboardMessage::SendInitiatePaste(number));
                } else {
                    drop(state);
                    self.tell_desktop(Share::Content { id, bytes: None });
                }
            }
            Share::Content { id, bytes } => state.answer_client(id, bytes),
        }
    }

    /// A new desktop must learn what the client copied before.
    pub fn desktop_started(&self) {
        let copied = self.state().client_formats();
        if !copied.is_empty() {
            self.tell_desktop(Share::Offer(copied));
        }
    }

    /// Nobody will answer the requests of the client any more.
    pub fn desktop_ended(&self) {
        let mut state = self.state();
        state.desktop.clear();
        state.offer_to_client();
        state.of_desktop.clear();
        if let Some(last) = state.of_client.back().copied() {
            state.answer_client(last, None);
        }
    }
}

impl State {
    fn send(&self, message: ClipboardMessage) {
        if let Some(events) = &self.events {
            // Fails only when the server is ending.
            let _ = events.send(ServerEvent::Clipboard(message));
        }
    }

    fn client_formats(&self) -> Vec<Format> {
        let copied = self.client.iter().flatten();
        copied.map(|(format, _)| *format).collect()
    }

    fn offer_to_client(&self) {
        if self.client.is_some() {
            let formats = self.desktop.iter().map(|format| described(*format));
            self.send(ClipboardMessage::SendInitiateCopy(formats.collect()));
        }
    }

    /// Earlier requests without an answer fail, because the client counts the answers.
    fn answer_client(&mut self, id: u32, bytes: Option<Vec<u8>>) {
        if !self.of_client.contains(&id) {
            return;
        }
        while let Some(waiting) = self.of_client.pop_front() {
            if waiting == id {
                self.send(ClipboardMessage::SendFormatData(match bytes {
                    Some(bytes) => OwnedFormatDataResponse::new_data(bytes),
                    None => OwnedFormatDataResponse::new_error(),
                }));
                return;
            }
            self.refuse();
        }
    }

    fn refuse(&self) {
        let failure = OwnedFormatDataResponse::new_error();
        self.send(ClipboardMessage::SendFormatData(failure));
    }
}

fn number(format: Format) -> ClipboardFormatId {
    ClipboardFormatId::new(match format.identity() {
        Identity::Number(number) => number,
        Identity::Name(_) => FIRST_NAMED_FORMAT + format as u32,
    })
}

fn described(format: Format) -> ClipboardFormat {
    let description = ClipboardFormat::new(number(format));
    match format.identity() {
        Identity::Number(_) => description,
        Identity::Name(name) => description.with_name(ClipboardFormatName::new_static(name)),
    }
}

fn recognized(offered: &ClipboardFormat) -> Option<Format> {
    Format::ALL
        .into_iter()
        .find(|format| match format.identity() {
            Identity::Number(number) => offered.id().value() == number,
            Identity::Name(name) => offered.name().is_some_and(|other| other.value() == name),
        })
}

impl CliprdrServerFactory for Clipboard {}

impl ServerEventSender for Clipboard {
    fn set_sender(&mut self, sender: UnboundedSender<ServerEvent>) {
        self.state().events = Some(sender);
    }
}

impl CliprdrBackendFactory for Clipboard {
    /// Runs for every connection, so nothing of the previous client may stay.
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        let mut state = self.state();
        state.client = None;
        state.of_client.clear();
        state.of_desktop.clear();
        drop(state);
        Box::new(Backend(self.clone()))
    }
}

struct Backend(Clipboard);

impl_as_any!(Backend);

impl std::fmt::Debug for Backend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Backend")
    }
}

impl CliprdrBackend for Backend {
    fn max_message_size(&self) -> Option<usize> {
        // The content and its header.
        Some(CONTENT_LIMIT + 8)
    }

    fn temporary_directory(&self) -> &str {
        // Only for file transfers of an old kind.
        ""
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
    }

    fn on_ready(&mut self) {
        let mut state = self.0.state();
        state.client = Some(Vec::new());
        state.offer_to_client();
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let mut copied: Vec<_> = available_formats
            .iter()
            .filter_map(|offered| Some((recognized(offered)?, offered.id())))
            .collect();
        copied.sort_by_key(|(format, _)| *format);
        copied.dedup_by_key(|(format, _)| *format);
        let mut state = self.0.state();
        state.client = Some(copied);
        let formats = state.client_formats();
        drop(state);
        self.0.tell_desktop(Share::Offer(formats));
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let format = Format::ALL
            .into_iter()
            .find(|format| number(*format) == request.format);
        let mut state = self.0.state();
        let format = format.filter(|format| state.desktop.contains(format));
        let Some(format) = format.filter(|_| state.of_client.len() < REQUEST_LIMIT) else {
            return state.refuse();
        };
        state.last_of_client = state.last_of_client.wrapping_add(1);
        let id = state.last_of_client;
        state.of_client.push_back(id);
        drop(state);
        if !self.0.tell_desktop(Share::Request { id, format }) {
            self.0.state().answer_client(id, None);
        }
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let id = self.0.state().of_desktop.pop_front();
        if let Some(id) = id {
            let fits = !response.is_error() && response.data().len() <= CONTENT_LIMIT;
            let bytes = fits.then(|| response.into_data().into_owned());
            self.0.tell_desktop(Share::Content { id, bytes });
        }
    }

    // Files are not offered, so no client may ask for them.
    fn on_file_contents_request(&mut self, _: FileContentsRequest) {}
    fn on_file_contents_response(&mut self, _: FileContentsResponse<'_>) {}
    fn on_lock(&mut self, _: LockDataId) {}
    fn on_unlock(&mut self, _: LockDataId) {}
}
