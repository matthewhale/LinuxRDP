//! Shared cross-session and cross-OS CLIPRDR clipboard hub.
//!
//! Coordinates:
//! 1. Direct RDP Window A <-> RDP Window B file, folder, text, and image transfers
//!    (zero temp disk writes for files; chunked `FileContentsRequest` / `FileContentsResponse`
//!    streaming with clipboard lock IDs and >4 GB huge-file support).
//! 2. Host OS (Ubuntu Wayland/X11 or macOS Finder) <-> RDP file, folder, text, and PNG image
//!    copy/paste.

use std::collections::{HashMap, VecDeque};
use std::fs::{self, File};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ironrdp::cliprdr::backend::{ClipboardMessage, CliprdrBackend, CliprdrBackendFactory};
use ironrdp::cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId,
};
use ironrdp::client::rdp::RdpInputSender;
use ironrdp::core::{IntoOwned as _, impl_as_any};
use ironrdp_cliprdr_format::bitmap;

use crate::clipboard_os::{
    EagerOsContent, MAX_OS_CLIPBOARD_BYTES, MIME_GNOME_FILES, MIME_PNG, MIME_TEXT, MIME_TEXT_PLAIN,
    MIME_URI_LIST, OsClipboardEvent, OsClipboardHandle, OsPasteRequest,
};

const MAX_LOCAL_WALK_ENTRIES: usize = 50_000;
const MAX_LOCAL_CHUNK_BYTES: usize = 4 * 1024 * 1024;
const STAGE_CHUNK_BYTES: u32 = 256 * 1024;
const STAGE_CHUNK_TIMEOUT: Duration = Duration::from_secs(30);
const FORMAT_PASTE_TIMEOUT: Duration = Duration::from_secs(10);
const MAC_EAGER_STAGE_MAX_BYTES: u64 = 256 * 1024 * 1024;
const WINDOWS_TICK_OFFSET: u64 = 116_444_736_000_000_000;

#[derive(Clone, Debug)]
struct LocalFileEntry {
    path: PathBuf,
    is_dir: bool,
    size: u64,
}

#[derive(Clone, Debug)]
enum Owner {
    None,
    Remote {
        session_id: u64,
        generation: u64,
        formats: Vec<ClipboardFormat>,
        files: Vec<FileDescriptor>,
        clip_data_id: Option<u32>,
        staged_roots: Option<Vec<PathBuf>>,
        cache: HashMap<ClipboardFormatId, Vec<u8>>,
    },
    Local {
        generation: u64,
        has_text: bool,
        has_png: bool,
        files: Vec<LocalFileEntry>,
        descriptors: Vec<FileDescriptor>,
    },
}

struct SessionSlot {
    sender: Option<RdpInputSender>,
    ready: bool,
    supports_files: bool,
    rejected_generation: Option<u64>,
}

enum PendingFileStream {
    ForwardToSession {
        target_session: u64,
        target_stream_id: u32,
    },
    LocalWaiter(mpsc::Sender<Result<Vec<u8>, ()>>),
}

enum FormatWaiter {
    Session {
        target_session: u64,
    },
    OsPaste {
        generation: u64,
        format: ClipboardFormatId,
        request: OsPasteRequest,
    },
    EagerOs {
        generation: u64,
        format: ClipboardFormatId,
    },
    LocalWaiter(mpsc::Sender<Option<Vec<u8>>>),
}

struct PendingFormatFetch {
    source_session: u64,
    generation: u64,
    format: ClipboardFormatId,
    waiters: Vec<FormatWaiter>,
}

struct LocalReadJob {
    target_session: u64,
    generation: u64,
    index: usize,
    entry: LocalFileEntry,
    request: FileContentsRequest,
}

struct HubState {
    generation: u64,
    next_stream_id: u32,
    owner: Owner,
    sessions: HashMap<u64, SessionSlot>,
    file_streams: HashMap<u32, PendingFileStream>,
    format_fetch: Option<PendingFormatFetch>,
    staging_in_flight: Option<(u64, Vec<OsPasteRequest>)>,
    /// Outstanding FileGroupDescriptorW fetches, oldest first, so stale responses
    /// from a superseded copy are not applied to a newer generation.
    pending_file_list_fetches: VecDeque<(u64, u64)>,
    /// Generation last advertised on the host OS clipboard by this hub.
    os_offer_generation: Option<u64>,
}

struct HubInner {
    state: Mutex<HubState>,
    os: Option<Arc<OsClipboardHandle>>,
    local_reader_tx: Sender<LocalReadJob>,
}

/// Process-wide clipboard hub shared across all LinuxRDP windows and sessions.
#[derive(Clone)]
pub struct ClipboardHub {
    inner: Arc<HubInner>,
}

impl std::fmt::Debug for ClipboardHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClipboardHub").finish_non_exhaustive()
    }
}

impl ClipboardHub {
    pub fn new() -> Self {
        cleanup_old_staging_dirs();
        let (os_tx, os_rx) = mpsc::channel();
        let os = match OsClipboardHandle::open(os_tx) {
            Ok(handle) => Some(Arc::new(handle)),
            Err(error) => {
                tracing::warn!(%error, "Host OS clipboard unavailable; RDP-to-RDP clipboard still active");
                None
            }
        };
        let (local_reader_tx, local_reader_rx) = mpsc::channel::<LocalReadJob>();
        let inner = Arc::new(HubInner {
            state: Mutex::new(HubState {
                generation: 1,
                next_stream_id: 1,
                owner: Owner::None,
                sessions: HashMap::new(),
                file_streams: HashMap::new(),
                format_fetch: None,
                staging_in_flight: None,
                pending_file_list_fetches: VecDeque::new(),
                os_offer_generation: None,
            }),
            os,
            local_reader_tx,
        });
        let hub = Self { inner };

        // Dedicated local file-reader worker (caches the last open File handle for high throughput).
        {
            let hub_clone = hub.clone();
            let _ = std::thread::Builder::new()
                .name("linuxrdp-clip-fileread".into())
                .spawn(move || run_local_file_reader(hub_clone, local_reader_rx));
        }

        // Dedicated OS clipboard event worker.
        if hub.inner.os.is_some() {
            let hub_clone = hub.clone();
            let _ = std::thread::Builder::new()
                .name("linuxrdp-clip-os".into())
                .spawn(move || {
                    while let Ok(event) = os_rx.recv() {
                        match event {
                            OsClipboardEvent::LocalChanged => hub_clone.on_os_local_changed(),
                            OsClipboardEvent::Paste(req) => hub_clone.on_os_paste_request(req),
                        }
                    }
                });
        }

        hub
    }

    /// Create a per-session `CliprdrBackendFactory` for `RdpClient::with_cliprdr_backend_factory`.
    pub fn factory_for(&self, session_id: u64) -> Box<dyn CliprdrBackendFactory + Send> {
        let mut state = self.lock();
        state.sessions.entry(session_id).or_insert(SessionSlot {
            sender: None,
            ready: false,
            supports_files: false,
            rejected_generation: None,
        });
        Box::new(HubBackendFactory {
            hub: self.clone(),
            session_id,
        })
    }

    /// Attach a session's `RdpInputSender` once `RdpClient` is constructed.
    pub fn attach_sender(&self, session_id: u64, sender: RdpInputSender) {
        let mut state = self.lock();
        let slot = state.sessions.entry(session_id).or_insert(SessionSlot {
            sender: None,
            ready: false,
            supports_files: false,
            rejected_generation: None,
        });
        slot.sender = Some(sender);
    }

