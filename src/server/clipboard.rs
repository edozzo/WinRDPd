//! The clipboard channel of the client.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use ironrdp_cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_core::impl_as_any;
use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
use ironrdp_server::{CliprdrServerFactory, ServerEvent, ServerEventSender};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use crate::log::log;
use crate::share::{CONTENT_LIMIT, FILE_LIMIT, File, Format, Identity, Kind, Share, is_safe_path};

/// More than any program asks for at once. Each answer may be large.
const REQUEST_LIMIT: usize = 8;
/// Requests of either side without an answer, refused ones included. No honest client comes close.
/// Must stay below 64, where IronRDP forgets requests and the answers would no longer match.
const UNANSWERED_LIMIT: usize = 32;
/// Messages that wait for the connection. A client that causes more does not read the answers.
const UNSENT_LIMIT: usize = 256;
/// Lists of files that a transfer may still use after somebody copied something else.
const LIST_LIMIT: usize = 4;
/// The numbers are private to this server. The client goes by the names.
const FIRST_NAMED_FORMAT: u32 = 0xC000;

/// Completes once a message was sent. Fails if the client left before.
pub type Sent = oneshot::Receiver<()>;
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
    /// Messages that may not be sent yet, the oldest first.
    unsent: VecDeque<Sent>,
    /// Set once the client broke a limit. It gets nothing more and is about to be disconnected.
    refused: bool,
    /// Kept for whoever passes on content of the desktop.
    content: Option<Sent>,
    /// What the client copied, with its own numbers. `None` until its channel is ready.
    client: Option<Vec<(Format, ClipboardFormatId)>>,
    /// What the desktop learned last about the clipboard of the client.
    latest: Option<Share>,
    /// Counts what the client copied, and numbers its lists of files.
    copies: u32,
    /// Lists of the client with the lock that keeps their files available. The newest is the last.
    client_lists: VecDeque<(u32, Option<u32>)>,
    /// Whether the client can handle files.
    takes_files: bool,
    /// Tells apart the connections.
    connection: u32,
    /// What the desktop copied. Either of them is empty.
    desktop: Vec<Format>,
    desktop_files: Arc<Files>,
    /// What the client still wants to read after the desktop copied something else.
    locks: BTreeMap<u32, Arc<Files>>,
    /// Requests of the client that wait for the desktop, or `None` for a refused one that waits for
    /// its turn. The client expects answers in order.
    of_client: VecDeque<Option<u32>>,
    last_of_client: u32,
    /// Requests of the client for parts of files, with its own numbers.
    client_reads: BTreeMap<u32, u32>,
    /// Requests that wait for the client, which answers in order.
    of_desktop: VecDeque<Waiting>,
    /// Requests of the desktop for parts of files, with its own numbers and their lengths.
    desktop_reads: BTreeMap<u32, (u32, u32)>,
    last_of_desktop: u32,
}

enum Waiting {
    /// The desktop made the request with this number.
    Content(u32),
    /// The list of files of the copy with this number.
    Files(u32),
    /// The desktop that made the request ended.
    Nobody,
}

/// A list of files of the desktop.
#[derive(Default)]
struct Files {
    list: u32,
    files: Vec<File>,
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

