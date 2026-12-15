//! Cross-platform OS clipboard bridge supporting text, PNG images, and file lists.
//!
//! - Linux: tries Wayland `ext-data-control-v1`/`wlr-data-control-unstable-v1` first, then
//!   falls back to X11/XWayland (`XFixes` + ICCCM + `INCR`, which GNOME Shell uses).
//!   Supports `text/plain;charset=utf-8`, `image/png`, `text/uri-list`, and
//!   `x-special/gnome-copied-files` with delayed rendering.
//! - macOS: bridges `NSPasteboard` (`public.utf8-plain-text`, `public.png`, and `public.file-url`
//!   for Finder copy/paste). Call [`OsClipboardHandle::poll`] on the main thread.

use std::path::PathBuf;

pub const MIME_TEXT: &str = "text/plain;charset=utf-8";
pub const MIME_TEXT_PLAIN: &str = "text/plain";
pub const MIME_PNG: &str = "image/png";
pub const MIME_URI_LIST: &str = "text/uri-list";
pub const MIME_GNOME_FILES: &str = "x-special/gnome-copied-files";

pub const MAX_OS_CLIPBOARD_BYTES: usize = 100 * 1024 * 1024;

type CompleteFn = Box<dyn FnOnce(Option<Vec<u8>>) + Send>;

/// Delayed-render paste request from another local OS application (e.g. Ubuntu Files / Nautilus).
pub struct OsPasteRequest {
    mime: String,
    generation: u64,
    complete: Option<CompleteFn>,
}