    /// Remove a closed/disconnected session and fail any streams waiting on it.
    pub fn detach_session(&self, session_id: u64) {
        let mut failed_targets: Vec<(u64, u32)> = Vec::new();
        let mut clear_os = false;
        {
            let mut state = self.lock();
            state.sessions.remove(&session_id);
            let owned_by_dead = matches!(
                &state.owner,
                Owner::Remote { session_id: owner_id, .. } if *owner_id == session_id
            );
            if owned_by_dead {
                state.owner = Owner::None;
                state.generation = state.generation.wrapping_add(1);
                clear_os = true;
                for (_, stream) in state.file_streams.drain() {
                    match stream {
                        PendingFileStream::ForwardToSession {
                            target_session,
                            target_stream_id,
                        } => failed_targets.push((target_session, target_stream_id)),
                        PendingFileStream::LocalWaiter(tx) => {
                            let _ = tx.send(Err(()));
                        }
                    }
                }
                if let Some(fetch) = state.format_fetch.take() {
                    for waiter in fetch.waiters {
                        if let FormatWaiter::Session { target_session } = waiter {
                            self.send_to_locked(
                                &state,
                                target_session,
                                ClipboardMessage::SendFormatData(FormatDataResponse::new_error()),
                            );
                        }
                    }
                }
                state.staging_in_flight = None;
            } else {
                state.file_streams.retain(|_, stream| {
                    !matches!(
                        stream,
                        PendingFileStream::ForwardToSession { target_session, .. }
                        if *target_session == session_id
                    )
                });
            }
        }
        for (target_session, target_stream_id) in failed_targets {
            self.send_to(
                target_session,
                ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(
                    target_stream_id,
                )),
            );
        }
        if clear_os {
            if let Some(os) = &self.inner.os {
                os.clear();
            }
        }
    }

    /// Poll the host OS clipboard (needed on macOS main thread; no-op on Linux).
    pub fn poll_os(&self) {
        if let Some(os) = &self.inner.os {
            os.poll();
        }
    }

    /// Called when an RDP window gains focus; re-advertises a clipboard offer if Windows
    /// previously rejected it while the window was unfocused.
    pub fn on_session_focused(&self, session_id: u64) {
        let msg = {
            let mut state = self.lock();
            let owner_gen = match &state.owner {
                Owner::Remote {
                    session_id: src,
                    generation,
                    ..
                } if *src != session_id => Some(*generation),
                Owner::Local { generation, .. } => Some(*generation),
                _ => None,
            };
            let Some(gen) = owner_gen else {
                return;
            };
            let Some(slot) = state.sessions.get_mut(&session_id) else {
                return;
            };
            if !slot.ready || slot.rejected_generation != Some(gen) {
                return;
            }
            slot.rejected_generation = None;
            let supports_files = slot.supports_files;
            Self::build_offer_message(&state.owner, supports_files)
        };
        if let Some(msg) = msg {
            self.send_to(session_id, msg);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn send_to(&self, session_id: u64, message: ClipboardMessage) {
        let sender = {
            let state = self.lock();
            state
                .sessions
                .get(&session_id)
                .and_then(|slot| slot.sender.clone())
        };
        if let Some(sender) = sender {
            let _ = sender.send_clipboard(message);
        }
    }

    fn send_to_locked(&self, state: &HubState, session_id: u64, message: ClipboardMessage) {
        if let Some(sender) = state
            .sessions
            .get(&session_id)
            .and_then(|slot| slot.sender.clone())
        {
            let _ = sender.send_clipboard(message);
        }
    }

    fn build_offer_message(owner: &Owner, supports_files: bool) -> Option<ClipboardMessage> {
        match owner {
            Owner::None => None,
            Owner::Remote { formats, files, .. } => {
                if !files.is_empty() && supports_files {
                    Some(ClipboardMessage::SendInitiateFileCopy(files.clone()))
                } else {
                    let simple = filter_simple_formats(formats);
                    (!simple.is_empty()).then_some(ClipboardMessage::SendInitiateCopy(simple))
                }
            }
            Owner::Local {
                has_text,
                has_png,
                descriptors,
                ..
            } => {
                if !descriptors.is_empty() && supports_files {
                    Some(ClipboardMessage::SendInitiateFileCopy(descriptors.clone()))
                } else {
                    let mut formats = Vec::new();
                    if *has_text {
                        formats.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
                    }
                    if *has_png {
                        formats.push(ClipboardFormat::new(ClipboardFormatId::CF_DIB));
                        formats.push(ClipboardFormat::new(ClipboardFormatId::CF_DIBV5));
                    }
                    (!formats.is_empty()).then_some(ClipboardMessage::SendInitiateCopy(formats))
                }
            }
        }
    }

    fn broadcast_current_owner(&self, exclude_session: Option<u64>) {
        let targets: Vec<(RdpInputSender, ClipboardMessage)> = {
            let state = self.lock();
            state
                .sessions
                .iter()
                .filter(|(&id, slot)| Some(id) != exclude_session && slot.ready)
                .filter_map(|(_, slot)| {
                    let sender = slot.sender.clone()?;
                    let msg = Self::build_offer_message(&state.owner, slot.supports_files)?;
                    Some((sender, msg))
                })
                .collect()
        };
        for (sender, msg) in targets {
            let _ = sender.send_clipboard(msg);
        }
    }

    // ── CLIPRDR backend callbacks ──────────────────────────────────────────

    fn on_backend_reset(&self, session_id: u64) {
        let mut state = self.lock();
        if let Some(slot) = state.sessions.get_mut(&session_id) {
            slot.ready = false;
            slot.supports_files = false;
            slot.rejected_generation = None;
        }
    }

    fn on_negotiated_capabilities(
        &self,
        session_id: u64,
        capabilities: ClipboardGeneralCapabilityFlags,
    ) {
        let mut state = self.lock();
        if let Some(slot) = state.sessions.get_mut(&session_id) {
            slot.supports_files =
                capabilities.contains(ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED);
        }
        tracing::debug!(session_id, ?capabilities, "CLIPRDR capabilities negotiated");
    }

    fn on_request_format_list(&self, session_id: u64) {
        // During CLIPRDR Initialization, IronRDP expects SendInitiateCopy (not SendInitiateFileCopy).
        // Any active file list is sent right after in `on_ready()`.
        let formats = {
            let state = self.lock();
            match &state.owner {
                Owner::Remote {
                    session_id: src,
                    formats,
                    files,
                    ..
                } if *src != session_id && files.is_empty() => filter_simple_formats(formats),
                Owner::Local {
                    has_text,
                    has_png,
                    descriptors,
                    ..
                } if descriptors.is_empty() => {
                    let mut out = Vec::new();
                    if *has_text {
                        out.push(ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT));
                    }
                    if *has_png {
                        out.push(ClipboardFormat::new(ClipboardFormatId::CF_DIB));
                        out.push(ClipboardFormat::new(ClipboardFormatId::CF_DIBV5));
                    }
                    out
                }
                _ => Vec::new(),
            }
        };
        self.send_to(session_id, ClipboardMessage::SendInitiateCopy(formats));
    }

    fn on_ready(&self, session_id: u64) {
        let offer = {
            let mut state = self.lock();
            if let Some(slot) = state.sessions.get_mut(&session_id) {
                slot.ready = true;
            }
            let supports_files = state
                .sessions
                .get(&session_id)
                .is_some_and(|slot| slot.supports_files);
            match &state.owner {
                Owner::Remote {
                    session_id: src,
                    files,
                    ..
                } if *src != session_id && !files.is_empty() && supports_files => {
                    Some(ClipboardMessage::SendInitiateFileCopy(files.clone()))
                }
                Owner::Local { descriptors, .. } if !descriptors.is_empty() && supports_files => {
                    Some(ClipboardMessage::SendInitiateFileCopy(descriptors.clone()))
                }
                Owner::None => None,
                _ => None,
            }
        };
        if let Some(msg) = offer {
            self.send_to(session_id, msg);
        } else if matches!(self.lock_owner(), Owner::None) {
            // Seed from host OS clipboard on first session ready.
            self.on_os_local_changed();
        }
    }

    fn lock_owner(&self) -> Owner {
        self.lock().owner.clone()
    }

    fn on_format_list_response(&self, session_id: u64, ok: bool) {
        let mut state = self.lock();
        let owner_gen = match &state.owner {
            Owner::Remote {
                session_id: src,
                generation,
                ..
            } if *src != session_id => Some(*generation),
            Owner::Local { generation, .. } => Some(*generation),
            _ => None,
        };
        if let Some(slot) = state.sessions.get_mut(&session_id) {
            slot.rejected_generation = if ok { None } else { owner_gen };
        }
    }

    fn on_remote_copy(&self, session_id: u64, available_formats: &[ClipboardFormat]) {
        let file_group_id = available_formats
            .iter()
            .find(|f| {
                f.name().is_some_and(|name| {
                    name.value()
                        .eq_ignore_ascii_case(ClipboardFormatName::FILE_LIST.value())
                })
            })
            .map(ClipboardFormat::id);

        let has_text = available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT);
        let has_dibv5 = available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_DIBV5);
        let has_dib = available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_DIB);
        let has_image = has_dibv5 || has_dib;

        let has_png_format = named_format_id(available_formats, "PNG").is_some();
        if file_group_id.is_none() && !has_text && !has_image && !has_png_format {
            tracing::debug!(session_id, "Remote copy had no text/image/file formats");
            return;
        }

        let generation = {
            let mut state = self.lock();
            state.generation = state.generation.wrapping_add(1);
            let generation = state.generation;
            state.owner = Owner::Remote {
                session_id,
                generation,
                formats: available_formats.to_vec(),
                files: Vec::new(),
                clip_data_id: None,
                staged_roots: None,
                cache: HashMap::new(),
            };
            state.staging_in_flight = None;
            if file_group_id.is_some() {
                state
                    .pending_file_list_fetches
                    .push_back((session_id, generation));
            }
            generation
        };

        if let Some(file_fmt_id) = file_group_id {
            tracing::info!(session_id, generation, "Remote file copy detected; fetching file list");
            // Fetch FileGroupDescriptorW metadata right away so we can announce the files to
            // all other RDP windows AND the host OS clipboard.
            self.send_to(session_id, ClipboardMessage::SendInitiatePaste(file_fmt_id));
            return;
        }

        // Plain text and/or image copy: broadcast to sibling RDP windows & offer on OS clipboard.
        tracing::info!(
            session_id,
            generation,
            has_text,
            has_image = has_image || has_png_format,
            "Remote text/image copy detected"
        );
        self.broadcast_current_owner(Some(session_id));

        if let Some(os) = &self.inner.os {
            if os.supports_delayed_render() {
                let mut mimes = Vec::new();
                if has_text {
                    mimes.push(MIME_TEXT.to_owned());
                    mimes.push(MIME_TEXT_PLAIN.to_owned());
                }
                if has_image || has_png_format {
                    mimes.push(MIME_PNG.to_owned());
                }
                if !mimes.is_empty() {
                    if let Err(error) = os.offer(&mimes, generation) {
                        tracing::warn!(%error, "Could not advertise remote text/image on OS clipboard");
                    } else {
                        self.lock().os_offer_generation = Some(generation);
                    }
                }
            } else {
                // macOS NSPasteboard eager sync for text/image.
                let fmt = if has_text {
                    ClipboardFormatId::CF_UNICODETEXT
                } else if let Some(png_id) = named_format_id(available_formats, "PNG") {
                    png_id
                } else if has_dibv5 {
                    ClipboardFormatId::CF_DIBV5
                } else {
                    ClipboardFormatId::CF_DIB
                };
                self.request_remote_format(
                    session_id,
                    generation,
                    fmt,
                    FormatWaiter::EagerOs {
                        generation,
                        format: fmt,
                    },
                );
            }
        }
    }

    fn on_remote_file_list(
        &self,
        session_id: u64,
        files: &[FileDescriptor],
        clip_data_id: Option<u32>,
    ) {
        let generation = {
            let mut state = self.lock();
            let Some(fetch_idx) = state
                .pending_file_list_fetches
                .iter()
                .position(|(sid, _)| *sid == session_id)
            else {
                tracing::debug!(session_id, "Ignoring file list with no matching fetch");
                return;
            };
            let (_, fetch_generation) = state
                .pending_file_list_fetches
                .remove(fetch_idx)
                .expect("pending file list fetch");
            let Owner::Remote {
                session_id: owner_id,
                generation,
                files: stored_files,
                clip_data_id: stored_lock,
                ..
            } = &mut state.owner
            else {
                return;
            };
            if *owner_id != session_id || *generation != fetch_generation {
                tracing::debug!(
                    session_id,
                    fetch_generation,
                    owner_generation = *generation,
                    "Ignoring stale remote file list"
                );
                return;
            }
            *stored_files = files.to_vec();
            *stored_lock = clip_data_id;
            *generation
        };

        // Virtual clipboard files, especially images from Snipping Tool / browsers, often
        // advertise size 0. Publishing that descriptor makes every paste target create an
        // empty file. Resolve the real SIZE on a worker so this CLIPRDR thread can still
        // receive the responses.
        if files.iter().any(file_needs_size_query) {
            tracing::info!(
                session_id,
                generation,
                file_count = files.len(),
                "Remote file list has unknown sizes; querying SIZE before paste"
            );
            let hub = self.clone();
            let files_owned = files.to_vec();
            let _ = std::thread::Builder::new()
                .name("linuxrdp-clip-size".into())
                .spawn(move || {
                    let resolved = hub.resolve_remote_file_sizes(
                        session_id,
                        generation,
                        files_owned,
                        clip_data_id,
                    );
                    hub.publish_remote_file_list(session_id, generation, resolved, clip_data_id);
                });
            return;
        }

        self.publish_remote_file_list(session_id, generation, files.to_vec(), clip_data_id);
    }

    fn publish_remote_file_list(
        &self,
        session_id: u64,
        generation: u64,
        files: Vec<FileDescriptor>,
        clip_data_id: Option<u32>,
    ) {
        {
            let mut state = self.lock();
            let Owner::Remote {
                session_id: owner_id,
                generation: owner_generation,
                files: stored_files,
                clip_data_id: stored_lock,
                ..
            } = &mut state.owner
            else {
                return;
            };
            if *owner_id != session_id || *owner_generation != generation {
                return;
            }
            *stored_files = files.clone();
            *stored_lock = clip_data_id;
        }

        let total_bytes: u64 = files
            .iter()
            .filter_map(|f| f.file_size)
            .fold(0u64, u64::saturating_add);
        let (has_text, has_image) = {
            let state = self.lock();
            match &state.owner {
                Owner::Remote { formats, .. } => (
                    formats
                        .iter()
                        .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT),
                    remote_formats_have_image(formats),
                ),
                _ => (false, false),
            }
        };

        tracing::info!(
            session_id,
            generation,
            file_count = files.len(),
            total_bytes,
            ?clip_data_id,
            "Broadcasting remote file list to sibling RDP sessions and OS clipboard"
        );

        // 1. Immediately announce to every other connected RDP window/tab (zero-disk streaming!).
        self.broadcast_current_owner(Some(session_id));

        // 2. Offer on the host OS clipboard (delayed rendering on Linux; eager staging on macOS
        //    if within MAC_EAGER_STAGE_MAX_BYTES). Also advertise PNG when the remote copy
        //    included an image, so pasting into a folder is not the only path.
        if let Some(os) = &self.inner.os {
            if os.supports_delayed_render() {
                let mut mimes = vec![MIME_GNOME_FILES.to_owned(), MIME_URI_LIST.to_owned()];
                if has_text {
                    mimes.push(MIME_TEXT.to_owned());
                    mimes.push(MIME_TEXT_PLAIN.to_owned());
                }
                if has_image {
                    mimes.push(MIME_PNG.to_owned());
                }
                if let Err(error) = os.offer(&mimes, generation) {
                    tracing::warn!(%error, "Could not advertise remote files on Linux clipboard");
                } else {
                    self.lock().os_offer_generation = Some(generation);
                }
            } else if !files.is_empty() && total_bytes <= MAC_EAGER_STAGE_MAX_BYTES {
                let hub = self.clone();
                let files_owned = files.clone();
                let _ = std::thread::Builder::new()
                    .name("linuxrdp-clip-mac-stage".into())
                    .spawn(move || {
                        if let Ok(roots) =
                            hub.stage_remote_files(session_id, generation, &files_owned, clip_data_id)
                        {
                            let still_owner = matches!(
                                &hub.lock().owner,
                                Owner::Remote { generation: g, .. } if *g == generation
                            );
                            if still_owner {
                                if let Some(os) = &hub.inner.os {
                                    let _ = os.write_eager(EagerOsContent::Files(roots));
                                }
                            }
                        }
                    });
            }
        }
    }

    fn resolve_remote_file_sizes(
        &self,
        session_id: u64,
        generation: u64,
        mut files: Vec<FileDescriptor>,
        clip_data_id: Option<u32>,
    ) -> Vec<FileDescriptor> {
        for (idx, desc) in files.iter_mut().enumerate() {
            if !file_needs_size_query(desc) {
                continue;
            }
            let still_current = matches!(
                &self.lock().owner,
                Owner::Remote { session_id: sid, generation: g, .. }
                    if *sid == session_id && *g == generation
            );
            if !still_current {
                return files;
            }
            match self.request_remote_file_chunk(
                session_id,
                i32::try_from(idx).unwrap_or(i32::MAX),
                FileContentsFlags::SIZE,
                0,
                8,
                clip_data_id,
            ) {
                Ok(bytes) => {
                    if let Some(size) = parse_size_response(&bytes) {
                        desc.file_size = Some(size);
                    }
                }
                Err(error) => {
                    tracing::warn!(idx, %error, "Could not query remote clipboard file size");
                }
            }
        }

        if files.len() == 1 && file_needs_size_query(&files[0]) {
            if let Some(png) = self.fetch_remote_image_png(session_id, generation) {
                files[0].file_size = Some(png.len() as u64);
                if let Ok(path) = self.stage_image_png(generation, &files[0], &png) {
                    let mut state = self.lock();
                    if let Owner::Remote {
                        generation: g,
                        staged_roots,
                        ..
                    } = &mut state.owner
                    {
                        if *g == generation {
                            *staged_roots = Some(vec![path]);
                        }
                    }
                }
            }
        }
        files
    }

    fn on_format_data_request(&self, target_session: u64, request: FormatDataRequest) {
        let format = request.format;
        enum Action {
            Reply(FormatDataResponse<'static>),
            FetchFromRemote { source: u64, generation: u64 },
            ReadFromOs,
        }

        let action = {
            let state = self.lock();
            match &state.owner {
                Owner::Remote {
                    session_id: source,
                    generation,
                    cache,
                    ..
                } => {
                    if let Some(cached) = cache.get(&format) {
                        Action::Reply(FormatDataResponse::new_data(cached.clone()).into_owned())
                    } else {
                        // Includes source == target so a stolen Windows clipboard can still
                        // round-trip format data through the original session.
                        Action::FetchFromRemote {
                            source: *source,
                            generation: *generation,
                        }
                    }
                }
                Owner::Local { .. } => Action::ReadFromOs,
                _ => Action::Reply(FormatDataResponse::new_error()),
            }
        };

        match action {
            Action::Reply(resp) => {
                self.send_to(target_session, ClipboardMessage::SendFormatData(resp));
            }
            Action::FetchFromRemote { source, generation } => {
                self.request_remote_format(
                    source,
                    generation,
                    format,
                    FormatWaiter::Session { target_session },
                );
            }
            Action::ReadFromOs => {
                let hub = self.clone();
                let _ = std::thread::Builder::new()
                    .name("linuxrdp-clip-osread".into())
                    .spawn(move || {
                        let resp = hub.render_local_format(format);
                        hub.send_to(target_session, ClipboardMessage::SendFormatData(resp));
                    });
            }
        }
    }

    fn request_remote_format(
        &self,
        source_session: u64,
        generation: u64,
        format: ClipboardFormatId,
        waiter: FormatWaiter,
    ) {
        let send_now = {
            let mut state = self.lock();
            if let Some(pending) = &mut state.format_fetch {
                if pending.source_session == source_session
                    && pending.generation == generation
                    && pending.format == format
                {
                    pending.waiters.push(waiter);
                    false
                } else {
                    // Replace stale fetch.
                    state.format_fetch = Some(PendingFormatFetch {
                        source_session,
                        generation,
                        format,
                        waiters: vec![waiter],
                    });
                    true
                }
            } else {
                state.format_fetch = Some(PendingFormatFetch {
                    source_session,
                    generation,
                    format,
                    waiters: vec![waiter],
                });
                true
            }
        };
        if send_now {
            self.send_to(source_session, ClipboardMessage::SendInitiatePaste(format));
        }
    }

    fn on_format_data_response(&self, source_session: u64, response: FormatDataResponse<'_>) {
        let raw_data = (!response.is_error() && response.data().len() <= MAX_OS_CLIPBOARD_BYTES)
            .then(|| response.data().to_vec());

        // FileGroupDescriptorW failures are delivered here instead of on_remote_file_list.
        {
            let mut state = self.lock();
            if let Some(idx) = state
                .pending_file_list_fetches
                .iter()
                .position(|(sid, _)| *sid == source_session)
            {
                if response.is_error() {
                    let (session_id, generation) = state
                        .pending_file_list_fetches
                        .remove(idx)
                        .expect("pending file list fetch");
                    tracing::warn!(session_id, generation, "Remote file list fetch failed");
                    drop(state);
                    self.fallback_remote_file_list_to_simple_formats(session_id, generation);
                    return;
                }
            }
        }

        let pending = {
            let mut state = self.lock();
            let matches = state
                .format_fetch
                .as_ref()
                .is_some_and(|p| p.source_session == source_session);
            if !matches {
                return;
            }
            let pending = state.format_fetch.take();
            if let (Some(pending), Some(data)) = (&pending, &raw_data) {
                if let Owner::Remote {
                    generation, cache, ..
                } = &mut state.owner
                {
                    if *generation == pending.generation {
                        cache.insert(pending.format, data.clone());
                    }
                }
            }
            pending
        };

        let Some(pending) = pending else {
            return;
        };

        for waiter in pending.waiters {
            match waiter {
                FormatWaiter::Session { target_session } => {
                    let resp = match &raw_data {
                        Some(data) => FormatDataResponse::new_data(data.clone()).into_owned(),
                        None => FormatDataResponse::new_error(),
                    };
                    self.send_to(target_session, ClipboardMessage::SendFormatData(resp));
                }
                FormatWaiter::OsPaste {
                    generation,
                    format,
                    request,
                } => {
                    if request.generation() != generation {
                        request.finish(None);
                        continue;
                    }
                    let decoded = raw_data
                        .as_deref()
                        .and_then(|bytes| decode_remote_format_for_os(format, bytes));
                    if decoded.as_ref().is_none_or(|bytes| bytes.is_empty()) {
                        tracing::warn!(?format, "Remote clipboard image/text decode produced no data");
                    }
                    request.finish(decoded.filter(|bytes| !bytes.is_empty()));
                }
                FormatWaiter::EagerOs { generation, format } => {
                    let still_current = matches!(
                        &self.lock().owner,
                        Owner::Remote { generation: g, .. } if *g == generation
                    );
                    if !still_current {
                        continue;
                    }
                    if let (Some(os), Some(bytes)) = (&self.inner.os, raw_data.as_deref()) {
                        match format {
                            ClipboardFormatId::CF_UNICODETEXT => {
                                if let Some(utf8) = decode_rdp_format_for_os(format, bytes) {
                                    if let Ok(text) = String::from_utf8(utf8) {
                                        let _ = os.write_eager(EagerOsContent::Text(text));
                                    }
                                }
                            }
                            _ => {
                                if let Some(png) = decode_remote_image_bytes(format, bytes, None) {
                                    let _ = os.write_eager(EagerOsContent::Png(png));
                                }
                            }
                        }
                    }
                }
                FormatWaiter::LocalWaiter(tx) => {
                    let _ = tx.send(raw_data.clone());
                }
            }
        }
    }

    fn on_file_contents_request(&self, target_session: u64, request: FileContentsRequest) {
        let req_stream_id = request.stream_id;

        let dispatch = {
            let mut state = self.lock();
            match state.owner.clone() {
                Owner::Remote {
                    session_id: source_session,
                    generation,
                    clip_data_id,
                    files,
                    staged_roots,
                    ..
                } if (request.index as usize) < files.len() => {
                    // A synthesized clipboard image is already on disk. Serve that instead of
                    // forwarding RANGE requests to a virtual source file that reported size 0.
                    if files.len() == 1 {
                        if let Some(path) = staged_roots.as_ref().and_then(|roots| roots.first()) {
                            FileContentsDispatch::ReadLocal(LocalReadJob {
                                target_session,
                                generation,
                                index: 0,
                                entry: LocalFileEntry {
                                    path: path.clone(),
                                    is_dir: false,
                                    size: files[0].file_size.unwrap_or(0),
                                },
                                request,
                            })
                        } else {
                            forward_remote_file_request(
                                &mut state,
                                source_session,
                                clip_data_id,
                                &files,
                                target_session,
                                request,
                            )
                        }
                    } else {
                        forward_remote_file_request(
                            &mut state,
                            source_session,
                            clip_data_id,
                            &files,
                            target_session,
                            request,
                        )
                    }
                }
                Owner::Local {
                    generation, files, ..
                } => {
                    let idx = request.index as usize;
                    if let Some(entry) = files.get(idx).cloned() {
                        FileContentsDispatch::ReadLocal(LocalReadJob {
                            target_session,
                            generation,
                            index: idx,
                            entry,
                            request,
                        })
                    } else {
                        FileContentsDispatch::Error
                    }
                }
                _ => FileContentsDispatch::Error,
            }
        };

        match dispatch {
            FileContentsDispatch::Forward {
                source_session,
                forwarded,
            } => {
                self.send_to(
                    source_session,
                    ClipboardMessage::SendFileContentsRequest(forwarded),
                );
            }
            FileContentsDispatch::EmptyRange => {
                self.send_to(
                    target_session,
                    ClipboardMessage::SendFileContentsResponse(
                        FileContentsResponse::new_data_response(req_stream_id, Vec::new()),
                    ),
                );
            }
            FileContentsDispatch::ReadLocal(job) => {
                if self.inner.local_reader_tx.send(job).is_err() {
                    self.send_to(
                        target_session,
                        ClipboardMessage::SendFileContentsResponse(
                            FileContentsResponse::new_error(req_stream_id),
                        ),
                    );
                }
            }
            FileContentsDispatch::Error => {
                self.send_to(
                    target_session,
                    ClipboardMessage::SendFileContentsResponse(FileContentsResponse::new_error(
                        req_stream_id,
                    )),
                );
            }
        }
    }

    fn on_file_contents_response(&self, _source_session: u64, response: FileContentsResponse<'_>) {
        let pending = {
            let mut state = self.lock();
            state.file_streams.remove(&response.stream_id())
        };
        let Some(pending) = pending else {
            return;
        };
        match pending {
            PendingFileStream::ForwardToSession {
                target_session,
                target_stream_id,
            } => {
                let out = if response.is_error() {
                    FileContentsResponse::new_error(target_stream_id)
                } else {
                    FileContentsResponse::new_data_response(
                        target_stream_id,
                        response.data().to_vec(),
                    )
                };
                self.send_to(
                    target_session,
                    ClipboardMessage::SendFileContentsResponse(out),
                );
            }
            PendingFileStream::LocalWaiter(tx) => {
                let res = if response.is_error() {
                    Err(())
                } else {
                    Ok(response.data().to_vec())
                };
                let _ = tx.send(res);
            }
        }
    }

    // ── Host OS clipboard events ───────────────────────────────────────────

    fn on_os_local_changed(&self) {
        let Some(os) = &self.inner.os else {
            return;
        };
        if os.is_owner() {
            return;
        }
        let mimes = os.mime_types();
        let has_files_mime = mimes
            .iter()
            .any(|m| m == MIME_GNOME_FILES || m == MIME_URI_LIST);
        let has_text = mimes
            .iter()
            .any(|m| m.split(';').next() == Some("text/plain"));
        let has_png = mimes.iter().any(|m| m == MIME_PNG);

        // Read local file list if present (Ubuntu Files or macOS Finder).
        let local_paths = if let Some(paths) = os.read_file_paths() {
            paths
        } else if has_files_mime {
            read_linux_file_paths(os)
        } else {
            Vec::new()
        };

        // Ignore echoes of files we ourselves staged for delayed rendering. Treating those
        // as a fresh local copy re-advertises onto the source RDP session and breaks
        // Explorer-to-Explorer paste on the remote PC.
        if !local_paths.is_empty() && local_paths.iter().all(|path| is_hub_staging_path(path)) {
            tracing::debug!("Ignoring OS clipboard echo of LinuxRDP staged files");
            return;
        }

        let (files, descriptors) = if !local_paths.is_empty() {
            collect_local_file_descriptors(&local_paths)
        } else {
            (Vec::new(), Vec::new())
        };

        if descriptors.is_empty() && !has_text && !has_png {
            return;
        }

        {
            let mut state = self.lock();
            // A delayed TARGETS read can complete after a remote copy and look like a local
            // change. Don't let that steal a live remote file clipboard.
            if matches!(state.owner, Owner::Remote { .. })
                && descriptors.is_empty()
                && !has_text
                && !has_png
                && state.os_offer_generation.is_some()
            {
                tracing::debug!("Ignoring OS clipboard change while remote files are offered");
                return;
            }
            state.generation = state.generation.wrapping_add(1);
            let generation = state.generation;
            state.owner = Owner::Local {
                generation,
                has_text,
                has_png,
                files,
                descriptors,
            };
            state.staging_in_flight = None;
            state.os_offer_generation = None;
        }

        self.broadcast_current_owner(None);
    }

    fn fallback_remote_file_list_to_simple_formats(&self, session_id: u64, generation: u64) {
        let formats = {
            let mut state = self.lock();
            let Owner::Remote {
                session_id: owner_id,
                generation: owner_generation,
                formats,
                files,
                ..
            } = &mut state.owner
            else {
                return;
            };
            if *owner_id != session_id || *owner_generation != generation {
                return;
            }
            files.clear();
            formats.clone()
        };
        if remote_formats_have_image(&formats)
            || formats
                .iter()
                .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT)
        {
            tracing::info!(
                session_id,
                generation,
                "Falling back to text/image clipboard after file list failure"
            );
            self.broadcast_current_owner(Some(session_id));
            if let Some(os) = &self.inner.os {
                if os.supports_delayed_render() {
                    let mut mimes = Vec::new();
                    if formats
                        .iter()
                        .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT)
                    {
                        mimes.push(MIME_TEXT.to_owned());
                        mimes.push(MIME_TEXT_PLAIN.to_owned());
                    }
                    if remote_formats_have_image(&formats) {
                        mimes.push(MIME_PNG.to_owned());
                    }
                    if !mimes.is_empty() {
                        if os.offer(&mimes, generation).is_ok() {
                            self.lock().os_offer_generation = Some(generation);
                        }
                    }
                }
            }
        }
    }

    fn fetch_remote_format_blocking(
        &self,
        session_id: u64,
        generation: u64,
        format: ClipboardFormatId,
    ) -> Option<Vec<u8>> {
        if let Owner::Remote {
            generation: g,
            cache,
            ..
        } = &self.lock().owner
        {
            if *g == generation {
                if let Some(cached) = cache.get(&format) {
                    return Some(cached.clone());
                }
            }
        }
        let (tx, rx) = mpsc::channel();
        self.request_remote_format(
            session_id,
            generation,
            format,
            FormatWaiter::LocalWaiter(tx),
        );
        rx.recv_timeout(FORMAT_PASTE_TIMEOUT).ok().flatten()
    }

    fn fetch_remote_image_png(&self, session_id: u64, generation: u64) -> Option<Vec<u8>> {
        let (formats, png_format) = {
            let state = self.lock();
            match &state.owner {
                Owner::Remote {
                    session_id: sid,
                    generation: g,
                    formats,
                    ..
                } if *sid == session_id && *g == generation => {
                    (formats.clone(), named_format_id(formats, "PNG"))
                }
                _ => return None,
            }
        };
        if let Some(png_id) = png_format {
            if let Some(data) = self.fetch_remote_format_blocking(session_id, generation, png_id) {
                if looks_like_png(&data) {
                    return Some(data);
                }
            }
        }
        for format in [
            ClipboardFormatId::CF_DIBV5,
            ClipboardFormatId::CF_DIB,
        ] {
            if formats.iter().any(|f| f.id() == format) {
                if let Some(data) = self.fetch_remote_format_blocking(session_id, generation, format)
                {
                    if let Some(png) = remote_dib_to_png(format, &data) {
                        return Some(png);
                    }
                }
            }
        }
        None
    }

    fn stage_image_png(
        &self,
        generation: u64,
        desc: &FileDescriptor,
        png: &[u8],
    ) -> Result<PathBuf, String> {
        let base_dir = staging_root_dir().join(format!("transfer-{generation}"));
        fs::create_dir_all(&base_dir).map_err(|e| format!("create staging dir: {e}"))?;
        let name = sanitize_descriptor_path(desc)
            .and_then(|p| p.file_name().map(|n| n.to_os_string()))
            .unwrap_or_else(|| "clipboard-image.png".into());
        let mut dest = base_dir.join(name);
        if dest.extension().is_none() {
            dest.set_extension("png");
        }
        fs::write(&dest, png).map_err(|e| format!("write staged image: {e}"))?;
        tracing::info!(
            generation,
            bytes = png.len(),
            path = %dest.display(),
            "Staged remote clipboard image as a local file"
        );
        Ok(dest)
    }

    fn on_os_paste_request(&self, request: OsPasteRequest) {
        let mime = request.mime_type().to_owned();
        let req_gen = request.generation();

        if mime == MIME_URI_LIST || mime == MIME_GNOME_FILES {
            self.handle_os_file_paste(request);
            return;
        }

        let (source_session, format, cached) = {
            let state = self.lock();
            let Owner::Remote {
                session_id,
                generation,
                formats,
                cache,
                ..
            } = &state.owner
            else {
                request.finish(None);
                return;
            };
            if *generation != req_gen {
                request.finish(None);
                return;
            }
            let has = |id| formats.iter().any(|f| f.id() == id);
            let png_format = named_format_id(formats, "PNG");
            let fmt = if mime.split(';').next() == Some("text/plain")
                && has(ClipboardFormatId::CF_UNICODETEXT)
            {
                ClipboardFormatId::CF_UNICODETEXT
            } else if mime == MIME_PNG {
                if let Some(png_id) = png_format {
                    png_id
                } else if has(ClipboardFormatId::CF_DIBV5) {
                    ClipboardFormatId::CF_DIBV5
                } else if has(ClipboardFormatId::CF_DIB) {
                    ClipboardFormatId::CF_DIB
                } else {
                    request.finish(None);
                    return;
                }
            } else {
                request.finish(None);
                return;
            };
            (*session_id, fmt, cache.get(&fmt).cloned())
        };

        if let Some(raw) = cached {
            request.finish(decode_remote_format_for_os(format, &raw));
            return;
        }

        let _ = FORMAT_PASTE_TIMEOUT;
        self.request_remote_format(
            source_session,
            req_gen,
            format,
            FormatWaiter::OsPaste {
                generation: req_gen,
                format,
                request,
            },
        );
    }

    fn handle_os_file_paste(&self, request: OsPasteRequest) {
        let req_gen = request.generation();
        let stage_job = {
            let mut state = self.lock();
            let job = match &state.owner {
                Owner::Remote {
                    session_id,
                    generation,
                    files,
                    clip_data_id,
                    staged_roots,
                    ..
                } if *generation == req_gen && !files.is_empty() => {
                    if let Some(roots) = staged_roots {
                        let bytes = format_os_file_payload(request.mime_type(), roots);
                        request.finish(Some(bytes));
                        return;
                    }
                    (*session_id, *generation, files.clone(), *clip_data_id)
                }
                _ => {
                    request.finish(None);
                    return;
                }
            };
            if let Some((in_flight_gen, waiters)) = &mut state.staging_in_flight {
                if *in_flight_gen == req_gen {
                    waiters.push(request);
                    return;
                }
            }
            state.staging_in_flight = Some((req_gen, vec![request]));
            job
        };

        let hub = self.clone();
        let (source_session, generation, files, clip_data_id) = stage_job;
        let _ = std::thread::Builder::new()
            .name("linuxrdp-clip-stage".into())
            .spawn(move || {
                let result = hub.stage_remote_files(source_session, generation, &files, clip_data_id);
                let waiters = {
                    let mut state = hub.lock();
                    if let Ok(roots) = &result {
                        if let Owner::Remote {
                            generation: g,
                            staged_roots,
                            ..
                        } = &mut state.owner
                        {
                            if *g == generation {
                                *staged_roots = Some(roots.clone());
                            }
                        }
                    }
                    state
                        .staging_in_flight
                        .take()
                        .map(|(_, waiters)| waiters)
                        .unwrap_or_default()
                };
                match result {
                    Ok(roots) => {
                        for req in waiters {
                            let bytes = format_os_file_payload(req.mime_type(), &roots);
                            req.finish(Some(bytes));
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "Failed to stage remote RDP files for OS paste");
                        for req in waiters {
                            req.finish(None);
                        }
                    }
                }
            });
    }

    fn request_remote_file_chunk(
        &self,
        source_session: u64,
        index: i32,
        flags: FileContentsFlags,
        position: u64,
        requested_size: u32,
        clip_data_id: Option<u32>,
    ) -> Result<Vec<u8>, String> {
        let (tx, rx) = mpsc::channel();
        let stream_id = {
            let mut state = self.lock();
            let id = state.next_stream_id;
            state.next_stream_id = state.next_stream_id.wrapping_add(1).max(1);
            state.file_streams.insert(id, PendingFileStream::LocalWaiter(tx));
            id
        };
        let req = FileContentsRequest {
            stream_id,
            index,
            flags,
            position,
            requested_size,
            data_id: clip_data_id,
        };
        self.send_to(source_session, ClipboardMessage::SendFileContentsRequest(req));
        match rx.recv_timeout(STAGE_CHUNK_TIMEOUT) {
            Ok(Ok(bytes)) => Ok(bytes),
            Ok(Err(())) => Err("remote peer returned a file transfer error".into()),
            Err(_) => {
                self.lock().file_streams.remove(&stream_id);
                Err("remote file chunk timed out".into())
            }
        }
    }

    fn stage_remote_files(
        &self,
        source_session: u64,
        generation: u64,
        files: &[FileDescriptor],
        clip_data_id: Option<u32>,
    ) -> Result<Vec<PathBuf>, String> {
        let base_dir = staging_root_dir().join(format!("transfer-{generation}"));
        let _ = fs::remove_dir_all(&base_dir);
        fs::create_dir_all(&base_dir).map_err(|e| format!("create staging dir: {e}"))?;

        let mut top_level: Vec<PathBuf> = Vec::new();
        for (idx, desc) in files.iter().enumerate() {
            let rel = sanitize_descriptor_path(desc)
                .ok_or_else(|| format!("unsafe remote path: {:?}", desc.name))?;
            let dest = base_dir.join(&rel);
            if let Some(first_comp) = rel.components().next() {
                let top = base_dir.join(first_comp.as_os_str());
                if !top_level.contains(&top) {
                    top_level.push(top);
                }
            }
            let is_dir = desc
                .attributes
                .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY));
            if is_dir {
                fs::create_dir_all(&dest).map_err(|e| format!("create dir {:?}: {e}", dest))?;
                continue;
            }
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("create parent {:?}: {e}", parent))?;
            }
            let size_bytes = self.request_remote_file_chunk(
                source_session,
                i32::try_from(idx).map_err(|_| "file index overflow")?,
                FileContentsFlags::SIZE,
                0,
                8,
                clip_data_id,
            )?;
            let mut size = parse_size_response(&size_bytes).or(desc.file_size.filter(|s| *s > 0));
            if size.unwrap_or(0) == 0 {
                if files.len() == 1 {
                    if let Some(png) = self.fetch_remote_image_png(source_session, generation) {
                        fs::write(&dest, &png)
                            .map_err(|e| format!("write staged image {:?}: {e}", dest))?;
                        continue;
                    }
                }
                // Unknown size: keep requesting RANGE until the source returns a short chunk.
                size = None;
            }
            let mut out = File::create(&dest).map_err(|e| format!("create {:?}: {e}", dest))?;
            let mut offset = 0u64;
            loop {
                if let Some(known) = size {
                    if offset >= known {
                        break;
                    }
                }
                let want = match size {
                    Some(known) => (known - offset).min(u64::from(STAGE_CHUNK_BYTES)) as u32,
                    None => STAGE_CHUNK_BYTES,
                };
                let chunk = self.request_remote_file_chunk(
                    source_session,
                    i32::try_from(idx).map_err(|_| "file index overflow")?,
                    FileContentsFlags::RANGE,
                    offset,
                    want,
                    clip_data_id,
                )?;
                if chunk.is_empty() {
                    break;
                }
                out.write_all(&chunk)
                    .map_err(|e| format!("write {:?}: {e}", dest))?;
                offset += chunk.len() as u64;
                if chunk.len() < want as usize {
                    break;
                }
            }
            if offset == 0 {
                tracing::warn!(?dest, "Remote clipboard file staged with zero bytes");
            }
            out.flush().map_err(|e| format!("flush {:?}: {e}", dest))?;
        }
        tracing::info!(
            generation,
            count = top_level.len(),
            dir = %base_dir.display(),
            "Staged remote RDP files for local OS paste"
        );
        Ok(top_level)
    }

    fn render_local_format(&self, format: ClipboardFormatId) -> FormatDataResponse<'static> {
        let Some(os) = &self.inner.os else {
            return FormatDataResponse::new_error();
        };
        let mime = match format {
            ClipboardFormatId::CF_UNICODETEXT => MIME_TEXT,
            ClipboardFormatId::CF_DIB | ClipboardFormatId::CF_DIBV5 => MIME_PNG,
            _ => return FormatDataResponse::new_error(),
        };
        let Ok(Some(bytes)) = os.read(mime) else {
            return FormatDataResponse::new_error();
        };
        if bytes.len() > MAX_OS_CLIPBOARD_BYTES {
            return FormatDataResponse::new_error();
        }
        match format {
            ClipboardFormatId::CF_UNICODETEXT => match std::str::from_utf8(&bytes) {
                Ok(text) => FormatDataResponse::new_unicode_string(text).into_owned(),
                Err(_) => FormatDataResponse::new_error(),
            },
            ClipboardFormatId::CF_DIB => match bitmap::png_to_cf_dib(&bytes) {
                Ok(dib) => FormatDataResponse::new_data(dib).into_owned(),
                Err(_) => FormatDataResponse::new_error(),
            },
            ClipboardFormatId::CF_DIBV5 => match bitmap::png_to_cf_dibv5(&bytes) {
                Ok(dibv5) => FormatDataResponse::new_data(dibv5).into_owned(),
                Err(_) => FormatDataResponse::new_error(),
            },
            _ => FormatDataResponse::new_error(),
        }
    }
}