    /// Handles a message of the desktop. If it carries content for the client, the caller should
    /// wait until it was sent, before passing on more.
    pub fn receive(&self, message: Share) -> Option<Sent> {
        let mut state = self.state();
        state.content = None;
        match message {
            Share::Offer(formats) => {
                state.desktop = formats;
                state.desktop_files = Arc::default();
                state.offer_to_client();
            }
            Share::Files { list, files } => {
                state.desktop.clear();
                state.desktop_files = Arc::new(Files { list, files });
                state.offer_to_client();
            }
            Share::Request { id, .. } if state.of_desktop.len() >= UNANSWERED_LIMIT => {
                drop(state);
                self.tell_desktop(Share::Content { id, bytes: None });
                return None;
            }
            Share::Read { id, .. } if state.desktop_reads.len() >= UNANSWERED_LIMIT => {
                drop(state);
                self.tell_desktop(Share::Content { id, bytes: None });
                return None;
            }
            Share::Request { id, format } => {
                let copied = state.client.iter().flatten();
                let number = copied
                    .filter(|(offered, _)| *offered == format)
                    .map(|(_, number)| *number)
                    .next();
                if let Some(number) = number {
                    state.of_desktop.push_back(Waiting::Content(id));
                    state.send(ClipboardMessage::SendInitiatePaste(number));
                } else {
                    drop(state);
                    self.tell_desktop(Share::Content { id, bytes: None });
                    return None;
                }
            }
            Share::Content { id, bytes } => state.answer_client(id, bytes),
            Share::Read {
                id,
                list,
                index,
                position,
                length,
            } => {
                let lock = state.client_lists.iter().find(|(known, _)| *known == list);
                // Without a lock the client would read from what it copied last.
                let lock = lock
                    .filter(|(list, lock)| lock.is_some() || *list == state.copies)
                    .map(|(_, lock)| *lock);
                if let (Some(lock), Ok(index)) = (lock, i32::try_from(index)) {
                    // A new desktop starts to count again, while old answers may still arrive.
                    state.last_of_desktop = state.last_of_desktop.wrapping_add(1);
                    let stream_id = state.last_of_desktop;
                    state.desktop_reads.insert(stream_id, (id, length));
                    state.send(ClipboardMessage::SendFileContentsRequest(
                        FileContentsRequest {
                            stream_id,
                            index,
                            flags: FileContentsFlags::RANGE,
                            position,
                            requested_size: length,
                            data_id: lock,
                        },
                    ));
                } else {
                    drop(state);
                    self.tell_desktop(Share::Content { id, bytes: None });
                    return None;
                }
            }
        }
        state.content.take()
    }

    /// A new desktop must learn what the client copied before.
    pub fn desktop_started(&self) {
        let latest = self.state().latest.clone();
        if let Some(latest) = latest.filter(|latest| *latest != Share::Offer(Vec::new())) {
            self.tell_desktop(latest);
        }
    }

    /// Nobody will answer the requests of the client any more.
    pub fn desktop_ended(&self) {
        let mut state = self.state();
        state.desktop.clear();
        state.desktop_files = Arc::default();
        state.locks.clear();
        state.offer_to_client();
        // The answers must still find their place, but nobody waits for them. The next desktop
        // starts to count again.
        for waiting in &mut state.of_desktop {
            if let Waiting::Content(_) = waiting {
                *waiting = Waiting::Nobody;
            }
        }
        state.desktop_reads.clear();
        while let Some((_, stream)) = state.client_reads.pop_first() {
            state.answer_read(stream, None);
        }
        while state.of_client.pop_front().is_some() {
            state.refuse();
        }
    }

    /// Programs that paste must not wait for a client that left.
    fn client_ended(&self) {
        let mut state = self.state();
        state.client = None;
        state.takes_files = false;
        state.client_lists.clear();
        state.locks.clear();
        state.of_client.clear();
        state.client_reads.clear();
        state.unsent.clear();
        state.refused = false;
        let mut unanswered: Vec<_> = std::mem::take(&mut state.desktop_reads)
            .into_values()
            .map(|(id, _)| id)
            .collect();
        for waiting in state.of_desktop.drain(..) {
            if let Waiting::Content(id) = waiting {
                unanswered.push(id);
            }
        }
        let latest = state.latest.take();
        drop(state);
        for id in unanswered {
            self.tell_desktop(Share::Content { id, bytes: None });
        }
        let nothing = Share::Offer(Vec::new());
        if latest.is_some_and(|latest| latest != nothing) {
            self.tell_desktop(nothing);
        }
    }

    #[cfg(test)]
    pub fn copy_for_test(&self, message: Share) {
        self.state().latest = Some(message);
    }

    /// Tells the desktop what the client copied.
    fn copied(&self, message: Share) {
        self.state().latest = Some(message.clone());
        self.tell_desktop(message);
    }
}