impl std::fmt::Debug for OsPasteRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OsPasteRequest")
            .field("mime", &self.mime)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl OsPasteRequest {
    pub fn new(
        mime: String,
        generation: u64,
        complete: impl FnOnce(Option<Vec<u8>>) + Send + 'static,
    ) -> Self {
        Self {
            mime,
            generation,
            complete: Some(Box::new(complete)),
        }
    }

    pub fn mime_type(&self) -> &str {
        &self.mime
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn finish(mut self, data: Option<Vec<u8>>) {
        if let Some(complete) = self.complete.take() {
            complete(data);
        }
    }
}

impl Drop for OsPasteRequest {
    fn drop(&mut self) {
        if let Some(complete) = self.complete.take() {
            complete(None);
        }
    }
}

#[derive(Debug)]
pub enum OsClipboardEvent {
    /// Another application on the host OS changed the clipboard.
    LocalChanged,
    /// A local OS app wants to paste one of our advertised remote formats (Linux delayed render).
    Paste(OsPasteRequest),
}

/// Immediate local content pushed onto the OS clipboard (used on macOS where Finder expects
/// concrete `NSURL`s or eager data on `NSPasteboard`, and as fallback).
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub enum EagerOsContent {
    Text(String),
    Png(Vec<u8>),
    Files(Vec<PathBuf>),
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::{HashMap, VecDeque};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use ironrdp_cliprdr_native::data_control::{Content, DataControl};
    use x11rb::connection::Connection as _;
    use x11rb::protocol::Event;
    use x11rb::protocol::xfixes::{ConnectionExt as _, SelectionEventMask};
    use x11rb::protocol::xproto::{
        Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
        PropMode, Property, SelectionNotifyEvent, SelectionRequestEvent, Window, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;
    use x11rb::{COPY_DEPTH_FROM_PARENT, CURRENT_TIME, NONE};

    use super::{
        EagerOsContent, MAX_OS_CLIPBOARD_BYTES, MIME_GNOME_FILES, MIME_PNG, MIME_TEXT,
        MIME_TEXT_PLAIN, MIME_URI_LIST, OsClipboardEvent, OsPasteRequest,
    };

    const CHUNK_BYTES: usize = 64 * 1024;
    const MAX_TRANSFERS: usize = 16;
    const READ_TIMEOUT: Duration = Duration::from_secs(10);
    const FILE_PASTE_TIMEOUT: Duration = Duration::from_secs(120);
    const DATA_PASTE_TIMEOUT: Duration = Duration::from_secs(15);

    x11rb::atom_manager! {
        Atoms: AtomsCookie {
            CLIPBOARD,
            TARGETS,
            TIMESTAMP,
            INCR,
            UTF8_STRING,
            TEXT_UTF8: b"text/plain;charset=utf-8",
            TEXT_PLAIN: b"text/plain",
            PNG: b"image/png",
            URI_LIST: b"text/uri-list",
            GNOME_FILES: b"x-special/gnome-copied-files",
            TRANSFER: b"LINUXRDP_CLIPBOARD_TRANSFER",
        }
    }

    type ReadReply = mpsc::Sender<Result<Option<Vec<u8>>, String>>;
    type XResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    enum XRequest {
        Read(String, ReadReply),
        Offer(Vec<String>, u64, mpsc::Sender<Result<(), String>>),
        Clear,
        Complete(SelectionRequestEvent, u64, Option<Vec<u8>>),
        Shutdown,
    }

    struct X11Clipboard {
        commands: Sender<XRequest>,
        mime_types: Arc<Mutex<Vec<String>>>,
        owns: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl X11Clipboard {
        fn open(events: Sender<OsClipboardEvent>) -> Result<Self, String> {
            let (commands, receiver) = mpsc::channel();
            let mime_types = Arc::new(Mutex::new(Vec::new()));
            let owns = Arc::new(AtomicBool::new(false));
            let state = XState::connect(
                events,
                commands.clone(),
                Arc::clone(&mime_types),
                Arc::clone(&owns),
            )
            .map_err(|error| error.to_string())?;
            let thread = std::thread::Builder::new()
                .name("linuxrdp-clip-x11".into())
                .spawn(move || {
                    if let Err(error) = state.run(receiver) {
                        tracing::warn!(%error, "X11 clipboard worker stopped");
                    }
                })
                .map_err(|error| error.to_string())?;
            Ok(Self {
                commands,
                mime_types,
                owns,
                thread: Some(thread),
            })
        }

        fn is_owner(&self) -> bool {
            self.owns.load(Ordering::Acquire)
        }

        fn mime_types(&self) -> Vec<String> {
            self.mime_types
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn read(&self, mime: &str) -> Result<Option<Vec<u8>>, String> {
            let (tx, rx) = mpsc::channel();
            self.commands
                .send(XRequest::Read(mime.to_owned(), tx))
                .map_err(|_| "X11 clipboard worker stopped".to_owned())?;
            rx.recv_timeout(READ_TIMEOUT)
                .map_err(|_| "X11 clipboard read timed out".to_owned())?
        }

        fn offer(&self, mimes: &[String], generation: u64) -> Result<(), String> {
            let (tx, rx) = mpsc::channel();
            self.commands
                .send(XRequest::Offer(mimes.to_vec(), generation, tx))
                .map_err(|_| "X11 clipboard worker stopped".to_owned())?;
            rx.recv_timeout(READ_TIMEOUT)
                .map_err(|_| "X11 clipboard offer timed out".to_owned())?
        }

        fn clear(&self) {
            let _ = self.commands.send(XRequest::Clear);
        }
    }

    impl Drop for X11Clipboard {
        fn drop(&mut self) {
            let _ = self.commands.send(XRequest::Shutdown);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    enum ReadKind {
        Targets,
        Data(ReadReply),
    }

    struct IncomingRead {
        target: Atom,
        kind: ReadKind,
        bytes: Vec<u8>,
        incremental: bool,
        deadline: Instant,
    }

    struct OutgoingIncr {
        property: Atom,
        target: Atom,
        bytes: Vec<u8>,
        offset: usize,
        deadline: Instant,
    }

    struct XState {
        connection: RustConnection,
        window: Window,
        root: Window,
        atoms: Atoms,
        events: Sender<OsClipboardEvent>,
        commands: Sender<XRequest>,
        mime_types: Arc<Mutex<Vec<String>>>,
        targets: Vec<Atom>,
        offered_targets: Vec<Atom>,
        owner: Window,
        owns: Arc<AtomicBool>,
        generation: u64,
        timestamp: u32,
        incoming: HashMap<Window, IncomingRead>,
        outgoing: HashMap<(Window, Atom), OutgoingIncr>,
        deferred: VecDeque<Event>,
    }

    impl XState {
        fn connect(
            events: Sender<OsClipboardEvent>,
            commands: Sender<XRequest>,
            mime_types: Arc<Mutex<Vec<String>>>,
            owns: Arc<AtomicBool>,
        ) -> XResult<Self> {
            let (connection, screen) = x11rb::connect(None)?;
            connection.xfixes_query_version(5, 0)?.reply()?;
            let root = connection.setup().roots[screen].root;
            let window = connection.generate_id()?;
            connection
                .create_window(
                    COPY_DEPTH_FROM_PARENT,
                    window,
                    root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                )?
                .check()?;
            let atoms = Atoms::new(&connection)?.reply()?;
            connection
                .xfixes_select_selection_input(
                    window,
                    atoms.CLIPBOARD,
                    SelectionEventMask::SET_SELECTION_OWNER
                        | SelectionEventMask::SELECTION_WINDOW_DESTROY
                        | SelectionEventMask::SELECTION_CLIENT_CLOSE,
                )?
                .check()?;
            let owner = connection.get_selection_owner(atoms.CLIPBOARD)?.reply()?.owner;
            let mut state = Self {
                connection,
                window,
                root,
                atoms,
                events,
                commands,
                mime_types,
                targets: Vec::new(),
                offered_targets: Vec::new(),
                owner,
                owns,
                generation: 0,
                timestamp: CURRENT_TIME,
                incoming: HashMap::new(),
                outgoing: HashMap::new(),
                deferred: VecDeque::new(),
            };
            state.timestamp = state.server_timestamp()?;
            if owner != NONE {
                state.begin_read(state.atoms.TARGETS, ReadKind::Targets)?;
            }
            state.connection.flush()?;
            Ok(state)
        }

        fn server_timestamp(&mut self) -> XResult<u32> {
            self.connection.change_property8(
                PropMode::APPEND,
                self.window,
                self.atoms.TRANSFER,
                AtomEnum::STRING,
                b"",
            )?;
            self.connection.flush()?;
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if let Some(event) = self.connection.poll_for_event()? {
                    if let Event::PropertyNotify(ev) = &event {
                        if ev.window == self.window && ev.atom == self.atoms.TRANSFER {
                            return Ok(ev.time);
                        }
                    }
                    self.deferred.push_back(event);
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Ok(CURRENT_TIME)
        }

        fn owns(&self) -> bool {
            self.owns.load(Ordering::Acquire)
        }

        fn set_owns(&mut self, value: bool) {
            self.owns.store(value, Ordering::Release);
        }

        fn run(mut self, receiver: mpsc::Receiver<XRequest>) -> XResult<()> {
            loop {
                for _ in 0..64 {
                    let event = match self.deferred.pop_front() {
                        Some(event) => Some(event),
                        None => self.connection.poll_for_event()?,
                    };
                    let Some(event) = event else {
                        break;
                    };
                    if let Err(error) = self.handle_event(event) {
                        tracing::debug!(%error, "X11 clipboard event failed");
                    }
                }
                match receiver.recv_timeout(Duration::from_millis(10)) {
                    Ok(XRequest::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    Ok(request) => {
                        if let Err(error) = self.handle_request(request) {
                            tracing::debug!(%error, "X11 clipboard request failed");
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                let now = Instant::now();
                let expired_in: Vec<Window> = self
                    .incoming
                    .iter()
                    .filter(|(_, read)| read.deadline <= now)
                    .map(|(&w, _)| w)
                    .collect();
                for window in expired_in {
                    let _ = self.finish_read(window, Err("X11 clipboard transfer timed out".into()));
                }
                self.outgoing.retain(|_, out| now < out.deadline);
                let _ = self.connection.flush();
            }
            if self.owns() {
                let _ = self
                    .connection
                    .set_selection_owner(NONE, self.atoms.CLIPBOARD, self.timestamp);
                let _ = self.connection.flush();
            }
            Ok(())
        }

        fn handle_request(&mut self, request: XRequest) -> XResult<()> {
            match request {
                XRequest::Read(mime, reply) => {
                    if self.owns() || self.owner == NONE {
                        let _ = reply.send(Ok(None));
                        return Ok(());
                    }
                    let Some(target) = self.pick_read_target(&mime) else {
                        let _ = reply.send(Ok(None));
                        return Ok(());
                    };
                    if let Err(error) = self.begin_read(target, ReadKind::Data(reply)) {
                        tracing::debug!(%error, "X11 begin_read failed");
                    }
                }
                XRequest::Offer(mimes, generation, reply) => {
                    let mut offered = vec![self.atoms.TARGETS, self.atoms.TIMESTAMP];
                    for mime in &mimes {
                        match mime.as_str() {
                            MIME_TEXT => {
                                offered.push(self.atoms.UTF8_STRING);
                                offered.push(self.atoms.TEXT_UTF8);
                            }
                            MIME_TEXT_PLAIN => {
                                offered.push(self.atoms.TEXT_PLAIN);
                                offered.push(AtomEnum::STRING.into());
                            }
                            MIME_PNG => offered.push(self.atoms.PNG),
                            MIME_URI_LIST => offered.push(self.atoms.URI_LIST),
                            MIME_GNOME_FILES => offered.push(self.atoms.GNOME_FILES),
                            _ => {}
                        }
                    }
                    offered.sort_unstable();
                    offered.dedup();
                    self.offered_targets = offered;
                    self.generation = generation;
                    self.timestamp = self.server_timestamp().unwrap_or(self.timestamp);
                    self.connection.set_selection_owner(
                        self.window,
                        self.atoms.CLIPBOARD,
                        self.timestamp,
                    )?;
                    let actual = self
                        .connection
                        .get_selection_owner(self.atoms.CLIPBOARD)?
                        .reply()?
                        .owner;
                    if actual == self.window {
                        self.owner = self.window;
                        self.set_owns(true);
                        let _ = reply.send(Ok(()));
                    } else {
                        self.set_owns(false);
                        let _ = reply.send(Err("could not acquire X11 CLIPBOARD ownership".into()));
                    }
                }
                XRequest::Clear => {
                    if self.owns() {
                        self.set_owns(false);
                        self.offered_targets.clear();
                        let _ = self.connection.set_selection_owner(
                            NONE,
                            self.atoms.CLIPBOARD,
                            self.timestamp,
                        );
                    }
                }
                XRequest::Complete(req, generation, data) => {
                    if !self.owns() || generation != self.generation {
                        self.send_notify(&req, NONE)?;
                        return Ok(());
                    }
                    let Some(bytes) = data else {
                        self.send_notify(&req, NONE)?;
                        return Ok(());
                    };
                    let property = if req.property == NONE {
                        req.target
                    } else {
                        req.property
                    };
                    let out_bytes = if req.target == Atom::from(AtomEnum::STRING) {
                        String::from_utf8_lossy(&bytes)
                            .chars()
                            .map(|c| if (c as u32) <= 0xFF { c as u8 } else { b'?' })
                            .collect()
                    } else {
                        bytes
                    };
                    if out_bytes.len() <= CHUNK_BYTES {
                        self.connection.change_property8(
                            PropMode::REPLACE,
                            req.requestor,
                            property,
                            req.target,
                            &out_bytes,
                        )?;
                        self.send_notify(&req, property)?;
                    } else {
                        let _ = self.connection.change_window_attributes(
                            req.requestor,
                            &ChangeWindowAttributesAux::new()
                                .event_mask(EventMask::PROPERTY_CHANGE),
                        );
                        let total = u32::try_from(out_bytes.len()).unwrap_or(u32::MAX);
                        self.connection.change_property32(
                            PropMode::REPLACE,
                            req.requestor,
                            property,
                            self.atoms.INCR,
                            &[total],
                        )?;
                        self.outgoing.insert(
                            (req.requestor, property),
                            OutgoingIncr {
                                property,
                                target: req.target,
                                bytes: out_bytes,
                                offset: 0,
                                deadline: Instant::now() + FILE_PASTE_TIMEOUT,
                            },
                        );
                        self.send_notify(&req, property)?;
                    }
                }
                XRequest::Shutdown => {}
            }
            Ok(())
        }

        fn handle_event(&mut self, event: Event) -> XResult<()> {
            match event {
                Event::XfixesSelectionNotify(ev) if ev.selection == self.atoms.CLIPBOARD => {
                    self.owner = ev.owner;
                    if ev.owner == self.window {
                        self.set_owns(true);
                        return Ok(());
                    }
                    self.set_owns(false);
                    self.targets.clear();
                    self.mime_types
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clear();
                    if ev.owner != NONE {
                        self.begin_read(self.atoms.TARGETS, ReadKind::Targets)?;
                    } else {
                        let _ = self.events.send(OsClipboardEvent::LocalChanged);
                    }
                }
                Event::SelectionClear(ev) if ev.selection == self.atoms.CLIPBOARD => {
                    self.set_owns(false);
                    self.offered_targets.clear();
                }
                Event::SelectionRequest(req) if req.selection == self.atoms.CLIPBOARD => {
                    self.handle_selection_request(req)?;
                }
                Event::SelectionNotify(ev) if ev.selection == self.atoms.CLIPBOARD => {
                    self.handle_selection_notify(ev)?;
                }
                Event::PropertyNotify(ev) => {
                    if ev.state == Property::NEW_VALUE && self.incoming.contains_key(&ev.window) {
                        self.read_property(ev.window)?;
                    } else if ev.state == Property::DELETE {
                        self.advance_outgoing(ev.window, ev.atom)?;
                    }
                }
                _ => {}
            }
            Ok(())
        }

        fn handle_selection_request(&mut self, req: SelectionRequestEvent) -> XResult<()> {
            if !self.owns() {
                self.send_notify(&req, NONE)?;
                return Ok(());
            }
            let property = if req.property == NONE {
                req.target
            } else {
                req.property
            };
            if req.target == self.atoms.TARGETS {
                self.connection.change_property32(
                    PropMode::REPLACE,
                    req.requestor,
                    property,
                    AtomEnum::ATOM,
                    &self.offered_targets,
                )?;
                self.send_notify(&req, property)?;
                return Ok(());
            }
            if req.target == self.atoms.TIMESTAMP {
                self.connection.change_property32(
                    PropMode::REPLACE,
                    req.requestor,
                    property,
                    AtomEnum::INTEGER,
                    &[self.timestamp],
                )?;
                self.send_notify(&req, property)?;
                return Ok(());
            }
            let Some(mime) = self.mime_for_atom(req.target) else {
                self.send_notify(&req, NONE)?;
                return Ok(());
            };
            if self.outgoing.len() >= MAX_TRANSFERS {
                self.send_notify(&req, NONE)?;
                return Ok(());
            }
            let commands = self.commands.clone();
            let generation = self.generation;
            let transfer = OsPasteRequest::new(mime.to_owned(), generation, move |data| {
                let _ = commands.send(XRequest::Complete(req, generation, data));
            });
            let _ = self.events.send(OsClipboardEvent::Paste(transfer));
            Ok(())
        }

        fn send_notify(&self, req: &SelectionRequestEvent, property: Atom) -> XResult<()> {
            let notify = SelectionNotifyEvent {
                response_type: x11rb::protocol::xproto::SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: req.time,
                requestor: req.requestor,
                selection: req.selection,
                target: req.target,
                property,
            };
            self.connection
                .send_event(false, req.requestor, EventMask::NO_EVENT, notify)?;
            Ok(())
        }

        fn advance_outgoing(&mut self, window: Window, property: Atom) -> XResult<()> {
            let Some(out) = self.outgoing.get_mut(&(window, property)) else {
                return Ok(());
            };
            if out.offset >= out.bytes.len() {
                self.connection.change_property8(
                    PropMode::REPLACE,
                    window,
                    out.property,
                    out.target,
                    b"",
                )?;
                self.outgoing.remove(&(window, property));
                return Ok(());
            }
            let end = (out.offset + CHUNK_BYTES).min(out.bytes.len());
            self.connection.change_property8(
                PropMode::REPLACE,
                window,
                out.property,
                out.target,
                &out.bytes[out.offset..end],
            )?;
            out.offset = end;
            out.deadline = Instant::now() + DATA_PASTE_TIMEOUT;
            Ok(())
        }

        fn pick_read_target(&self, mime: &str) -> Option<Atom> {
            match mime {
                MIME_TEXT => [
                    self.atoms.UTF8_STRING,
                    self.atoms.TEXT_UTF8,
                    self.atoms.TEXT_PLAIN,
                    AtomEnum::STRING.into(),
                ]
                .into_iter()
                .find(|t| self.targets.contains(t)),
                MIME_PNG => self.targets.contains(&self.atoms.PNG).then_some(self.atoms.PNG),
                MIME_URI_LIST => self
                    .targets
                    .contains(&self.atoms.URI_LIST)
                    .then_some(self.atoms.URI_LIST),
                MIME_GNOME_FILES => self
                    .targets
                    .contains(&self.atoms.GNOME_FILES)
                    .then_some(self.atoms.GNOME_FILES),
                _ => None,
            }
        }

        fn mime_for_atom(&self, atom: Atom) -> Option<&'static str> {
            if atom == self.atoms.UTF8_STRING
                || atom == self.atoms.TEXT_UTF8
                || atom == self.atoms.TEXT_PLAIN
                || atom == Atom::from(AtomEnum::STRING)
            {
                Some(MIME_TEXT)
            } else if atom == self.atoms.PNG {
                Some(MIME_PNG)
            } else if atom == self.atoms.URI_LIST {
                Some(MIME_URI_LIST)
            } else if atom == self.atoms.GNOME_FILES {
                Some(MIME_GNOME_FILES)
            } else {
                None
            }
        }

        fn begin_read(&mut self, target: Atom, kind: ReadKind) -> XResult<()> {
            if self.incoming.len() >= MAX_TRANSFERS {
                if let ReadKind::Data(sender) = kind {
                    let _ = sender.send(Err("too many concurrent X11 clipboard reads".into()));
                }
                return Ok(());
            }
            let win = self.connection.generate_id()?;
            self.connection
                .create_window(
                    COPY_DEPTH_FROM_PARENT,
                    win,
                    self.root,
                    0,
                    0,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    0,
                    &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
                )?
                .check()?;
            self.incoming.insert(
                win,
                IncomingRead {
                    target,
                    kind,
                    bytes: Vec::new(),
                    incremental: false,
                    deadline: Instant::now() + READ_TIMEOUT,
                },
            );
            self.connection.convert_selection(
                win,
                self.atoms.CLIPBOARD,
                target,
                self.atoms.TRANSFER,
                self.timestamp,
            )?;
            Ok(())
        }

        fn handle_selection_notify(&mut self, ev: SelectionNotifyEvent) -> XResult<()> {
            if !self.incoming.contains_key(&ev.requestor) {
                return Ok(());
            }
            if ev.property == NONE {
                self.finish_read(ev.requestor, Err("selection conversion refused".into()))?;
                return Ok(());
            }
            self.read_property(ev.requestor)
        }

        fn read_property(&mut self, window: Window) -> XResult<()> {
            let reply = self
                .connection
                .get_property(
                    true,
                    window,
                    self.atoms.TRANSFER,
                    AtomEnum::ANY,
                    0,
                    u32::try_from(MAX_OS_CLIPBOARD_BYTES / 4 + 1)?,
                )?
                .reply()?;
            let Some(read) = self.incoming.get_mut(&window) else {
                return Ok(());
            };
            if reply.type_ == self.atoms.INCR {
                let size = reply
                    .value32()
                    .and_then(|mut values| values.next())
                    .unwrap_or(u32::MAX);
                if read.incremental || MAX_OS_CLIPBOARD_BYTES < usize::try_from(size)? {
                    self.finish_read(window, Err("X11 clipboard data exceeds size limit".into()))?;
                } else {
                    read.incremental = true;
                    read.deadline = Instant::now() + READ_TIMEOUT;
                }
                return Ok(());
            }
            if reply.bytes_after != 0
                || MAX_OS_CLIPBOARD_BYTES < read.bytes.len().saturating_add(reply.value.len())
            {
                self.finish_read(window, Err("X11 clipboard data exceeds size limit".into()))?;
                return Ok(());
            }
            let expected_format = if read.target == self.atoms.TARGETS {
                32
            } else {
                8
            };
            if reply.format != expected_format {
                self.finish_read(window, Err("unexpected X11 clipboard property format".into()))?;
                return Ok(());
            }
            let finished = !read.incremental || reply.value.is_empty();
            read.bytes.extend_from_slice(&reply.value);
            if finished {
                let bytes = std::mem::take(&mut read.bytes);
                self.finish_read(window, Ok(bytes))?;
            }
            Ok(())
        }

        fn finish_read(&mut self, window: Window, result: Result<Vec<u8>, String>) -> XResult<()> {
            let Some(read) = self.incoming.remove(&window) else {
                return Ok(());
            };
            let _ = self.connection.destroy_window(window);
            match read.kind {
                ReadKind::Data(sender) => {
                    let result = result.map(|bytes| {
                        if read.target == Atom::from(AtomEnum::STRING) {
                            bytes
                                .into_iter()
                                .map(char::from)
                                .collect::<String>()
                                .into_bytes()
                        } else {
                            bytes
                        }
                    });
                    let _ = sender.send(result.map(Some));
                }
                ReadKind::Targets => {
                    if self.owns() {
                        return Ok(());
                    }
                    self.targets = result
                        .unwrap_or_default()
                        .chunks_exact(4)
                        .map(|chunk| u32::from_ne_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]))
                        .collect();
                    let mut mimes = Vec::new();
                    if self.targets.contains(&self.atoms.GNOME_FILES) {
                        mimes.push(MIME_GNOME_FILES.to_owned());
                    }
                    if self.targets.contains(&self.atoms.URI_LIST) {
                        mimes.push(MIME_URI_LIST.to_owned());
                    }
                    if [
                        self.atoms.UTF8_STRING,
                        self.atoms.TEXT_UTF8,
                        self.atoms.TEXT_PLAIN,
                        AtomEnum::STRING.into(),
                    ]
                    .iter()
                    .any(|target| self.targets.contains(target))
                    {
                        mimes.push(MIME_TEXT.to_owned());
                    }
                    if self.targets.contains(&self.atoms.PNG) {
                        mimes.push(MIME_PNG.to_owned());
                    }
                    *self
                        .mime_types
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = mimes;
                    let _ = self.events.send(OsClipboardEvent::LocalChanged);
                }
            }
            Ok(())
        }
    }

    enum LinuxBackend {
        Wayland {
            clipboard: DataControl,
            events: Sender<OsClipboardEvent>,
        },
        X11(X11Clipboard),
    }

    pub struct OsClipboardHandle {
        backend: LinuxBackend,
    }

    impl OsClipboardHandle {
        pub fn open(events: Sender<OsClipboardEvent>) -> Result<Self, String> {
            match DataControl::connect() {
                Ok(clipboard) => {
                    let changes = events.clone();
                    clipboard.on_change(move |_| {
                        let _ = changes.send(OsClipboardEvent::LocalChanged);
                    });
                    tracing::info!("OS clipboard connected via Wayland data-control");
                    Ok(Self {
                        backend: LinuxBackend::Wayland { clipboard, events },
                    })
                }
                Err(wayland_error) => {
                    tracing::debug!(%wayland_error, "Wayland data-control unavailable; using X11/XWayland clipboard");
                    let x11 = X11Clipboard::open(events).map_err(|x11_error| {
                        format!("Wayland: {wayland_error}; X11: {x11_error}")
                    })?;
                    tracing::info!("OS clipboard connected via X11/XWayland");
                    Ok(Self {
                        backend: LinuxBackend::X11(x11),
                    })
                }
            }
        }

        pub fn supports_delayed_render(&self) -> bool {
            true
        }

        pub fn poll(&self) {}

        pub fn is_owner(&self) -> bool {
            match &self.backend {
                LinuxBackend::Wayland { clipboard, .. } => clipboard.owns_selection(),
                LinuxBackend::X11(x11) => x11.is_owner(),
            }
        }

        pub fn mime_types(&self) -> Vec<String> {
            match &self.backend {
                LinuxBackend::Wayland { clipboard, .. } => clipboard.selection_mime_types(),
                LinuxBackend::X11(x11) => x11.mime_types(),
            }
        }

        pub fn read(&self, mime: &str) -> Result<Option<Vec<u8>>, String> {
            match &self.backend {
                LinuxBackend::Wayland { clipboard, .. } => {
                    clipboard.read(mime).map_err(|error| error.to_string())
                }
                LinuxBackend::X11(x11) => x11.read(mime),
            }
        }

        pub fn read_file_paths(&self) -> Option<Vec<PathBuf>> {
            None // Linux reads via MIME_GNOME_FILES / MIME_URI_LIST in read()
        }

        pub fn offer(&self, mimes: &[String], generation: u64) -> Result<(), String> {
            match &self.backend {
                LinuxBackend::Wayland { clipboard, events } => {
                    let events = events.clone();
                    clipboard.on_transfer(move |request| {
                        let transfer =
                            OsPasteRequest::new(request.mime_type().to_owned(), generation, move |data| {
                                let result = match data {
                                    Some(data) => request.complete(data),
                                    None => request.fail(),
                                };
                                if let Err(error) = result {
                                    tracing::debug!(%error, "Could not finish Wayland paste");
                                }
                            });
                        let _ = events.send(OsClipboardEvent::Paste(transfer));
                    });
                    let content = mimes
                        .iter()
                        .fold(Content::new(), |content, mime| content.advertise(mime));
                    clipboard
                        .set_selection(content)
                        .map_err(|error| error.to_string())?;
                    Ok(())
                }
                LinuxBackend::X11(x11) => x11.offer(mimes, generation),
            }
        }

        pub fn write_eager(&self, _content: EagerOsContent) -> Result<(), String> {
            Ok(())
        }

        pub fn clear(&self) {
            match &self.backend {
                LinuxBackend::Wayland { clipboard, .. } => {
                    let _ = clipboard.clear_selection();
                }
                LinuxBackend::X11(x11) => x11.clear(),
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::mpsc::Sender;

    use objc2::rc::Retained;
    use objc2::runtime::{AnyClass, AnyObject, ProtocolObject};
    use objc2::ClassType;
    use objc2_app_kit::{
        NSBitmapImageRep, NSImage, NSPNGFileType, NSPasteboard, NSPasteboardTypePNG,
        NSPasteboardTypeString, NSPasteboardTypeTIFF, NSPasteboardWriting,
    };
    use objc2_foundation::{NSArray, NSData, NSDictionary, NSString, NSURL};

    use super::{
        EagerOsContent, MIME_PNG, MIME_TEXT, MIME_URI_LIST, OsClipboardEvent,
    };

    struct MacState {
        last_change_count: isize,
        owned_change_count: Option<isize>,
    }

    /// macOS `NSPasteboard` bridge supporting Finder file URLs, UTF-8 text, and PNG images.
    pub struct OsClipboardHandle {
        events: Sender<OsClipboardEvent>,
        state: Mutex<MacState>,
    }

    impl OsClipboardHandle {
        pub fn open(events: Sender<OsClipboardEvent>) -> Result<Self, String> {
            let count = unsafe { NSPasteboard::generalPasteboard().changeCount() };
            Ok(Self {
                events,
                state: Mutex::new(MacState {
                    last_change_count: count,
                    owned_change_count: None,
                }),
            })
        }

        pub fn supports_delayed_render(&self) -> bool {
            false
        }

        pub fn poll(&self) {
            let count = unsafe { NSPasteboard::generalPasteboard().changeCount() };
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if count != state.last_change_count {
                state.last_change_count = count;
                if state.owned_change_count != Some(count) {
                    state.owned_change_count = None;
                    let _ = self.events.send(OsClipboardEvent::LocalChanged);
                }
            }
        }

        pub fn is_owner(&self) -> bool {
            let count = unsafe { NSPasteboard::generalPasteboard().changeCount() };
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.owned_change_count == Some(count)
        }

        pub fn mime_types(&self) -> Vec<String> {
            let mut mimes = Vec::new();
            if self.read_file_paths().is_some_and(|paths| !paths.is_empty()) {
                mimes.push(MIME_URI_LIST.to_owned());
            }
            unsafe {
                let pb = NSPasteboard::generalPasteboard();
                if pb.stringForType(NSPasteboardTypeString).is_some() {
                    mimes.push(MIME_TEXT.to_owned());
                }
                if pb.dataForType(NSPasteboardTypePNG).is_some()
                    || pb.dataForType(NSPasteboardTypeTIFF).is_some()
                {
                    mimes.push(MIME_PNG.to_owned());
                }
            }
            mimes
        }

        pub fn read(&self, mime: &str) -> Result<Option<Vec<u8>>, String> {
            unsafe {
                let pb = NSPasteboard::generalPasteboard();
                match mime {
                    MIME_TEXT => Ok(pb
                        .stringForType(NSPasteboardTypeString)
                        .map(|s| s.to_string().into_bytes())),
                    MIME_PNG => {
                        if let Some(data) = pb.dataForType(NSPasteboardTypePNG) {
                            return Ok(Some(data.bytes().to_vec()));
                        }
                        if let Some(tiff) = pb.dataForType(NSPasteboardTypeTIFF) {
                            if let Some(image) = NSImage::initWithData(NSImage::alloc(), &tiff) {
                                if let Some(norm_tiff) = image.TIFFRepresentation() {
                                    if let Some(rep) = NSBitmapImageRep::imageRepWithData(&norm_tiff)
                                    {
                                        let props = NSDictionary::new();
                                        if let Some(png) = rep.representationUsingType_properties(
                                            NSPNGFileType,
                                            &props,
                                        ) {
                                            return Ok(Some(png.bytes().to_vec()));
                                        }
                                    }
                                }
                            }
                        }
                        Ok(None)
                    }
                    _ => Ok(None),
                }
            }
        }

        pub fn read_file_paths(&self) -> Option<Vec<PathBuf>> {
            unsafe {
                let pb = NSPasteboard::generalPasteboard();
                let url_class = {
                    let class: *const AnyClass = NSURL::class();
                    Retained::retain(class as *mut AnyObject)?
                };
                let classes = NSArray::from_vec(vec![url_class]);
                let objects = pb.readObjectsForClasses_options(&classes, None)?;
                let mut paths = Vec::new();
                for object in objects.iter() {
                    let url = &*(object as *const AnyObject as *const NSURL);
                    if url.isFileURL() {
                        if let Some(path) = url.path() {
                            let p = PathBuf::from(path.to_string());
                            if p.exists() {
                                paths.push(p);
                            }
                        }
                    }
                }
                (!paths.is_empty()).then_some(paths)
            }
        }

        pub fn offer(&self, _mimes: &[String], _generation: u64) -> Result<(), String> {
            Ok(())
        }

        pub fn write_eager(&self, content: EagerOsContent) -> Result<(), String> {
            unsafe {
                let pb = NSPasteboard::generalPasteboard();
                pb.clearContents();
                match content {
                    EagerOsContent::Text(text) => {
                        let ns = NSString::from_str(&text);
                        pb.setString_forType(&ns, NSPasteboardTypeString);
                    }
                    EagerOsContent::Png(png) => {
                        let data = NSData::with_bytes(&png);
                        pb.setData_forType(Some(&data), NSPasteboardTypePNG);
                        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
                            if let Some(tiff) = image.TIFFRepresentation() {
                                pb.setData_forType(Some(&tiff), NSPasteboardTypeTIFF);
                            }
                        }
                    }
                    EagerOsContent::Files(paths) => {
                        let objects: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = paths
                            .iter()
                            .filter(|path| path.exists())
                            .map(|path| {
                                let ns_path = NSString::from_str(&path.to_string_lossy());
                                let url = NSURL::fileURLWithPath(&ns_path);
                                ProtocolObject::from_retained(url)
                            })
                            .collect();
                        if !objects.is_empty() {
                            let array = NSArray::from_vec(objects);
                            let _ = pb.writeObjects(&array);
                        }
                    }
                }
                let count = pb.changeCount();
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.last_change_count = count;
                state.owned_change_count = Some(count);
            }
            Ok(())
        }

        pub fn clear(&self) {}
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod platform {
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;

    use super::{EagerOsContent, OsClipboardEvent};

    pub struct OsClipboardHandle;

    impl OsClipboardHandle {
        pub fn open(_events: Sender<OsClipboardEvent>) -> Result<Self, String> {
            Err("OS clipboard bridge not implemented on this target".into())
        }
        pub fn supports_delayed_render(&self) -> bool {
            false
        }
        pub fn poll(&self) {}
        pub fn is_owner(&self) -> bool {
            false
        }
        pub fn mime_types(&self) -> Vec<String> {
            Vec::new()
        }
        pub fn read(&self, _mime: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(None)
        }
        pub fn read_file_paths(&self) -> Option<Vec<PathBuf>> {
            None
        }
        pub fn offer(&self, _mimes: &[String], _generation: u64) -> Result<(), String> {
            Ok(())
        }
        pub fn write_eager(&self, _content: EagerOsContent) -> Result<(), String> {
            Ok(())
        }
        pub fn clear(&self) {}
    }
}

pub use platform::OsClipboardHandle;