// ── Per-session IronRDP CliprdrBackend ─────────────────────────────────────

struct HubBackendFactory {
    hub: ClipboardHub,
    session_id: u64,
}

impl CliprdrBackendFactory for HubBackendFactory {
    fn build_cliprdr_backend(&self) -> Box<dyn CliprdrBackend> {
        self.hub.on_backend_reset(self.session_id);
        Box::new(HubCliprdrBackend {
            hub: self.hub.clone(),
            session_id: self.session_id,
        })
    }
}

#[derive(Debug)]
struct HubCliprdrBackend {
    hub: ClipboardHub,
    session_id: u64,
}

impl_as_any!(HubCliprdrBackend);

impl CliprdrBackend for HubCliprdrBackend {
    fn temporary_directory(&self) -> &str {
        ".cliprdr"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::CAN_LOCK_CLIPDATA
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        self.hub.on_ready(self.session_id);
    }

    fn on_request_format_list(&mut self) {
        self.hub.on_request_format_list(self.session_id);
    }

    fn on_format_list_response(&mut self, ok: bool) {
        self.hub.on_format_list_response(self.session_id, ok);
    }

    fn on_process_negotiated_capabilities(
        &mut self,
        capabilities: ClipboardGeneralCapabilityFlags,
    ) {
        self.hub
            .on_negotiated_capabilities(self.session_id, capabilities);
    }

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        self.hub.on_remote_copy(self.session_id, available_formats);
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.hub.on_format_data_request(self.session_id, request);
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        self.hub.on_format_data_response(self.session_id, response);
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.hub.on_file_contents_request(self.session_id, request);
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        self.hub.on_file_contents_response(self.session_id, response);
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], clip_data_id: Option<u32>) {
        self.hub
            .on_remote_file_list(self.session_id, files, clip_data_id);
    }

    fn on_lock(&mut self, _data_id: LockDataId) {}

    fn on_unlock(&mut self, _data_id: LockDataId) {}
}