impl State {
    fn send(&mut self, message: ClipboardMessage) {
        // The connection sends them in order.
        while let Some(first) = self.unsent.front_mut()
            && !matches!(first.try_recv(), Err(TryRecvError::Empty))
        {
            self.unsent.pop_front();
        }
        if self.unsent.len() >= UNSENT_LIMIT {
            self.refuse_client();
        }
        if let Some(sent) = self.pass(message) {
            self.unsent.push_back(sent);
        }
    }

    /// Not counted, because [`Clipboard::receive`] lets its caller wait.
    fn send_content(&mut self, message: ClipboardMessage) {
        self.content = self.pass(message);
    }

    fn pass(&self, message: ClipboardMessage) -> Option<Sent> {
        let events = self.events.as_ref().filter(|_| !self.refused)?;
        let (completion, sent) = oneshot::channel();
        // Fails only when the server is ending.
        events
            .send(ServerEvent::ClipboardWithCompletion(message, completion))
            .ok()?;
        Some(sent)
    }

    /// The protocol knows no way to refuse a request without an answer that counts.
    fn refuse_client(&mut self) {
        if !std::mem::replace(&mut self.refused, true) {
            log("the client was disconnected because of too many requests to the clipboard");
            if let Some(events) = &self.events {
                let reason = ErrorInfo::ProtocolIndependentCode(
                    ProtocolIndependentCode::RpcInitiatedDisconnect,
                );
                let _ = events.send(ServerEvent::Disconnect(reason));
            }
        }
    }

    fn client_formats(&self) -> Vec<Format> {
        let copied = self.client.iter().flatten();
        copied.map(|(format, _)| *format).collect()
    }

    fn offer_to_client(&mut self) {
        if self.client.is_none() {
            return;
        }
        // Clients without support for files learn that there is nothing to paste.
        if self.takes_files && !self.desktop_files.files.is_empty() {
            let files = self.desktop_files.files.iter().map(described_file);
            self.send(ClipboardMessage::SendInitiateFileCopy(files.collect()));
        } else {
            let formats = self.desktop.iter().map(|format| described(*format));
            self.send(ClipboardMessage::SendInitiateCopy(formats.collect()));
        }
    }

    /// Earlier requests without an answer fail, because the client counts the answers.
    fn answer_client(&mut self, id: u32, bytes: Option<Vec<u8>>) {
        if let Some(stream) = self.client_reads.remove(&id) {
            return self.answer_read(stream, bytes);
        }
        if !self.of_client.contains(&Some(id)) {
            return;
        }
        while let Some(waiting) = self.of_client.pop_front() {
            if waiting == Some(id) {
                match bytes {
                    Some(bytes) => {
                        let content = OwnedFormatDataResponse::new_data(bytes);
                        self.send_content(ClipboardMessage::SendFormatData(content));
                    }
                    None => self.refuse(),
                }
                break;
            }
            self.refuse();
        }
        while self.of_client.pop_front_if(|next| next.is_none()).is_some() {
            self.refuse();
        }
    }

    fn answer_read(&mut self, stream: u32, bytes: Option<Vec<u8>>) {
        match bytes {
            Some(bytes) => {
                let content = FileContentsResponse::new_data_response(stream, bytes);
                self.send_content(ClipboardMessage::SendFileContentsResponse(content));
            }
            None => {
                let failure = FileContentsResponse::new_error(stream);
                self.send(ClipboardMessage::SendFileContentsResponse(failure));
            }
        }
    }