// ── Local file reader worker ───────────────────────────────────────────────

fn run_local_file_reader(hub: ClipboardHub, rx: mpsc::Receiver<LocalReadJob>) {
    let mut cached_open: Option<(u64, usize, File)> = None;
    while let Ok(job) = rx.recv() {
        let req = job.request;
        let resp = if req.flags.contains(FileContentsFlags::SIZE) {
            if job.entry.is_dir {
                FileContentsResponse::new_size_response(req.stream_id, 0)
            } else {
                match fs::metadata(&job.entry.path) {
                    Ok(meta) => FileContentsResponse::new_size_response(req.stream_id, meta.len()),
                    Err(_) => FileContentsResponse::new_size_response(req.stream_id, job.entry.size),
                }
            }
        } else if req.flags.contains(FileContentsFlags::RANGE) {
            if job.entry.is_dir {
                FileContentsResponse::new_data_response(req.stream_id, Vec::new())
            } else {
                let reuse = cached_open
                    .as_ref()
                    .is_some_and(|(g, i, _)| *g == job.generation && *i == job.index);
                if !reuse {
                    cached_open = File::open(&job.entry.path)
                        .ok()
                        .map(|file| (job.generation, job.index, file));
                }
                if let Some((_, _, file)) = &mut cached_open {
                    let want = (req.requested_size as usize).min(MAX_LOCAL_CHUNK_BYTES);
                    let mut buf = vec![0u8; want];
                    match file.seek(SeekFrom::Start(req.position)) {
                        Ok(_) => match read_up_to(file, &mut buf) {
                            Ok(n) => {
                                buf.truncate(n);
                                FileContentsResponse::new_data_response(req.stream_id, buf)
                            }
                            Err(_) => FileContentsResponse::new_error(req.stream_id),
                        },
                        Err(_) => FileContentsResponse::new_error(req.stream_id),
                    }
                } else {
                    FileContentsResponse::new_error(req.stream_id)
                }
            }
        } else {
            FileContentsResponse::new_error(req.stream_id)
        };
        hub.send_to(
            job.target_session,
            ClipboardMessage::SendFileContentsResponse(resp),
        );
    }
}