    fn refuse(&mut self) {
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

fn described_file(file: &File) -> FileDescriptor {
    let (directory, name) = match file.path.rsplit_once('\\') {
        Some((directory, name)) => (Some(directory), name),
        None => (None, file.path.as_str()),
    };
    let mut description = FileDescriptor::new(name).with_attributes(match file.kind {
        Kind::Directory => ClipboardFileAttributes::DIRECTORY,
        Kind::File(_) => ClipboardFileAttributes::NORMAL,
    });
    if let Some(directory) = directory {
        description = description.with_relative_path(directory);
    }
    if let Kind::File(Some(size)) = file.kind {
        description = description.with_file_size(size);
    }
    if file.modified != 0 {
        description = description.with_last_write_time(file.modified);
    }
    description
}

/// Returns nothing if any file is unacceptable, because a missing one could go unnoticed.
fn recognized_files(files: &[FileDescriptor]) -> Option<Vec<File>> {
    if files.len() > FILE_LIMIT {
        return None;
    }
    let recognized = |file: &FileDescriptor| {
        let path = match &file.relative_path {
            Some(directory) => format!("{directory}\\{}", file.name),
            None => file.name.clone(),
        };
        let is_directory = file
            .attributes
            .is_some_and(|attributes| attributes.contains(ClipboardFileAttributes::DIRECTORY));
        is_safe_path(&path).then_some(File {
            path,
            kind: if is_directory {
                Kind::Directory
            } else {
                Kind::File(file.file_size)
            },
            modified: file.last_write_time.unwrap_or(0),
        })
    };
    files.iter().map(recognized).collect()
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
        self.client_ended();
        let mut state = self.state();
        state.connection = state.connection.wrapping_add(1);
        let connection = state.connection;
        drop(state);
        Box::new(Backend(self.clone(), connection))
    }
}

/// The number is the one of the connection.
struct Backend(Clipboard, u32);

impl Drop for Backend {
    fn drop(&mut self) {
        // The next client may be there already.
        if self.0.state().connection == self.1 {
            self.0.client_ended();
        }
    }
}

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
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        let mut state = self.0.state();
        state.client = Some(Vec::new());
        state.offer_to_client();
    }

    fn on_request_format_list(&mut self) {}

    fn on_process_negotiated_capabilities(&mut self, flags: ClipboardGeneralCapabilityFlags) {
        self.0.state().takes_files =
            flags.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        let mut copied: Vec<_> = available_formats
            .iter()
            .filter_map(|offered| Some((recognized(offered)?, offered.id())))
            .collect();
        copied.sort_by_key(|(format, _)| *format);
        copied.dedup_by_key(|(format, _)| *format);
        let files = available_formats.iter().find(|offered| {
            let name = offered.name().map(ClipboardFormatName::value);
            name == Some(ClipboardFormatName::FILE_LIST.value())
        });
        let mut state = self.0.state();
        state.client = Some(copied);
        state.copies = state.copies.wrapping_add(1);
        let formats = state.client_formats();
        // The desktop must show the names before anybody pastes, so the list is fetched now.
        if let Some(files) = files.filter(|_| state.takes_files) {
            if state.of_desktop.len() >= UNANSWERED_LIMIT {
                return state.refuse_client();
            }
            let copy = state.copies;
            state.of_desktop.push_back(Waiting::Files(copy));
            state.send(ClipboardMessage::SendInitiatePaste(files.id()));
        }
        drop(state);
        self.0.copied(Share::Offer(formats));
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], lock: Option<u32>) {
        let mut state = self.0.state();
        let list = match state.of_desktop.pop_front() {
            // Otherwise the client has copied something else since.
            Some(Waiting::Files(copy)) if copy == state.copies => copy,
            _ => return,
        };
        let Some(files) = recognized_files(files).filter(|files| !files.is_empty()) else {
            log("the client copied too many files or files with names that Windows forbids");
            return;
        };
        state.client_lists.push_back((list, lock));
        if state.client_lists.len() > LIST_LIMIT {
            state.client_lists.pop_front();
        }
        drop(state);
        self.0.copied(Share::Files { list, files });
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        let format = Format::ALL
            .into_iter()
            .find(|format| number(*format) == request.format);
        let mut state = self.0.state();
        if state.of_client.len() >= UNANSWERED_LIMIT {
            return state.refuse_client();
        }
        let format = format.filter(|format| state.desktop.contains(format));
        let waiting = state.of_client.iter().flatten().count();
        let Some(format) = format.filter(|_| waiting < REQUEST_LIMIT) else {
            if state.of_client.is_empty() {
                state.refuse();
            } else {
                state.of_client.push_back(None);
            }
            return;
        };
        state.last_of_client = state.last_of_client.wrapping_add(1);
        let id = state.last_of_client;
        state.of_client.push_back(Some(id));
        drop(state);
        if !self.0.tell_desktop(Share::Request { id, format }) {
            self.0.state().answer_client(id, None);
        }
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let waiting = self.0.state().of_desktop.pop_front();
        if let Some(Waiting::Content(id)) = waiting {
            let fits = !response.is_error() && response.data().len() <= CONTENT_LIMIT;
            let bytes = fits.then(|| response.into_data().into_owned());
            self.0.tell_desktop(Share::Content { id, bytes });
        }
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        let stream = request.stream_id;
        let mut state = self.0.state();
        let files = match request.data_id {
            Some(lock) => state.locks.get(&lock).cloned(),
            None => Some(Arc::clone(&state.desktop_files)),
        };
        let index = u32::try_from(request.index).unwrap_or(u32::MAX);
        let file = files
            .as_ref()
            .and_then(|files| files.files.get(index as usize));
        let (Some(files), Some(Kind::File(Some(size)))) = (&files, file.map(|file| file.kind))
        else {
            return state.answer_read(stream, None);
        };
        if request.flags.contains(FileContentsFlags::SIZE) {
            let size = size.to_le_bytes().to_vec();
            let answer = FileContentsResponse::new_data_response(stream, size);
            return state.send(ClipboardMessage::SendFileContentsResponse(answer));
        }
        let is_acceptable = (1..=CONTENT_LIMIT).contains(&(request.requested_size as usize))
            && state.client_reads.len() < REQUEST_LIMIT;
        if !is_acceptable {
            return state.answer_read(stream, None);
        }
        state.last_of_client = state.last_of_client.wrapping_add(1);
        let id = state.last_of_client;
        state.client_reads.insert(id, stream);
        let read = Share::Read {
            id,
            list: files.list,
            index,
            position: request.position,
            length: request.requested_size,
        };
        drop(state);
        if !self.0.tell_desktop(read) {
            self.0.state().answer_client(id, None);
        }
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let stream = response.stream_id();
        let read = self.0.state().desktop_reads.remove(&stream);
        if let Some((id, length)) = read {
            let fits = !response.is_error() && response.data().len() <= length as usize;
            let bytes = fits.then(|| response.data().to_vec());
            self.0.tell_desktop(Share::Content { id, bytes });
        }
    }

    fn on_lock(&mut self, lock: LockDataId) {
        let mut state = self.0.state();
        let files = Arc::clone(&state.desktop_files);
        // The desktop keeps no more lists either.
        if state.locks.len() >= LIST_LIMIT && !state.locks.contains_key(&lock.0) {
            state.locks.pop_first();
        }
        state.locks.insert(lock.0, files);
    }

    fn on_unlock(&mut self, lock: LockDataId) {
        self.0.state().locks.remove(&lock.0);
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc::unbounded_channel;

    use super::*;

    #[test]
    fn refused_requests_wait_for_their_turn() {
        let mut clipboard = Clipboard::new(|_| true);
        let mut backend = clipboard.build_cliprdr_backend();
        let (sender, mut events) = unbounded_channel();
        clipboard.set_sender(sender);
        clipboard.receive(Share::Offer(vec![Format::Text]));
        let request = |format| FormatDataRequest {
            format: number(format),
        };
        backend.on_format_data_request(request(Format::Text));
        // Not on offer.
        backend.on_format_data_request(request(Format::Html));
        assert!(events.try_recv().is_err(), "too early");
        clipboard.receive(Share::Content {
            id: 1,
            bytes: Some(vec![65, 0, 0, 0]),
        });
        let mut failures = Vec::new();
        while let Ok(ServerEvent::ClipboardWithCompletion(message, _)) = events.try_recv() {
            let ClipboardMessage::SendFormatData(answer) = message else {
                panic!("another message");
            };
            failures.push(answer.is_error());
        }
        assert_eq!(failures, [false, true]);
        // With nothing before it, the answer comes at once.
        backend.on_format_data_request(request(Format::Html));
        assert!(events.try_recv().is_ok());
    }

    /// A clipboard with a client that is ready, and what the client would get.
    fn connected() -> (
        Clipboard,
        Box<dyn CliprdrBackend>,
        tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        let mut clipboard = Clipboard::new(|_| true);
        let backend = clipboard.build_cliprdr_backend();
        let (sender, events) = unbounded_channel();
        clipboard.set_sender(sender);
        clipboard.receive(Share::Offer(vec![Format::Text]));
        (clipboard, backend, events)
    }

    fn request() -> FormatDataRequest {
        FormatDataRequest {
            format: number(Format::Text),
        }
    }

    #[test]
    fn content_is_announced_as_sent_only_after_the_connection_took_it() {
        let (clipboard, mut backend, mut events) = connected();
        backend.on_format_data_request(request());
        let bytes = Some(vec![65, 0, 0, 0]);
        let mut sent = clipboard.receive(Share::Content { id: 1, bytes }).unwrap();
        assert_eq!(sent.try_recv(), Err(TryRecvError::Empty));
        let Ok(ServerEvent::ClipboardWithCompletion(_, completion)) = events.try_recv() else {
            panic!("no answer");
        };
        completion.send(()).unwrap();
        assert_eq!(sent.try_recv(), Ok(()));
        // The connection ends before it takes the next one.
        backend.on_format_data_request(request());
        let bytes = Some(vec![65, 0, 0, 0]);
        let sent = clipboard.receive(Share::Content { id: 2, bytes }).unwrap();
        drop(events);
        assert!(sent.blocking_recv().is_err());
    }

    fn was_disconnected(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<ServerEvent>,
    ) -> (usize, bool) {
        let (mut messages, mut last) = (0, false);
        while let Ok(event) = events.try_recv() {
            assert!(!last, "a message after the end");
            messages += 1;
            last = matches!(event, ServerEvent::Disconnect(_));
        }
        (messages, last)
    }

    #[test]
    fn client_with_too_many_open_requests_is_disconnected() {
        let (_clipboard, mut backend, mut events) = connected();
        for _ in 0..UNANSWERED_LIMIT {
            backend.on_format_data_request(request());
        }
        assert!(events.try_recv().is_err());
        for _ in 0..10 {
            backend.on_format_data_request(request());
        }
        assert_eq!(was_disconnected(&mut events), (1, true));
    }

    #[test]
    fn client_that_takes_no_answers_is_disconnected() {
        let (clipboard, mut backend, mut events) = connected();
        for _ in 0..2 * UNSENT_LIMIT {
            backend.on_file_contents_request(FileContentsRequest {
                stream_id: 1,
                index: 0,
                flags: FileContentsFlags::SIZE,
                position: 0,
                requested_size: 8,
                data_id: None,
            });
        }
        assert_eq!(was_disconnected(&mut events), (UNSENT_LIMIT + 1, true));
        // The next client starts anew.
        drop(backend);
        let mut backend = clipboard.build_cliprdr_backend();
        backend.on_ready();
        assert!(events.try_recv().is_ok());
    }

    #[test]
    fn desktop_with_too_many_open_requests_is_refused() {
        let refused = Arc::new(Mutex::new(0));
        let clipboard = Clipboard::new({
            let refused = Arc::clone(&refused);
            move |message| {
                if matches!(message, Share::Content { bytes: None, .. }) {
                    *refused.lock().unwrap() += 1;
                }
                true
            }
        });
        clipboard.state().client = Some(vec![(Format::Text, number(Format::Text))]);
        for id in 0..UNANSWERED_LIMIT as u32 + 3 {
            clipboard.receive(Share::Request {
                id,
                format: Format::Text,
            });
        }
        assert_eq!(*refused.lock().unwrap(), 3);
    }
}