fn read_up_to(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

// ── Helpers: formats, URIs, recursive directory walk, path sanitization ────

fn named_format_id(formats: &[ClipboardFormat], name: &str) -> Option<ClipboardFormatId> {
    formats.iter().find_map(|format| {
        format.name().and_then(|format_name| {
            format_name
                .value()
                .eq_ignore_ascii_case(name)
                .then_some(format.id())
        })
    })
}

fn remote_formats_have_image(formats: &[ClipboardFormat]) -> bool {
    named_format_id(formats, "PNG").is_some()
        || formats.iter().any(|f| {
            f.id() == ClipboardFormatId::CF_DIB || f.id() == ClipboardFormatId::CF_DIBV5
        })
}

fn descriptor_is_dir(desc: &FileDescriptor) -> bool {
    desc.attributes
        .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY))
}

fn file_needs_size_query(desc: &FileDescriptor) -> bool {
    !descriptor_is_dir(desc) && desc.file_size.unwrap_or(0) == 0
}

fn parse_size_response(bytes: &[u8]) -> Option<u64> {
    (bytes.len() == 8).then(|| u64::from_le_bytes(bytes[..8].try_into().unwrap()))
}

fn looks_like_png(data: &[u8]) -> bool {
    data.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'])
}

fn remote_dib_to_png(format: ClipboardFormatId, data: &[u8]) -> Option<Vec<u8>> {
    let dib = if data.starts_with(b"BM") && data.len() > 14 {
        &data[14..]
    } else {
        data
    };
    match format {
        ClipboardFormatId::CF_DIBV5 => bitmap::dibv5_to_png(dib)
            .ok()
            .or_else(|| bitmap::dib_to_png(dib).ok()),
        _ => bitmap::dib_to_png(dib)
            .ok()
            .or_else(|| bitmap::dibv5_to_png(dib).ok()),
    }
}

fn decode_remote_image_bytes(
    format: ClipboardFormatId,
    data: &[u8],
    _png_format: Option<ClipboardFormatId>,
) -> Option<Vec<u8>> {
    if looks_like_png(data) {
        return Some(data.to_vec());
    }
    remote_dib_to_png(format, data)
}

fn decode_remote_format_for_os(format: ClipboardFormatId, data: &[u8]) -> Option<Vec<u8>> {
    if format == ClipboardFormatId::CF_UNICODETEXT {
        decode_rdp_format_for_os(format, data)
    } else {
        decode_remote_image_bytes(format, data, None)
    }
}

fn filter_simple_formats(formats: &[ClipboardFormat]) -> Vec<ClipboardFormat> {
    let mut out = Vec::new();
    for fmt in formats {
        if matches!(
            fmt.id(),
            ClipboardFormatId::CF_UNICODETEXT
                | ClipboardFormatId::CF_DIB
                | ClipboardFormatId::CF_DIBV5
        ) {
            out.push(ClipboardFormat::new(fmt.id()));
        }
    }
    out
}

fn decode_rdp_format_for_os(format: ClipboardFormatId, data: &[u8]) -> Option<Vec<u8>> {
    match format {
        ClipboardFormatId::CF_UNICODETEXT => FormatDataResponse::new_data(data)
            .to_unicode_string()
            .ok()
            .map(String::into_bytes),
        ClipboardFormatId::CF_DIB => bitmap::dib_to_png(data).ok(),
        ClipboardFormatId::CF_DIBV5 => bitmap::dibv5_to_png(data).ok(),
        _ => None,
    }
}

fn read_linux_file_paths(os: &OsClipboardHandle) -> Vec<PathBuf> {
    if let Ok(Some(bytes)) = os.read(MIME_GNOME_FILES) {
        let parsed = parse_gnome_copied_files(&bytes);
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if let Ok(Some(bytes)) = os.read(MIME_URI_LIST) {
        return parse_uri_list(&bytes);
    }
    Vec::new()
}

pub fn parse_gnome_copied_files(bytes: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines = text.lines();
    let Some(action) = lines.next() else {
        return Vec::new();
    };
    let trimmed = action.trim();
    if trimmed != "copy" && trimmed != "cut" {
        return parse_uri_list(bytes);
    }
    let rest: String = lines.collect::<Vec<_>>().join("\n");
    parse_uri_list(rest.as_bytes())
}

pub fn parse_uri_list(bytes: &[u8]) -> Vec<PathBuf> {
    let text = String::from_utf8_lossy(bytes);
    let mut paths = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(path) = file_uri_to_path(line) {
            if path.exists() {
                paths.push(path);
            }
        }
    }
    paths
}

pub fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri
        .strip_prefix("file://localhost")
        .or_else(|| uri.strip_prefix("file://"))?;
    if !rest.starts_with('/') {
        return None;
    }
    let decoded = percent_decode(rest)?;
    Some(PathBuf::from(decoded))
}

pub fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(7 + raw.len());
    out.push_str("file://");
    for byte in raw.as_bytes() {
        let safe = byte.is_ascii_alphanumeric()
            || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(*byte as char);
        } else {
            out.push_str(&format!("%{:02X}", byte));
        }
    }
    out
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn format_os_file_payload(mime: &str, roots: &[PathBuf]) -> Vec<u8> {
    let uris: Vec<String> = roots.iter().map(|p| path_to_file_uri(p)).collect();
    if mime == MIME_GNOME_FILES {
        format!("copy\n{}", uris.join("\n")).into_bytes()
    } else {
        let mut s = uris.join("\r\n");
        if !s.is_empty() {
            s.push_str("\r\n");
        }
        s.into_bytes()
    }
}

fn system_time_to_filetime(time: SystemTime) -> Option<u64> {
    let dur = time.duration_since(UNIX_EPOCH).ok()?;
    let ticks = dur
        .as_secs()
        .checked_mul(10_000_000)?
        .checked_add(u64::from(dur.subsec_nanos()) / 100)?;
    ticks.checked_add(WINDOWS_TICK_OFFSET)
}

fn collect_local_file_descriptors(paths: &[PathBuf]) -> (Vec<LocalFileEntry>, Vec<FileDescriptor>) {
    let mut entries = Vec::new();
    let mut descriptors = Vec::new();
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        walk_local_path(path, None, name, &mut entries, &mut descriptors);
        if entries.len() >= MAX_LOCAL_WALK_ENTRIES {
            break;
        }
    }
    (entries, descriptors)
}

fn walk_local_path(
    path: &Path,
    rel_dir: Option<&str>,
    name: &str,
    entries: &mut Vec<LocalFileEntry>,
    descriptors: &mut Vec<FileDescriptor>,
) {
    if entries.len() >= MAX_LOCAL_WALK_ENTRIES {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        return;
    };
    let is_dir = meta.is_dir();
    let size = if is_dir { 0 } else { meta.len() };
    let attrs = if is_dir {
        ClipboardFileAttributes::DIRECTORY
    } else {
        ClipboardFileAttributes::ARCHIVE
    };
    let mut desc = FileDescriptor::new(name)
        .with_attributes(attrs)
        .with_file_size(size);
    if let Some(rel) = rel_dir {
        desc = desc.with_relative_path(rel);
    }
    if let Ok(modified) = meta.modified() {
        if let Some(ft) = system_time_to_filetime(modified) {
            desc = desc.with_last_write_time(ft);
        }
    }
    // MS-RDPECLIP cFileName limit is 259 UTF-16 code units.
    let wire_len = match &desc.relative_path {
        Some(r) => r.chars().count() + 1 + desc.name.chars().count(),
        None => desc.name.chars().count(),
    };
    if wire_len > 259 {
        tracing::warn!(?path, "Skipping local file whose relative path exceeds 259 chars");
        return;
    }
    entries.push(LocalFileEntry {
        path: path.to_path_buf(),
        is_dir,
        size,
    });
    descriptors.push(desc);

    if is_dir {
        let child_rel = match rel_dir {
            Some(parent) => format!("{parent}\\{name}"),
            None => name.to_owned(),
        };
        let Ok(read_dir) = fs::read_dir(path) else {
            return;
        };
        let mut children: Vec<PathBuf> = read_dir
            .filter_map(|e| e.ok().map(|e| e.path()))
            .collect();
        children.sort();
        for child in children {
            if entries.len() >= MAX_LOCAL_WALK_ENTRIES {
                break;
            }
            if let Some(child_name) = child.file_name().and_then(|n| n.to_str()) {
                walk_local_path(&child, Some(&child_rel), child_name, entries, descriptors);
            }
        }
    }
}

fn sanitize_descriptor_path(desc: &FileDescriptor) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    if let Some(rel) = &desc.relative_path {
        for part in rel.split(['\\', '/']) {
            if part.is_empty() || part == "." {
                continue;
            }
            if part == ".." || part.contains('\0') {
                return None;
            }
            out.push(part);
        }
    }
    let name = desc.name.trim();
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains(['\\', '/', '\0'])
    {
        return None;
    }
    out.push(name);
    if out
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return None;
    }
    Some(out)
}

fn is_hub_staging_path(path: &Path) -> bool {
    let root = staging_root_dir();
    path.starts_with(&root)
}

fn staging_root_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Caches")
                .join("linuxrdp")
                .join("clipboard");
        }
    }
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("linuxrdp").join("clipboard");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".cache")
            .join("linuxrdp")
            .join("clipboard");
    }
    std::env::temp_dir().join("linuxrdp-clipboard")
}

fn cleanup_old_staging_dirs() {
    let root = staging_root_dir();
    let Ok(entries) = fs::read_dir(&root) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(24 * 60 * 60))
        .unwrap_or(UNIX_EPOCH);
    for entry in entries.flatten() {
        let path = entry.path();
        if let Ok(meta) = entry.metadata() {
            if meta.modified().is_ok_and(|m| m < cutoff) {
                let _ = fs::remove_dir_all(&path);
            }
        }
    }
}

enum FileContentsDispatch {
    Forward {
        source_session: u64,
        forwarded: FileContentsRequest,
    },
    /// Paste target asked past EOF; answer with an empty RANGE payload (protocol-legal).
    EmptyRange,
    ReadLocal(LocalReadJob),
    Error,
}

fn forward_remote_file_request(
    state: &mut HubState,
    source_session: u64,
    clip_data_id: Option<u32>,
    files: &[FileDescriptor],
    target_session: u64,
    request: FileContentsRequest,
) -> FileContentsDispatch {
    // Allow source_session == target_session so Explorer paste still works
    // if the RDP client accidentally became the Windows clipboard owner.
    // Windows paste clients often send fixed-size RANGE chunks that overshoot
    // EOF. IronRDP rejects those on the download path (`request_file_contents`),
    // so clamp to the known FileDescriptor size before bridging to the source.
    let target_stream_id = request.stream_id;
    match clamp_range_request(request, files) {
        ClampOutcome::EmptyRange => FileContentsDispatch::EmptyRange,
        outcome => {
            let clamped = match outcome {
                ClampOutcome::Forward(req) | ClampOutcome::Unchanged(req) => req,
                ClampOutcome::EmptyRange => unreachable!(),
            };
            let hub_stream_id = state.next_stream_id;
            state.next_stream_id = state.next_stream_id.wrapping_add(1).max(1);
            state.file_streams.insert(
                hub_stream_id,
                PendingFileStream::ForwardToSession {
                    target_session,
                    target_stream_id,
                },
            );
            FileContentsDispatch::Forward {
                source_session,
                forwarded: FileContentsRequest {
                    stream_id: hub_stream_id,
                    index: clamped.index,
                    flags: clamped.flags,
                    position: clamped.position,
                    requested_size: clamped.requested_size,
                    data_id: clip_data_id,
                },
            }
        }
    }
}

enum ClampOutcome {
    /// RANGE was shrunk so position+size stays within FileDescriptor.file_size.
    Forward(FileContentsRequest),
    /// position is already at/past EOF — answer with empty data, do not forward.
    EmptyRange,
    /// SIZE request, unknown size, or already in bounds.
    Unchanged(FileContentsRequest),
}

fn clamp_range_request(request: FileContentsRequest, files: &[FileDescriptor]) -> ClampOutcome {
    if !request.flags.contains(FileContentsFlags::RANGE) {
        return ClampOutcome::Unchanged(request);
    }
    let Ok(idx) = usize::try_from(request.index) else {
        return ClampOutcome::Unchanged(request);
    };
    let Some(file_size) = files.get(idx).and_then(|f| f.file_size) else {
        return ClampOutcome::Unchanged(request);
    };
    // Size 0 usually means "unknown" for virtual clipboard files, not an empty file.
    if file_size == 0 {
        return ClampOutcome::Unchanged(request);
    }
    if request.position >= file_size {
        return ClampOutcome::EmptyRange;
    }
    let remaining = file_size - request.position;
    let want = u64::from(request.requested_size).min(remaining);
    if want == 0 {
        return ClampOutcome::EmptyRange;
    }
    if want == u64::from(request.requested_size) {
        return ClampOutcome::Unchanged(request);
    }
    tracing::debug!(
        position = request.position,
        requested = request.requested_size,
        file_size,
        clamped = want,
        "Clamping oversize CLIPRDR RANGE request for RDP-to-RDP bridge"
    );
    ClampOutcome::Forward(FileContentsRequest {
        requested_size: want as u32,
        ..request
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_roundtrip_handles_spaces_and_unicode() {
        let path = PathBuf::from("/tmp/My Folder/résumé (final).pdf");
        let uri = path_to_file_uri(&path);
        assert_eq!(uri, "file:///tmp/My%20Folder/r%C3%A9sum%C3%A9%20%28final%29.pdf");
        assert_eq!(file_uri_to_path(&uri), Some(path));
    }

    #[test]
    fn gnome_copied_files_and_uri_list_parse_existing_paths() {
        let dir = std::env::temp_dir().join(format!("linuxrdp-clip-uri-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("hello world.txt");
        fs::write(&file, b"abc").unwrap();

        let payload = format_os_file_payload(MIME_GNOME_FILES, std::slice::from_ref(&file));
        assert_eq!(parse_gnome_copied_files(&payload), vec![file.clone()]);

        let uri_payload = format_os_file_payload(MIME_URI_LIST, std::slice::from_ref(&file));
        assert_eq!(parse_uri_list(&uri_payload), vec![file]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recursive_local_walk_preserves_directory_tree() {
        let dir = std::env::temp_dir().join(format!("linuxrdp-clip-walk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("Project");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("a.txt"), b"12345").unwrap();
        fs::write(sub.join("b.bin"), b"xy").unwrap();

        let (entries, descs) = collect_local_file_descriptors(&[root]);
        assert_eq!(entries.len(), 4);
        assert_eq!(descs.len(), 4);
        assert_eq!(descs[0].name, "Project");
        assert_eq!(descs[0].relative_path, None);
        assert!(descs[0]
            .attributes
            .unwrap()
            .contains(ClipboardFileAttributes::DIRECTORY));
        assert_eq!(descs[1].name, "a.txt");
        assert_eq!(descs[1].relative_path.as_deref(), Some("Project"));
        assert_eq!(descs[1].file_size, Some(5));
        assert_eq!(descs[3].name, "b.bin");
        assert_eq!(descs[3].relative_path.as_deref(), Some("Project\\sub"));
        assert_eq!(descs[3].file_size, Some(2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_rejects_traversal_and_absolute_paths() {
        let evil = FileDescriptor::new("passwd").with_relative_path("..\\..\\etc");
        assert!(sanitize_descriptor_path(&evil).is_none());

        let evil_name = FileDescriptor::new("../secret");
        assert!(sanitize_descriptor_path(&evil_name).is_none());

        let ok = FileDescriptor::new("notes.txt").with_relative_path("Folder\\Sub");
        assert_eq!(
            sanitize_descriptor_path(&ok),
            Some(PathBuf::from("Folder").join("Sub").join("notes.txt"))
        );
    }

    #[test]
    fn clamps_overshooting_range_requests_to_file_size() {
        let files = vec![FileDescriptor::new("big.bin").with_file_size(100)];
        let overshoot = FileContentsRequest {
            stream_id: 1,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 80,
            requested_size: 64, // would end at 144 > 100
            data_id: None,
        };
        match clamp_range_request(overshoot, &files) {
            ClampOutcome::Forward(req) => {
                assert_eq!(req.position, 80);
                assert_eq!(req.requested_size, 20);
            }
            _ => panic!("expected Forward clamp"),
        }

        let past_eof = FileContentsRequest {
            stream_id: 2,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 100,
            requested_size: 16,
            data_id: None,
        };
        assert!(matches!(
            clamp_range_request(past_eof, &files),
            ClampOutcome::EmptyRange
        ));

        let size_req = FileContentsRequest {
            stream_id: 3,
            index: 0,
            flags: FileContentsFlags::SIZE,
            position: 0,
            requested_size: 8,
            data_id: None,
        };
        assert!(matches!(
            clamp_range_request(size_req, &files),
            ClampOutcome::Unchanged(_)
        ));
    }

    #[test]
    fn unknown_or_zero_file_size_does_not_clamp_range_to_empty() {
        let files = vec![FileDescriptor::new("image.png").with_file_size(0)];
        let request = FileContentsRequest {
            stream_id: 9,
            index: 0,
            flags: FileContentsFlags::RANGE,
            position: 0,
            requested_size: 4096,
            data_id: None,
        };
        assert!(matches!(
            clamp_range_request(request, &files),
            ClampOutcome::Unchanged(_)
        ));
        assert!(file_needs_size_query(&files[0]));
    }

    #[test]
    fn png_and_bmp_wrapped_dib_are_recognized() {
        assert!(looks_like_png(&[
            0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', 0, 1
        ]));
        assert!(!looks_like_png(b"BM"));
        // 1x1 PNG.
        let png = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0x89, 0x99,
            0x3D, 0x1D, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        let dib = ironrdp_cliprdr_format::bitmap::png_to_cf_dib(&png).unwrap();
        let mut bmp = b"BM............".to_vec();
        bmp.extend_from_slice(&dib);
        let converted = remote_dib_to_png(ClipboardFormatId::CF_DIB, &bmp).unwrap();
        assert!(looks_like_png(&converted));
    }
}
