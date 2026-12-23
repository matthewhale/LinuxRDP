//! Multi-window RDP client: connect form, fullscreen panes, tabs, and Right Ctrl+Tab switching.

use std::error::Error as StdError;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime};

use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, Ime, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoopProxy};
use winit::keyboard::KeyCode;
use winit::monitor::MonitorHandle;
use winit::window::{CursorIcon, CustomCursor, Fullscreen, Window, WindowId};

use crate::clipboard_hub::ClipboardHub;
use crate::display::{self, DisplaySettings, HostResizeMode, QualityPreset, ViewAspect};
use crate::draw::{self, Canvas, fit_text, text_width, wrap_lines};
use crate::grab::{Grab, WindowFocus};
use crate::keys::{self, Chord, Mods};
use crate::session::{self, Session, SessionEvent, SessionNotice};
use crate::store::{SavedConnection, Store};

trait LogicalPx {
    fn to_logical(self) -> f64;
}

impl LogicalPx for f64 {
    fn to_logical(self) -> f64 {
        self
    }
}

impl LogicalPx for i32 {
    fn to_logical(self) -> f64 {
        f64::from(self)
    }
}

const BAR_LOGICAL: f64 = 46.0;
const TAB_LOGICAL: f64 = 34.0;
const HOT_LOGICAL: f64 = 8.0;
const FORM_FIELDS: usize = 5;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);

struct Form {
    name: String,
    host: String,
    user: String,
    password: String,
    domain: String,
    focus: usize,
    error: String,
    selected: Option<usize>,
    remember_password: bool,
    entra: bool,
    display: DisplaySettings,
    /// Saved row we loaded or last wrote, used when renaming host/user/domain.
    saved_snapshot: Option<SavedConnection>,
}

impl Form {
    fn new() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            user: String::new(),
            password: String::new(),
            domain: String::new(),
            focus: 1,
            error: String::new(),
            selected: None,
            remember_password: true,
            entra: false,
            display: DisplaySettings::default(),
            saved_snapshot: None,
        }
    }

    fn as_saved(&self) -> Option<SavedConnection> {
        let host = self.host.trim();
        let user = self.user.trim();
        if host.is_empty() || (user.is_empty() && !self.entra) {
            return None;
        }
        Some(SavedConnection {
            name: self.name.trim().to_owned(),
            host: host.to_owned(),
            user: user.to_owned(),
            domain: self.domain.trim().to_owned(),
            entra: self.entra,
            display: self.display,
        })
    }

    fn field(&self, index: usize) -> &str {
        match index {
            0 => &self.name,
            1 => &self.host,
            2 => &self.user,
            3 => &self.password,
            _ => &self.domain,
        }
    }

    fn field_mut(&mut self, index: usize) -> &mut String {
        match index {
            0 => &mut self.name,
            1 => &mut self.host,
            2 => &mut self.user,
            3 => &mut self.password,
            _ => &mut self.domain,
        }
    }
}

struct SidebarLayout {
    open_header_y: Option<i32>,
    open_rows: Vec<(usize, Rect)>,
    saved_header_y: i32,
    saved_hint_y: Option<i32>,
    new_entry: Rect,
    saved_rows: Vec<(usize, Rect)>,
}

struct FormLayout {
    card: Rect,
    list_w: i32,
    sidebar: SidebarLayout,
    fields_x: i32,
    details_y: i32,
    fields: [Rect; FORM_FIELDS],
    display_label_y: i32,
    display_summary_y: i32,
    display_btn: Rect,
    remember: Rect,
    entra: Option<Rect>,
    save: Rect,
    connect: Rect,
    new_window: Rect,
    remove: Rect,
    back: Rect,
    forget: Option<Rect>,
    hint_y: i32,
    message_y: i32,
}

struct DisplayPanelLayout {
    card: Rect,
    section_y: i32,
    current_y: i32,
    presets_label_y: i32,
    presets: Vec<(usize, &'static str, (u16, u16), Rect)>,
    custom_label_y: i32,
    fields: [Rect; 2],
    host_match: Rect,
    host_fixed: Rect,
    aspect_letterbox: Rect,
    aspect_fill: Rect,
    quality_label_y: i32,
    quality: Vec<(QualityPreset, &'static str, Rect)>,
    quality_hint_y: i32,
    apply: Rect,
    close: Rect,
    error_y: i32,
}

struct BarTab {
    index: usize,
    rect: Rect,
    close: Rect,
}

struct BarButton {
    label: &'static str,
    fill: u32,
    hit: Hit,
    rect: Rect,
}

struct TopBarLayout {
    height: i32,
    home: Rect,
    prev: Rect,
    next: Rect,
    tabs: Vec<BarTab>,
    mbps: Option<Rect>,
    actions: Vec<BarButton>,
}

struct DisconnectCardLayout {
    card: Rect,
    title_y: i32,
    body_y: i32,
    reconnect: Rect,
    close: Rect,
}

#[derive(Clone, Copy)]
struct Rect {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl Rect {
    fn contains(self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x)
            && y >= f64::from(self.y)
            && x < f64::from(self.x + self.w)
            && y < f64::from(self.y + self.h)
    }
}

#[derive(Clone, Copy)]
enum Hit {
    None,
    Desktop,
    Prev,
    Next,
    Pin,
    Mode,
    Disconnect,
    Reconnect,
    Refresh,
    NewWindow,
    ConnectNewWindow,
    PopOut,
    NextMonitor,
    Tab(usize),
    Saved(usize),
    Field(usize),
    Connect,
    Cancel,
    Quit,
    ForgetCert,
    Home,
    CloseTab(usize),
    BarDrag,
    SaveProfile,
    RemoveSaved,
    ToggleRememberPassword,
    #[cfg(feature = "entra-auth")]
    ToggleEntraAuth,
    NewEntry,
    ActiveSession(usize),
    Display,
    DisplayPreset(u8),
    DisplayApply,
    DisplayClose,
    DisplayField(usize),
    DisplayHostMatch,
    DisplayHostFixed,
    DisplayAspectLetterbox,
    DisplayAspectFill,
    DisplayQuality(QualityPreset),
    FormDisplay,
}

enum PaneAction {
    OpenNewWindow,
    ConnectInNewWindow {
        saved: SavedConnection,
        password: String,
    },
    PopOutSession(Session),
    CycleMonitor,
    StoreChanged,
    CloseWindow,
}

struct Pane {
    proxy: EventLoopProxy<SessionEvent>,
    window: Option<(Arc<Window>, Surface<winit::event_loop::OwnedDisplayHandle, Arc<Window>>)>,
    sessions: Vec<Session>,
    active: usize,
    next_id: Arc<AtomicU64>,
    store: Store,
    clipboard: ClipboardHub,
    grab: Grab,
    form: Form,
    form_open: bool,
    tabbed: bool,
    pinned: bool,
    bar_shown: bool,
    pointer: (f64, f64),
    pointer_inside: bool,
    mods: Mods,
    lctrl_held: bool,
    rctrl_held: bool,
    /// Session whose remote keyboard is currently in step with this one.
    keyboard_owner: Option<u64>,
    local_release: bool,
    chrome_keys: bool,
    focused: bool,
    resize_at: Option<Instant>,
    suppress_text: bool,
    key_note: String,
    exit_requested: bool,
    last_saved_click: Option<(usize, Instant)>,
    fullscreen_suspended: bool,
    display_open: bool,
    display_draft: DisplaySettings,
    display_w_input: String,
    display_h_input: String,
    display_focus: usize,
    display_error: String,
    /// Display panel edits bookmark settings before connect (Home form).
    display_for_form: bool,
    surface_size: (u32, u32),
    cached_scale: f64,
    dirty: std::cell::Cell<bool>,
    preferred_monitor: Option<MonitorHandle>,
    monitor_count: usize,
    window_count: usize,
    pending: Vec<PaneAction>,
}

impl Pane {
    fn new(
        proxy: EventLoopProxy<SessionEvent>,
        window: Arc<Window>,
        surface: Surface<winit::event_loop::OwnedDisplayHandle, Arc<Window>>,
        store: Store,
        clipboard: ClipboardHub,
        next_id: Arc<AtomicU64>,
        tabbed: bool,
        preferred_monitor: Option<MonitorHandle>,
        monitor_count: usize,
        window_count: usize,
    ) -> Self {
        let pinned = store.pinned();
        let cached_scale = window.scale_factor();
        Self {
            proxy,
            window: Some((window, surface)),
            sessions: Vec::new(),
            active: 0,
            next_id,
            store,
            clipboard,
            grab: Grab::new(),
            form: Form::new(),
            form_open: true,
            tabbed,
            pinned,
            bar_shown: false,
            pointer: (0.0, 0.0),
            pointer_inside: false,
            mods: Mods::default(),
            lctrl_held: false,
            rctrl_held: false,
            keyboard_owner: None,
            local_release: false,
            chrome_keys: false,
            focused: true,
            resize_at: None,
            suppress_text: false,
            key_note: String::new(),
            exit_requested: false,
            last_saved_click: None,
            fullscreen_suspended: false,
            display_open: false,
            display_draft: DisplaySettings::default(),
            display_w_input: String::new(),
            display_h_input: String::new(),
            display_focus: 0,
            display_error: String::new(),
            display_for_form: false,
            surface_size: (0, 0),
            cached_scale,
            dirty: std::cell::Cell::new(false),
            preferred_monitor,
            monitor_count,
            window_count,
            pending: Vec::new(),
        }
    }

    fn window_id(&self) -> Option<WindowId> {
        self.window.as_ref().map(|(window, _)| window.id())
    }

    fn window_arc(&self) -> Option<Arc<Window>> {
        self.window.as_ref().map(|(window, _)| Arc::clone(window))
    }

    fn alloc_session_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn release_grab_now(&mut self) {
        if let Some((window, _)) = &self.window {
            let window = Arc::clone(window);
            self.grab.set(&window, false);
        }
    }

    fn close_all_sessions(&mut self) {
        self.release_grab_now();
        for session in &mut self.sessions {
            session::release_keys(session);
            session::close(session);
        }
        self.sessions.clear();
    }

    fn open_display_panel(&mut self) {
        if self.form_open {
            self.display_for_form = true;
            self.display_draft = self.form.display;
        } else if let Some(session) = self.sessions.get(self.active) {
            self.display_for_form = false;
            self.display_draft = session.display;
        } else {
            self.display_for_form = true;
            self.display_draft = self.form.display;
        }
        let (w, h) = self.display_draft.resolution();
        self.display_w_input = w.to_string();
        self.display_h_input = h.to_string();
        self.display_error.clear();
        self.display_open = true;
        self.chrome_keys = true;
        self.bar_shown = true;
        if let Some(session) = self.sessions.get_mut(self.active) {
            session::release_keys(session);
        }
        self.sync_grab();
        self.request_redraw();
    }

    fn parse_display_draft(&self) -> Result<DisplaySettings, String> {
        let width = self
            .display_w_input
            .trim()
            .parse::<u16>()
            .map_err(|_| "Width must be a number between 640 and 8192.".to_owned())?;
        let height = self
            .display_h_input
            .trim()
            .parse::<u16>()
            .map_err(|_| "Height must be a number between 480 and 8192.".to_owned())?;
        Ok(DisplaySettings {
            width,
            height,
            host_resize: self.display_draft.host_resize,
            view_aspect: self.display_draft.view_aspect,
            quality: self.display_draft.quality,
        }
        .clamped())
    }

    fn apply_display_settings(&mut self) {
        let settings = match self.parse_display_draft() {
            Ok(settings) => settings,
            Err(error) => {
                self.display_error = error;
                self.request_redraw();
                return;
            }
        };
        self.display_error.clear();
        let previous_quality = if self.display_for_form {
            self.form.display.quality
        } else {
            self.sessions
                .get(self.active)
                .map(|session| session.display.quality)
                .unwrap_or(self.display_draft.quality)
        };
        let quality_changed = previous_quality != settings.quality;
        self.display_draft = settings;
        if self.display_for_form {
            self.form.display = settings;
            if let Some(snapshot) = self.form.saved_snapshot.as_mut() {
                snapshot.display = settings;
            }
            self.display_for_form = false;
            self.display_open = false;
            self.chrome_keys = false;
            self.request_redraw();
            return;
        }
        let should_reconnect = quality_changed
            && self
                .sessions
                .get(self.active)
                .is_some_and(|session| session.connected || session.handshake_started.is_some());
        let mut bookmarked = None;
        if let Some(session) = self.sessions.get_mut(self.active) {
            session.display = settings;
            session.saved.display = settings;
            session.last_resize = None;
            if let Some(snapshot) = self.form.saved_snapshot.as_mut() {
                if crate::store::same_connection(snapshot, &session.saved) {
                    snapshot.display = settings;
                }
            }
            bookmarked = Some(session.saved.clone());
        }
        if let Some(saved) = bookmarked {
            if self
                .store
                .connections()
                .iter()
                .any(|entry| crate::store::same_connection(entry, &saved))
            {
                self.store.remember(saved);
                self.pending.push(PaneAction::StoreChanged);
            }
        }
        self.display_for_form = false;
        self.display_open = false;
        self.chrome_keys = false;
        if should_reconnect {
            self.reconnect_active();
        } else {
            self.schedule_resize();
        }
        self.request_redraw();
    }

    fn remote_desktop_size(&self, session: &Session, size: PhysicalSize<u32>) -> (u16, u16) {
        match session.display.host_resize {
            HostResizeMode::MatchWindow => {
                let content = self.content(size);
                (
                    (content.w as u32).clamp(640, 8192) as u16,
                    (content.h as u32).clamp(480, 8192) as u16,
                )
            }
            HostResizeMode::Fixed => session.display.resolution(),
        }
    }

    fn load_saved(&mut self, index: usize) {
        let Some(saved) = self.store.connections().get(index).cloned() else {
            return;
        };
        let password = self.store.password(&saved).unwrap_or_default();
        self.form.saved_snapshot = Some(saved.clone());
        self.form.name = saved.name;
        self.form.host = saved.host;
        self.form.user = saved.user;
        self.form.domain = saved.domain;
        self.form.password = password;
        self.form.entra = saved.entra;
        self.form.display = saved.display;
        self.form.selected = Some(index);
        self.form.focus = 0;
        self.form.error.clear();
    }

    fn sync_form_from_connection(&mut self, saved: &SavedConnection) {
        let profile = self
            .store
            .connections()
            .iter()
            .find(|entry| crate::store::same_connection(entry, saved))
            .cloned()
            .unwrap_or_else(|| saved.clone());
        let password = if profile.entra {
            String::new()
        } else {
            self.store.password(&profile).unwrap_or_default()
        };
        self.form.saved_snapshot = self
            .store
            .connections()
            .iter()
            .find(|entry| crate::store::same_connection(entry, saved))
            .cloned();
        let key = profile.clone();
        self.form.name = profile.name;
        self.form.host = profile.host;
        self.form.user = profile.user;
        self.form.domain = profile.domain;
        self.form.password = password;
        self.form.entra = profile.entra;
        self.form.display = profile.display;
        self.form.selected = self
            .store
            .connections()
            .iter()
            .position(|entry| crate::store::same_connection(entry, &key));
        self.form.error.clear();
    }

    fn update_session_names(&mut self, connection: &SavedConnection) {
        for session in &mut self.sessions {
            if crate::store::same_connection(&session.saved, connection) {
                session.saved.name = connection.name.clone();
                session.saved.entra = connection.entra;
                session.saved.display = connection.display;
            }
        }
    }

    fn switch_session(&mut self, index: usize) {
        if index >= self.sessions.len() {
            return;
        }
        if index != self.active {
            if let Some(session) = self.sessions.get_mut(self.active) {
                session::release_keys(session);
            }
            self.active = index;
        }
        self.form_open = false;
        self.display_open = false;
        self.chrome_keys = false;
        self.local_release = false;
        self.fullscreen_suspended = false;
        self.apply_mode();
    }

    fn sidebar_layout(&self, card_x: i32, card_y: i32, list_w: i32, font: i32) -> SidebarLayout {
        let mut y = card_y + self.p(52);
        let mut open_rows = Vec::new();
        let open_header_y = if self.sessions.is_empty() {
            None
        } else {
            let header = y;
            y += font * 8 + self.p(6);
            for (index, session) in self.sessions.iter().enumerate().take(8) {
                let rect = Rect {
                    x: card_x + self.p(12),
                    y,
                    w: list_w,
                    h: self.p(28),
                };
                open_rows.push((index, rect));
                let _ = session;
                y += self.p(32);
            }
            y += self.p(10);
            Some(header)
        };
        let saved_header_y = y;
        y += font * 8 + self.p(6);
        let saved_hint_y = if self.store.connections().is_empty() {
            y += self.p(28);
            None
        } else {
            let hy = y;
            y += font * 8 + self.p(6);
            Some(hy)
        };
        let new_entry = Rect {
            x: card_x + self.p(12),
            y,
            w: list_w,
            h: self.p(28),
        };
        y += self.p(32);
        let mut saved_rows = Vec::new();
        for index in 0..self.store.connections().len().min(10) {
            let rect = Rect {
                x: card_x + self.p(12),
                y,
                w: list_w,
                h: self.p(28),
            };
            saved_rows.push((index, rect));
            y += self.p(32);
        }
        SidebarLayout {
            open_header_y,
            open_rows,
            saved_header_y,
            saved_hint_y,
            new_entry,
            saved_rows,
        }
    }

    fn form_layout(&self, size: PhysicalSize<u32>) -> FormLayout {
        let font = self.font();
        let glyph = self.glyph_h();
        let pad = self.p(20);
        let card_w = (size.width as i32 - self.p(40)).clamp(self.p(700), self.p(1200));
        let card_h = (size.height as i32 - self.p(40)).clamp(self.p(520), self.p(900));
        let card = Rect {
            x: (size.width as i32 - card_w) / 2,
            y: (size.height as i32 - card_h) / 2,
            w: card_w,
            h: card_h,
        };
        let list_w = self.p(280).min(card.w / 3);
        let sidebar = self.sidebar_layout(card.x, card.y, list_w, font);
        let fields_x = card.x + list_w + self.p(36);
        let field_w = (card.x + card.w - self.p(20) - fields_x).max(self.p(280));
        let details_y = card.y + self.p(52);
        let mut fy = details_y + glyph + self.p(10);
        let field_h = self.button_h();
        let mut fields = [Rect { x: 0, y: 0, w: 0, h: 0 }; FORM_FIELDS];
        for field in &mut fields {
            fy += glyph + self.p(6);
            *field = Rect {
                x: fields_x,
                y: fy,
                w: field_w,
                h: field_h,
            };
            fy += field_h + self.p(10);
        }
        let display_label_y = fy + self.p(4);
        let display_summary_y = display_label_y + glyph + self.p(6);
        let configure_w = self.button_w("Configure");
        let display_btn = Rect {
            x: fields_x + field_w - configure_w,
            y: display_summary_y - self.p(4),
            w: configure_w,
            h: field_h,
        };
        fy = display_btn.y + display_btn.h + self.p(12);
        let check_h = glyph + self.p(10);
        let remember = Rect {
            x: fields_x,
            y: fy,
            w: field_w,
            h: check_h,
        };
        fy += check_h;
        #[cfg(feature = "entra-auth")]
        let entra = {
            let rect = Rect {
                x: fields_x,
                y: fy,
                w: field_w,
                h: check_h,
            };
            fy += check_h;
            Some(rect)
        };
        #[cfg(not(feature = "entra-auth"))]
        let entra = None;
        fy += self.p(8);
        let connect_label = if self.sessions.is_empty() { "Connect" } else { "Add tab" };
        let back_label = if self.sessions.is_empty() {
            if self.window_count > 1 { "Close" } else { "Quit" }
        } else {
            "Back"
        };
        let gap = self.p(10);
        let bh = self.button_h();
        let mut bx = fields_x;
        let mut by = fy;
        let place = |bx: &mut i32, by: &mut i32, label: &str| {
            let w = self.button_w(label);
            if *bx > fields_x && *bx + w > fields_x + field_w {
                *bx = fields_x;
                *by += bh + gap;
            }
            let rect = Rect {
                x: *bx,
                y: *by,
                w,
                h: bh,
            };
            *bx += w + gap;
            rect
        };
        let save = place(&mut bx, &mut by, "Save");
        let connect = place(&mut bx, &mut by, connect_label);
        let new_window = place(&mut bx, &mut by, "New win");
        let remove = place(&mut bx, &mut by, "Remove");
        let back = place(&mut bx, &mut by, back_label);
        let message_y = by + bh + self.p(16);
        let hint_y = card.y + card.h - self.p(28);
        let forget = if self.forget_cert_host().is_some() {
            let w = self.button_w("Forget certificate");
            Some(Rect {
                x: card.x + card.w - w - pad,
                y: card.y + card.h - self.button_h() - self.p(12),
                w,
                h: self.button_h(),
            })
        } else {
            None
        };
        FormLayout {
            card,
            list_w,
            sidebar,
            fields_x,
            details_y,
            fields,
            display_label_y,
            display_summary_y,
            display_btn,
            remember,
            entra,
            save,
            connect,
            new_window,
            remove,
            back,
            forget,
            hint_y,
            message_y,
        }
    }

    fn connection_from_form(&self) -> Option<SavedConnection> {
        self.form.as_saved()
    }

    fn persist_profile(&mut self) -> bool {
        let Some(connection) = self.form.as_saved() else {
            self.form.error = if self.form.entra {
                "Host is required to save.".to_owned()
            } else {
                "Host and user are required to save.".to_owned()
            };
            self.request_redraw();
            return false;
        };
        let previous = self.form.saved_snapshot.clone().or_else(|| {
            self.form
                .selected
                .and_then(|index| self.store.connections().get(index).cloned())
        });
        let password = if connection.entra || self.form.password.is_empty() {
            None
        } else {
            Some(self.form.password.as_str())
        };
        let remember_password = !connection.entra && self.form.remember_password;
        let mut connection = connection;
        if let Some(session) = self.sessions.get(self.active) {
            if crate::store::same_connection(&session.saved, &connection) {
                connection.display = session.display;
            }
        }
        match self.store.replace(
            previous.as_ref(),
            connection.clone(),
            password,
            remember_password,
            !connection.entra,
        ) {
            Ok(()) => {
                self.update_session_names(&connection);
                let is_entra = connection.entra;
                self.form.saved_snapshot = Some(connection);
                self.form.selected = self
                    .store
                    .connections()
                    .iter()
                    .position(|entry| {
                        self.form
                            .saved_snapshot
                            .as_ref()
                            .is_some_and(|saved| crate::store::same_connection(entry, saved))
                    });
                self.form.error.clear();
                self.key_note = if is_entra {
                    "Saved Entra bookmark (uses browser MFA, no password stored).".to_owned()
                } else if self.form.remember_password {
                    "Saved server and password.".to_owned()
                } else {
                    "Saved server (password not stored).".to_owned()
                };
                self.pending.push(PaneAction::StoreChanged);
                self.request_redraw();
                true
            }
            Err(error) => {
                self.form.error = format!("Could not save the password ({error}). Server details were kept.");
                self.store.remember(connection.clone());
                self.form.saved_snapshot = Some(connection);
                self.pending.push(PaneAction::StoreChanged);
                self.request_redraw();
                false
            }
        }
    }

    fn remove_saved_profile(&mut self) {
        let remove = self
            .form
            .saved_snapshot
            .clone()
            .or_else(|| {
                self.form
                    .selected
                    .and_then(|index| self.store.connections().get(index).cloned())
            })
            .or_else(|| self.connection_from_form());
        if let Some(connection) = remove {
            self.store.forget(&connection);
            self.pending.push(PaneAction::StoreChanged);
        }
        self.form = Form::new();
        self.key_note = "Removed the saved server.".to_owned();
        self.request_redraw();
    }

    fn cancel_connect(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        self.close_active();
        self.form_open = true;
        self.apply_mode();
    }

    fn open_servers_menu(&mut self) {
        let snapshot = self.sessions.get(self.active).map(|session| session.saved.clone());
        if let Some(saved) = snapshot {
            self.sync_form_from_connection(&saved);
        }
        self.form_open = true;
        self.form.error.clear();
        self.key_note.clear();
        self.chrome_keys = true;
        self.bar_shown = true;
        if let Some(session) = self.sessions.get_mut(self.active) {
            session::release_keys(session);
        }
        self.sync_grab();
        self.apply_mode();
        self.request_redraw();
    }

    fn release_to_ubuntu(&mut self) {
        self.local_release = true;
        self.chrome_keys = true;
        self.bar_shown = true;
        if let Some(session) = self.sessions.get_mut(self.active) {
            session::release_keys(session);
        }
        if let Some((window, _)) = &self.window {
            if !self.tabbed && !self.form_open && window.fullscreen().is_some() {
                window.set_fullscreen(None);
                self.fullscreen_suspended = true;
            }
        }
        self.sync_grab();
        self.request_redraw();
    }

    fn resume_remote_focus(&mut self) {
        self.local_release = false;
        self.fullscreen_suspended = false;
        self.chrome_keys = false;
        if let Some((window, _)) = &self.window {
            if !self.tabbed && !self.form_open && self.sessions.get(self.active).is_some_and(|s| s.connected) {
                window.set_fullscreen(Some(Fullscreen::Borderless(self.preferred_monitor.clone())));
            }
        }
        self.sync_keyboard();
        self.sync_grab();
        self.update_bar();
        self.request_redraw();
    }

    fn close_tab(&mut self, index: usize) {
        if index >= self.sessions.len() {
            return;
        }
        if let Some(session) = self.sessions.get_mut(self.active) {
            session::release_keys(session);
        }
        if self.active == index {
            let session = self.sessions.remove(index);
            if self.active >= self.sessions.len() {
                self.active = self.sessions.len().saturating_sub(1);
            }
            session::close(&session);
        } else {
            let session = self.sessions.remove(index);
            if self.active > index {
                self.active -= 1;
            }
            session::close(&session);
        }
        if self.sessions.is_empty() {
            self.form_open = true;
            self.chrome_keys = false;
        }
        self.apply_mode();
    }

    fn forget_cert_host(&self) -> Option<String> {
        let form_host = self.form.host.trim();
        let error_lower = self.form.error.to_ascii_lowercase();
        let cert_error = error_lower.contains("certificate")
            || error_lower.contains("unknownissuer")
            || error_lower.contains("tls upgrade");
        if !form_host.is_empty() && cert_error && self.store.has_certificate(form_host) {
            return Some(form_host.to_owned());
        }
        self.sessions
            .get(self.active)
            .filter(|session| session.failed && self.store.has_certificate(&session.saved.host))
            .map(|session| session.saved.host.clone())
    }

    fn connection_error_message(&self, host: &str, error: &ironrdp::connector::ConnectorError) -> String {
        let mut parts = vec![error.to_string()];
        let mut source = error.source();
        while let Some(next) = source {
            if !parts.iter().any(|existing| existing == &next.to_string()) {
                parts.push(next.to_string());
            }
            source = next.source();
        }
        let mut message = parts.join(": ");
        if (message.contains("UnknownIssuer") || message.contains("invalid peer certificate"))
            && self.store.has_certificate(host)
        {
            return format!(
                "Server certificate changed for {host}. Click Forget certificate below to trust the new one."
            );
        }
        if message.contains("CredSSP") || message.contains("RDSAAD") || message.contains("Entra") {
            message.push_str(
                ". For Entra-joined PCs (e.g. WORK-PC-01), enable “Entra web sign-in”, use the PC hostname (not its IP), and your work email. Password auth will not work for modern Entra RDP.",
            );
        }
        message
    }

    fn scale(&self) -> f64 {
        self.window
            .as_ref()
            .map(|(window, _)| window.scale_factor())
            .unwrap_or(self.cached_scale)
    }

    fn p(&self, logical: impl LogicalPx) -> i32 {
        (logical.to_logical() * self.scale()).round() as i32
    }

    fn font(&self) -> i32 {
        (self.scale() * 2.0).round().clamp(2.0, 4.0) as i32
    }

    fn glyph_h(&self) -> i32 {
        self.font() * 8
    }

    fn button_h(&self) -> i32 {
        (self.glyph_h() + self.p(14)).max(self.p(32))
    }

    fn button_w(&self, label: &str) -> i32 {
        text_width(label, self.font()) + self.p(24)
    }

    fn request_redraw(&self) {
        self.dirty.set(true);
    }

    fn wants_grab(&self) -> bool {
        self.focused
            && !self.local_release
            && !self.form_open
            && !self.display_open
            && self.sessions.get(self.active).is_some_and(|session| session.connected)
    }

    fn sync_grab(&mut self) {
        let on = self.wants_grab();
        let Some((window, _)) = &self.window else {
            return;
        };
        let window = Arc::clone(window);
        self.grab.set(&window, on);
    }

    fn update_bar(&mut self) {
        let was = self.bar_shown;
        if self
            .sessions
            .get(self.active)
            .is_some_and(|session| !session.connected && !session.failed && !self.form_open)
        {
            self.bar_shown = true;
        } else if self.tabbed || self.sessions.is_empty() || (self.form_open && !self.chrome_keys) {
            self.bar_shown = false;
        } else if self.pinned || self.chrome_keys {
            self.bar_shown = true;
        } else if !self.pointer_inside {
            self.bar_shown = false;
        } else {
            let y = self.pointer.1;
            let hot = f64::from(self.p(HOT_LOGICAL));
            let bar = f64::from(self.p(BAR_LOGICAL));
            self.bar_shown = y <= hot || (self.bar_shown && y <= bar);
        }
        if was != self.bar_shown {
            self.request_redraw();
        }
    }

    fn content(&self, size: PhysicalSize<u32>) -> Rect {
        let tab = if self.tabbed { self.p(TAB_LOGICAL) } else { 0 };
        Rect {
            x: 0,
            y: tab,
            w: size.width as i32,
            h: (size.height as i32 - tab).max(1),
        }
    }

    fn schedule_resize(&mut self) {
        self.resize_at = Some(Instant::now() + Duration::from_millis(200));
    }

    fn send_resize(&mut self) {
        self.resize_at = None;
        if self.local_release || self.fullscreen_suspended || self.form_open || self.display_open {
            return;
        }
        let Some((window, _)) = &self.window else {
            return;
        };
        let size = window.inner_size();
        let Some(session) = self.sessions.get(self.active) else {
            return;
        };
        if !session.connected {
            return;
        }
        let (width, height) = self.remote_desktop_size(session, size);
        if (session.width, session.height) == (width, height) || session.last_resize == Some((width, height)) {
            return;
        }
        let scale = (self.scale() * 100.0).round().clamp(100.0, 500.0) as u32;
        if let Some(session) = self.sessions.get_mut(self.active) {
            session::resize(session, width, height, scale);
            session.last_resize = Some((width, height));
        }
    }

    fn desktop_target(&self) -> (u16, u16) {
        let Some((window, _)) = &self.window else {
            return (1280, 720);
        };
        if self.tabbed {
            let content = self.content(window.inner_size());
            return (
                (content.w as u32).clamp(640, 8192) as u16,
                (content.h as u32).clamp(480, 8192) as u16,
            );
        }
        let size = window.current_monitor().map(|monitor| monitor.size()).unwrap_or_else(|| window.inner_size());
        (
            size.width.clamp(640, 8192) as u16,
            size.height.clamp(480, 8192) as u16,
        )
    }

    fn awaiting_browser_auth(&self) -> bool {
        self.sessions.get(self.active).is_some_and(|session| {
            session.saved.entra && !session.connected && !session.failed && session.handshake_started.is_none()
        })
    }

    fn sync_background_suppression(&mut self) {
        let active = self.active;
        for (index, session) in self.sessions.iter_mut().enumerate() {
            if session.connected && !session.failed {
                session::set_output_suppressed(session, index != active);
            }
        }
    }

    fn apply_mode(&mut self) {
        let want_fullscreen = !self.tabbed && !self.fullscreen_suspended && !self.awaiting_browser_auth();
        let mut mode_changed = false;
        if let Some((window, _)) = &self.window {
            let is_fullscreen = window.fullscreen().is_some();
            if is_fullscreen != want_fullscreen {
                mode_changed = true;
                if want_fullscreen {
                    window.set_fullscreen(Some(Fullscreen::Borderless(self.preferred_monitor.clone())));
                } else {
                    window.set_fullscreen(None);
                }
            }
            let title = self
                .sessions
                .get(self.active)
                .map(|session| format!("LinuxRDP — {}", session::label(&session.saved)))
                .unwrap_or_else(|| "LinuxRDP".to_owned());
            window.set_title(&title);
        }
        self.update_bar();
        self.sync_background_suppression();
        if mode_changed {
            self.schedule_resize();
        }
        self.sync_grab();
        self.request_redraw();
    }

    fn prepare_connect_from_form(&mut self) -> Option<(SavedConnection, String)> {
        let host = self.form.host.trim().to_owned();
        let user = self.form.user.trim().to_owned();
        if host.is_empty() || (user.is_empty() && !self.form.entra) {
            self.form.error = if self.form.entra {
                "Host is required.".to_owned()
            } else {
                "Host and user are required.".to_owned()
            };
            self.request_redraw();
            return None;
        }
        #[cfg(feature = "entra-auth")]
        if self.form.entra {
            if crate::entra_login::host_looks_like_ip(&host) {
                self.form.error =
                    "Entra RDP requires the computer name (e.g. WORK-PC-01), not an IP address.".to_owned();
                self.request_redraw();
                return None;
            }
            if !user.is_empty() && !user.contains('@') {
                self.form.error =
                    "User for Entra must be a work email (UPN), e.g. name@company.com (or leave blank).".to_owned();
                self.request_redraw();
                return None;
            }
        }

        let saved = SavedConnection {
            name: self.form.name.trim().to_owned(),
            host,
            user,
            domain: self.form.domain.trim().to_owned(),
            entra: self.form.entra,
            display: self.form.display,
        };
        let typed_password = !saved.entra && !self.form.password.is_empty();
        let password = if saved.entra {
            String::new()
        } else if typed_password {
            self.form.password.clone()
        } else {
            self.store.password(&saved).unwrap_or_default()
        };
        if password.is_empty() && !saved.entra {
            self.form.error = "Password is empty. Type it, or uncheck Save password if you already stored it.".to_owned();
            self.request_redraw();
            return None;
        }
        let previous = self.form.saved_snapshot.clone().or_else(|| {
            self.form
                .selected
                .and_then(|index| self.store.connections().get(index).cloned())
        });
        if let Err(error) = self.store.replace(
            previous.as_ref(),
            saved.clone(),
            if typed_password {
                Some(self.form.password.as_str())
            } else {
                None
            },
            !saved.entra && self.form.remember_password,
            typed_password,
        ) {
            self.key_note = format!("Connected without saving the password ({error}).");
        } else {
            self.form.saved_snapshot = Some(saved.clone());
            self.update_session_names(&saved);
            self.key_note.clear();
        }
        self.pending.push(PaneAction::StoreChanged);
        Some((saved, password))
    }

    fn connect(&mut self) {
        let Some((saved, password)) = self.prepare_connect_from_form() else {
            return;
        };
        self.connect_prepared(saved, password);
    }

    fn connect_prepared(&mut self, saved: SavedConnection, password: String) {
        let desktop = match saved.display.host_resize {
            HostResizeMode::Fixed => saved.display.resolution(),
            HostResizeMode::MatchWindow => self.desktop_target(),
        };
        let scale = (self.scale() * 100.0).round().clamp(100.0, 500.0) as u32;
        let id = self.alloc_session_id();
        match session::start(
            self.proxy.clone(),
            id,
            saved,
            password,
            desktop,
            scale,
            self.store.clone(),
            self.clipboard.clone(),
        ) {
            Ok(session) => {
                self.sessions.push(session);
                self.active = self.sessions.len() - 1;
                self.form_open = false;
                self.form.error.clear();
                self.chrome_keys = false;
                self.local_release = false;
                self.fullscreen_suspended = false;
                self.apply_mode();
            }
            Err(error) => {
                self.form.error = error.to_string();
                self.request_redraw();
            }
        }
    }

    fn connect_in_new_window(&mut self) {
        if self.form.host.trim().is_empty() {
            self.pending.push(PaneAction::OpenNewWindow);
            return;
        }
        let Some((saved, password)) = self.prepare_connect_from_form() else {
            return;
        };
        if !self.sessions.is_empty() {
            self.form_open = false;
            self.chrome_keys = false;
            self.apply_mode();
        }
        self.pending
            .push(PaneAction::ConnectInNewWindow { saved, password });
    }

    fn pop_out_active(&mut self) {
        if self.sessions.len() < 2 || self.active >= self.sessions.len() {
            return;
        }
        let mut session = self.sessions.remove(self.active);
        session::release_keys(&mut session);
        if self.active >= self.sessions.len() {
            self.active = self.sessions.len().saturating_sub(1);
        }
        self.apply_mode();
        self.pending.push(PaneAction::PopOutSession(session));
    }

    fn adopt_session(&mut self, mut session: Session) {
        if session.connected && !session.failed {
            session::set_output_suppressed(&mut session, false);
        }
        self.sessions.push(session);
        self.active = self.sessions.len() - 1;
        self.form_open = false;
        self.chrome_keys = false;
        self.local_release = false;
        self.fullscreen_suspended = false;
        self.apply_mode();
        self.schedule_resize();
        if let Some(active) = self.sessions.get(self.active) {
            if active.connected && !active.failed {
                session::refresh_display(active);
            }
        }
    }

    fn reconnect_active(&mut self) {
        let Some(old) = self.sessions.get(self.active) else {
            return;
        };
        let index = self.active;
        let saved = old.saved.clone();
        let display = old.display;
        let password = if saved.entra {
            String::new()
        } else {
            self.store.password(&saved).unwrap_or_default()
        };
        if password.is_empty() && !saved.entra {
            self.sync_form_from_connection(&saved);
            self.form.error = "Type the password to reconnect.".to_owned();
            self.form_open = true;
            self.apply_mode();
            return;
        }
        let desktop = match display.host_resize {
            HostResizeMode::Fixed => display.resolution(),
            HostResizeMode::MatchWindow => self.desktop_target(),
        };
        let scale = (self.scale() * 100.0).round().clamp(100.0, 500.0) as u32;
        let id = self.alloc_session_id();
        let mut connect_saved = saved.clone();
        connect_saved.display = display;
        match session::start(
            self.proxy.clone(),
            id,
            connect_saved,
            password,
            desktop,
            scale,
            self.store.clone(),
            self.clipboard.clone(),
        ) {
            Ok(new_session) => {
                let mut prev = std::mem::replace(&mut self.sessions[index], new_session);
                session::release_keys(&mut prev);
                session::close(&prev);
                self.form_open = false;
                self.display_open = false;
                self.chrome_keys = false;
                self.local_release = false;
                self.apply_mode();
            }
            Err(error) => {
                self.sync_form_from_connection(&saved);
                self.form.error = error.to_string();
                self.form_open = true;
                self.apply_mode();
            }
        }
    }

    fn close_active(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        let mut session = self.sessions.remove(self.active.min(self.sessions.len().saturating_sub(1)));
        if self.active >= self.sessions.len() {
            self.active = self.sessions.len().saturating_sub(1);
        }
        session::release_keys(&mut session);
        session::close(&session);
        if self.sessions.is_empty() {
            self.form_open = true;
            self.chrome_keys = false;
        }
        self.apply_mode();
    }

    fn abort_handshake(&mut self, index: usize, message: String) {
        let saved = self.sessions.get(index).map(|session| session.saved.clone());
        let prev_password = self.form.password.clone();
        if let Some(session) = self.sessions.get(index) {
            session::close(session);
        }
        if index < self.sessions.len() {
            self.active = index;
            self.close_active();
        }
        if let Some(saved) = saved {
            self.sync_form_from_connection(&saved);
            if self.form.password.is_empty() && !prev_password.is_empty() {
                self.form.password = prev_password;
            }
        }
        self.form.error = message;
        self.form_open = true;
        self.apply_mode();
    }

    fn fail_stale_handshakes(&mut self) {
        let now = Instant::now();
        let stale: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                !session.connected
                    && !session.failed
                    && session
                        .handshake_started
                        .is_some_and(|started| now.duration_since(started) >= HANDSHAKE_TIMEOUT)
            })
            .map(|(index, _)| index)
            .collect();
        for index in stale.into_iter().rev() {
            tracing::warn!(index, "rdp handshake timed out");
            let is_entra = self.sessions.get(index).is_some_and(|session| session.saved.entra);
            let message = if is_entra {
                "Timed out connecting to the remote PC after Microsoft sign-in.".to_owned()
            } else {
                "Timed out during sign-in (TLS/NLA). Type the Windows password and Connect again.".to_owned()
            };
            self.abort_handshake(index, message);
        }

        let blank: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter(|(_, session)| {
                session.connected
                    && !session.failed
                    && session.frame.is_empty()
                    && session
                        .connected_at
                        .is_some_and(|started| now.duration_since(started) >= FIRST_FRAME_TIMEOUT)
            })
            .map(|(index, _)| index)
            .collect();
        for index in blank.into_iter().rev() {
            let (host, is_entra) = self
                .sessions
                .get(index)
                .map(|session| (session.saved.host.clone(), session.saved.entra))
                .unwrap_or_else(|| ("the remote PC".to_owned(), false));
            tracing::warn!(index, %host, "remote desktop stayed blank after connect");
            let message = if is_entra {
                format!(
                    "{host} finished Microsoft sign-in, and the remote desktop is still blank. Connect again."
                )
            } else {
                format!("{host} connected, and the remote desktop is still blank. Connect again.")
            };
            self.abort_handshake(index, message);
        }
    }

    fn cycle(&mut self, dir: isize) {
        if self.sessions.len() < 2 || self.form_open || self.display_open {
            return;
        }
        let len = self.sessions.len() as isize;
        let next = (self.active as isize + dir).rem_euclid(len) as usize;
        self.switch_session(next);
        self.request_redraw();
    }

    fn show_bar(&mut self) {
        if self.sessions.is_empty() {
            return;
        }
        self.chrome_keys = true;
        self.bar_shown = true;
        if let Some(session) = self.sessions.get_mut(self.active) {
            session::release_keys(session);
        }
        self.sync_grab();
        self.request_redraw();
    }

    fn forward_ops(&mut self, operations: impl IntoIterator<Item = ironrdp::input::Operation>) {
        if self.form_open || self.display_open || self.chrome_keys || self.local_release {
            return;
        }
        if let Some(session) = self.sessions.get_mut(self.active) {
            if session.connected {
                let operations: Vec<_> = operations.into_iter().collect();
                let only_motion = operations
                    .iter()
                    .all(|operation| matches!(operation, ironrdp::input::Operation::MouseMove(_)));
                if !session::send_fast_path(session, operations) && !only_motion {
                    // A dropped release would leave the key stuck remotely; resync once there is room.
                    self.keyboard_owner = None;
                }
            }
        }
    }

    /// Modifiers to hold remotely. Right Ctrl is the local window key, so it stays here.
    fn remote_mods(&self) -> Mods {
        let mut mods = self.mods;
        if self.rctrl_held && !self.lctrl_held {
            mods.ctrl = false;
        }
        mods
    }

    fn keyboard_target(&self) -> Option<u64> {
        if !self.focused || self.local_release || self.chrome_keys || self.form_open || self.display_open {
            return None;
        }
        self.sessions
            .get(self.active)
            .filter(|session| session.connected && !session.failed)
            .map(|session| session.id)
    }

    /// Each time a session takes the keyboard (tab or window switch, focus, reconnect), clear any
    /// stuck keys on the remote PC and match its lock keys to this computer.
    fn sync_keyboard(&mut self) {
        let target = self.keyboard_target();
        if target == self.keyboard_owner {
            return;
        }
        if target.is_none() {
            self.keyboard_owner = None;
            return;
        }
        let mods = self.remote_mods();
        if let Some(session) = self.sessions.get_mut(self.active) {
            if session::reset_keyboard(session, keys::host_lock_keys(), mods) {
                self.keyboard_owner = target;
            }
        }
    }

    fn on_output(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        let Some(index) = self.sessions.iter().position(|session| session.id == event.id) else {
            return;
        };
        let redraw = index == self.active;
        let rdp_event = match event.notice {
            SessionNotice::InputReady(sender) => {
                let session = &mut self.sessions[index];
                session.input = Some(sender);
                session.handshake_started = Some(Instant::now());
                session.status = "Connecting to host...".to_owned();
                if index == self.active {
                    self.apply_mode();
                } else {
                    self.request_redraw();
                }
                return;
            }
            SessionNotice::Status(status) => {
                if !self.sessions[index].connected && !self.sessions[index].failed {
                    self.sessions[index].status = status;
                    if redraw {
                        self.request_redraw();
                    }
                }
                return;
            }
            SessionNotice::SetupFailed(error) => {
                self.abort_handshake(index, error);
                return;
            }
            SessionNotice::Rdp(rdp) => rdp,
        };
        match rdp_event {
            ironrdp::client::rdp::RdpOutputEvent::Image { buffer, width, height } => {
                let session = &mut self.sessions[index];
                let first_frame = session.frame.is_empty();
                session::apply_image(session, buffer, width, height);
                if !session.failed {
                    session.connected = true;
                    session.connected_at.get_or_insert_with(Instant::now);
                    session.status.clear();
                    if first_frame {
                        tracing::info!(id = session.id, host = %session.saved.host, "first desktop frame");
                    }
                }
            }
            ironrdp::client::rdp::RdpOutputEvent::DesktopUpdate(update) => {
                let session = &mut self.sessions[index];
                let first_frame = session.frame.is_empty();
                session::apply_update(session, update);
                if !session.failed {
                    session.connected = true;
                    session.connected_at.get_or_insert_with(Instant::now);
                    session.status.clear();
                    if first_frame {
                        tracing::info!(id = session.id, host = %session.saved.host, "first desktop frame");
                    }
                }
            }
            ironrdp::client::rdp::RdpOutputEvent::Connected | ironrdp::client::rdp::RdpOutputEvent::AutoReconnected => {
                let session = &mut self.sessions[index];
                session.connected = true;
                session.failed = false;
                session.suppressed = false;
                session.connected_at = Some(Instant::now());
                if session.frame.is_empty() {
                    session.status = "Waiting for remote desktop...".to_owned();
                } else {
                    session.status.clear();
                }
                if index == self.active {
                    self.keyboard_owner = None;
                }
                self.sync_background_suppression();
                if index == self.active {
                    self.form_open = false;
                    self.apply_mode();
                }
            }
            ironrdp::client::rdp::RdpOutputEvent::ConnectionFailure(error) => {
                let saved = self.sessions[index].saved.clone();
                let detail = self.connection_error_message(&saved.host, &error);
                self.active = index;
                self.close_active();
                let prev_password = self.form.password.clone();
                let password = if saved.entra {
                    String::new()
                } else {
                    self.store.password(&saved).unwrap_or_default()
                };
                self.form.name = saved.name;
                self.form.host = saved.host;
                self.form.user = saved.user;
                self.form.domain = saved.domain;
                self.form.entra = saved.entra;
                self.form.password = if saved.entra {
                    String::new()
                } else if password.is_empty() {
                    prev_password
                } else {
                    password
                };
                self.form.selected = self.store.connections().iter().position(|entry| {
                    entry.host.eq_ignore_ascii_case(&self.form.host)
                        && entry.user == self.form.user
                        && entry.domain == self.form.domain
                });
                self.form.error = detail;
                self.form_open = true;
                self.apply_mode();
            }
            ironrdp::client::rdp::RdpOutputEvent::Terminated(result) => {
                let session = &mut self.sessions[index];
                session.connected = false;
                if !session.failed {
                    session.status = match result {
                        Ok(reason) => format!("Disconnected: {reason}"),
                        Err(error) => format!("{error}"),
                    };
                    session.failed = true;
                }
                // Sleep/network drops often end the session while we're still fullscreen with a
                // keyboard inhibitor — hand control back to the host desktop immediately.
                if index == self.active {
                    self.release_to_ubuntu();
                } else {
                    self.sync_grab();
                }
                self.apply_mode();
            }
            ironrdp::client::rdp::RdpOutputEvent::AutoReconnecting {
                attempt,
                maximum_attempts,
                response,
                ..
            } => {
                self.sessions[index].status = format!("Reconnecting {attempt}/{maximum_attempts}");
                let _ = response.send(ironrdp::client::rdp::AutoReconnectDecision::Continue);
            }
            ironrdp::client::rdp::RdpOutputEvent::ServerStatus(code) => {
                if !self.sessions[index].connected {
                    self.sessions[index].status = code
                        .description()
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| format!("Server status 0x{:08x}", code.0));
                }
            }
            ironrdp::client::rdp::RdpOutputEvent::ServerRedirected { target } => {
                self.sessions[index].status = format!("Redirected to {target}");
            }
            ironrdp::client::rdp::RdpOutputEvent::LogonError(error) => {
                self.sessions[index].status = format!("{error:?}");
                self.sessions[index].failed = true;
            }
            ironrdp::client::rdp::RdpOutputEvent::PointerHidden => {
                if redraw {
                    self.set_remote_cursor(event_loop, None, true);
                }
            }
            ironrdp::client::rdp::RdpOutputEvent::PointerDefault => {
                if redraw {
                    self.set_remote_cursor(event_loop, None, false);
                }
            }
            ironrdp::client::rdp::RdpOutputEvent::PointerBitmap(pointer) => {
                if redraw {
                    self.set_remote_cursor(event_loop, Some(pointer), false);
                }
            }
            ironrdp::client::rdp::RdpOutputEvent::LoginComplete => {
                if self.sessions[index].status.starts_with("Connecting") || self.sessions[index].status.starts_with("Reconnect")
                {
                    self.sessions[index].status.clear();
                }
            }
            _ => return,
        }
        if redraw {
            self.request_redraw();
        }
    }

    fn set_remote_cursor(
        &mut self,
        event_loop: &ActiveEventLoop,
        pointer: Option<std::sync::Arc<ironrdp::graphics::pointer::DecodedPointer>>,
        hidden: bool,
    ) {
        let Some((window, _)) = &self.window else {
            return;
        };
        if hidden {
            window.set_cursor_visible(false);
            return;
        }
        window.set_cursor_visible(true);
        if let Some(pointer) = pointer {
            let width = u16::try_from(pointer.width).unwrap_or(u16::MAX);
            let height = u16::try_from(pointer.height).unwrap_or(u16::MAX);
            let hot_x = u16::try_from(pointer.hotspot_x).unwrap_or(0);
            let hot_y = u16::try_from(pointer.hotspot_y).unwrap_or(0);
            if let Ok(source) = CustomCursor::from_rgba(pointer.bitmap_data.clone(), width, height, hot_x, hot_y) {
                window.set_cursor(event_loop.create_custom_cursor(source));
                return;
            }
        }
        window.set_cursor(CursorIcon::Default);
    }

    fn paint(&mut self) {
        self.dirty.set(false);
        let Some((window, mut surface)) = self.window.take() else {
            return;
        };
        self.cached_scale = window.scale_factor();
        let size = window.inner_size();
        if let (Some(width), Some(height)) = (
            std::num::NonZeroU32::new(size.width),
            std::num::NonZeroU32::new(size.height),
        ) {
            let resized = if self.surface_size != (size.width, size.height) {
                if surface.resize(width, height).is_ok() {
                    self.surface_size = (size.width, size.height);
                    true
                } else {
                    false
                }
            } else {
                true
            };
            if resized {
                if let Ok(mut buffer) = surface.buffer_mut() {
                    {
                        let mut canvas = Canvas {
                            px: &mut buffer,
                            w: size.width as i32,
                            h: size.height as i32,
                        };
                        self.paint_into(&mut canvas, size);
                    }
                    let _ = buffer.present();
                }
            }
        }
        self.window = Some((window, surface));
    }

    fn paint_into(&self, canvas: &mut Canvas<'_>, size: PhysicalSize<u32>) {
        let content = self.content(size);
        let mut painted_content = false;
        if let Some(session) = self.sessions.get(self.active) {
            if !session.frame.is_empty() && session.width > 0 && session.height > 0 {
                if let Some(viewport) = display::viewport(
                    content.x,
                    content.y,
                    content.w,
                    content.h,
                    session.width,
                    session.height,
                    session.display,
                ) {
                    // Only paint letterbox margins instead of clearing the entire framebuffer first.
                    if viewport.y > content.y {
                        canvas.rect(content.x, content.y, content.w, viewport.y - content.y, draw::BG);
                    }
                    let vp_bottom = viewport.y + viewport.h;
                    let c_bottom = content.y + content.h;
                    if vp_bottom < c_bottom {
                        canvas.rect(content.x, vp_bottom, content.w, c_bottom - vp_bottom, draw::BG);
                    }
                    if viewport.x > content.x {
                        canvas.rect(content.x, viewport.y, viewport.x - content.x, viewport.h, draw::BG);
                    }
                    let vp_right = viewport.x + viewport.w;
                    let c_right = content.x + content.w;
                    if vp_right < c_right {
                        canvas.rect(vp_right, viewport.y, c_right - vp_right, viewport.h, draw::BG);
                    }
                    canvas.blit(
                        viewport.x,
                        viewport.y,
                        viewport.w,
                        viewport.h,
                        &session.frame,
                        i32::from(session.width),
                        i32::from(session.height),
                    );
                    painted_content = true;
                }
            }
            if !painted_content {
                canvas.rect(content.x, content.y, content.w, content.h, draw::BG);
            }
            if session.failed {
                self.paint_disconnect_card(canvas, size, session);
            } else if session.frame.is_empty() {
                let font = self.font();
                let text = if session.status.is_empty() {
                    "Signing in..."
                } else {
                    session.status.as_str()
                };
                let shown = fit_text(text, content.w - self.p(32), font);
                let tw = text_width(&shown, font);
                canvas.text(
                    content.x + (content.w - tw) / 2,
                    content.y + content.h / 2 - self.p(12),
                    &shown,
                    draw::TEXT,
                    font,
                );
                if !session.connected || session.frame.is_empty() {
                    let hint = "Esc or Disconnect in the top bar to cancel";
                    let hint = fit_text(hint, content.w - self.p(32), font);
                    let hw = text_width(&hint, font);
                    canvas.text(
                        content.x + (content.w - hw) / 2,
                        content.y + content.h / 2 + self.p(20),
                        &hint,
                        draw::MUTED,
                        font,
                    );
                }
            }
        }
        if self.tabbed {
            self.paint_tabs(canvas, size);
        } else if self.bar_shown {
            self.paint_bar(canvas, size);
        }
        if self.form_open {
            self.paint_form(canvas, size);
        }
        if self.display_open {
            self.paint_display_panel(canvas, size);
        }
    }

    fn top_bar_layout(&self, size: PhysicalSize<u32>, tabbed: bool) -> TopBarLayout {
        let height = self.p(if tabbed { TAB_LOGICAL } else { BAR_LOGICAL });
        let font = self.font();
        let pad_y = self.p(if tabbed { 4 } else { 6 });
        let btn_h = (height - pad_y * 2).max(16);
        let gap = self.p(if tabbed { 4 } else { 6 });
        let mut x = self.p(if tabbed { 4 } else { 8 });

        let home_w = text_width("Home", font) + self.p(16);
        let home = Rect {
            x,
            y: pad_y,
            w: home_w,
            h: btn_h,
        };
        x += home_w + gap;

        let jog_w = self.p(32);
        let prev = Rect {
            x,
            y: pad_y,
            w: jog_w,
            h: btn_h,
        };
        x += jog_w + gap;
        let next = Rect {
            x,
            y: pad_y,
            w: jog_w,
            h: btn_h,
        };
        let tabs_left = next.x + next.w + gap + self.p(2);

        let mut right = size.width as i32 - self.p(if tabbed { 6 } else { 8 });
        let mut actions = Vec::new();
        let mut specs: Vec<(&'static str, u32, Hit)> = Vec::new();
        specs.push(("Disconnect", draw::DANGER, Hit::Disconnect));
        specs.push(("Display", draw::PANEL, Hit::Display));
        specs.push(("Refresh", draw::PANEL, Hit::Refresh));
        if self.monitor_count >= 2 {
            specs.push(("Screen", draw::PANEL, Hit::NextMonitor));
        }
        if self.sessions.len() >= 2 {
            specs.push(("Pop out", draw::PANEL, Hit::PopOut));
        }
        specs.push(("+Win", draw::PANEL, Hit::NewWindow));
        if tabbed {
            specs.push(("Full", draw::PANEL, Hit::Mode));
        } else {
            let show_full = self.tabbed || self.fullscreen_suspended;
            specs.push((
                if show_full { "Full" } else { "Tabs" },
                if self.fullscreen_suspended {
                    draw::ACCENT
                } else {
                    draw::PANEL
                },
                Hit::Mode,
            ));
            specs.push((
                if self.pinned { "Pinned" } else { "Pin" },
                if self.pinned { draw::ACCENT } else { draw::PANEL },
                Hit::Pin,
            ));
        }
        for (label, fill, hit) in specs {
            let w = text_width(label, font) + self.p(16);
            right -= w;
            actions.push(BarButton {
                label,
                fill,
                hit,
                rect: Rect {
                    x: right,
                    y: pad_y,
                    w,
                    h: btn_h,
                },
            });
            right -= gap;
        }

        let mbps_w = text_width("99.9 Mbps", font) + self.p(14);
        let mbps = if !self.sessions.is_empty() && right - mbps_w >= tabs_left + self.p(80) {
            right -= mbps_w;
            let rect = Rect {
                x: right,
                y: pad_y,
                w: mbps_w,
                h: btn_h,
            };
            right -= gap;
            Some(rect)
        } else {
            None
        };

        let tabs_right = right;
        let avail = (tabs_right - tabs_left).max(0);
        let mut tabs = Vec::new();
        let n = self.sessions.len();
        if n > 0 && avail >= self.p(72) {
            let min_tab_w = self.p(116);
            let max_tab_w = self.p(280);
            let close_w = self.p(24);
            let max_visible = (((avail + gap) / (min_tab_w + gap)).max(1)) as usize;
            let (start, end) = if n <= max_visible {
                (0, n)
            } else {
                let active = self.active.min(n - 1);
                let start = active.saturating_sub(max_visible / 2).min(n - max_visible);
                (start, start + max_visible)
            };
            let visible = (end - start) as i32;
            let tab_w = ((avail - gap * (visible - 1)) / visible).clamp(self.p(72), max_tab_w);
            let mut tx = tabs_left;
            for index in start..end {
                let rect = Rect {
                    x: tx,
                    y: pad_y,
                    w: tab_w,
                    h: btn_h,
                };
                let close = Rect {
                    x: rect.x + rect.w - close_w,
                    y: pad_y,
                    w: close_w,
                    h: btn_h,
                };
                tabs.push(BarTab { index, rect, close });
                tx += tab_w + gap;
            }
        }

        TopBarLayout {
            height,
            home,
            prev,
            next,
            tabs,
            mbps,
            actions,
        }
    }

    fn paint_top_bar(&self, canvas: &mut Canvas<'_>, size: PhysicalSize<u32>, tabbed: bool) {
        let layout = self.top_bar_layout(size, tabbed);
        let font = self.font();
        canvas.rect(0, 0, size.width as i32, layout.height, draw::BAR);
        canvas.rect(0, layout.height - 1, size.width as i32, 1, draw::EDGE);

        self.paint_button(canvas, layout.home, "Home", draw::PANEL);
        self.paint_button(canvas, layout.prev, "<", draw::PANEL);
        self.paint_button(canvas, layout.next, ">", draw::PANEL);

        for tab in &layout.tabs {
            let Some(session) = self.sessions.get(tab.index) else {
                continue;
            };
            let active = tab.index == self.active;
            let fill = if active { draw::ACCENT } else { draw::FIELD };
            let border = if active { 0x00_8e_c5_ff } else { draw::EDGE };
            let text_color = if active { draw::ACCENT_TEXT } else { draw::TEXT };
            let close_color = if active { draw::ACCENT_TEXT } else { draw::MUTED };
            canvas.rect(tab.rect.x, tab.rect.y, tab.rect.w, tab.rect.h, fill);
            canvas.frame(tab.rect.x, tab.rect.y, tab.rect.w, tab.rect.h, border);
            if active {
                canvas.rect(
                    tab.rect.x + 1,
                    tab.rect.y + tab.rect.h - 2,
                    (tab.rect.w - 2).max(0),
                    2,
                    0x00_ff_ff_ff,
                );
            }
            let base = session::label(&session.saved);
            let raw_label = if !session.connected && !session.failed {
                format!("... {base}")
            } else if session.failed {
                format!("! {base}")
            } else {
                base
            };
            let label_max_w = (tab.rect.w - tab.close.w - self.p(12)).max(self.p(24));
            let shown = fit_text(&raw_label, label_max_w, font);
            let text_y = tab.rect.y + (tab.rect.h - font * 8) / 2;
            canvas.text(tab.rect.x + self.p(8), text_y, &shown, text_color, font);
            let x_w = text_width("x", font);
            canvas.text(
                tab.close.x + (tab.close.w - x_w) / 2,
                text_y,
                "x",
                close_color,
                font,
            );
        }

        if let Some(mbps_rect) = layout.mbps {
            let (text, color) = match self.sessions.get(self.active) {
                Some(session) if session.connected && !session.failed => {
                    let mbps = session.stream_mbps;
                    let label = if mbps >= 100.0 {
                        format!("{mbps:.0} Mbps")
                    } else {
                        format!("{mbps:.1} Mbps")
                    };
                    let color = if mbps >= 0.1 { draw::TEXT } else { draw::MUTED };
                    (label, color)
                }
                _ => ("-- Mbps".to_owned(), draw::MUTED),
            };
            canvas.rect(mbps_rect.x, mbps_rect.y, mbps_rect.w, mbps_rect.h, draw::FIELD);
            canvas.frame(mbps_rect.x, mbps_rect.y, mbps_rect.w, mbps_rect.h, draw::EDGE);
            let shown = fit_text(&text, mbps_rect.w - self.p(8), font);
            let tw = text_width(&shown, font);
            canvas.text(
                mbps_rect.x + (mbps_rect.w - tw) / 2,
                mbps_rect.y + (mbps_rect.h - font * 8) / 2,
                &shown,
                color,
                font,
            );
        }

        for button in &layout.actions {
            self.paint_button(canvas, button.rect, button.label, button.fill);
        }
    }

    fn disconnect_card_layout(&self, size: PhysicalSize<u32>) -> DisconnectCardLayout {
        let content = self.content(size);
        let font = self.font();
        let bh = self.button_h();
        let pad = self.p(24);
        let card_w = (content.w - self.p(48)).clamp(self.p(380), self.p(580));
        let card_h = self.p(176).max(pad * 2 + self.glyph_h() * 4 + bh + self.p(32));
        let card = Rect {
            x: content.x + (content.w - card_w) / 2,
            y: content.y + (content.h - card_h) / 2,
            w: card_w,
            h: card_h,
        };
        let title_y = card.y + pad;
        let body_y = title_y + self.glyph_h() + self.p(14);
        let btn_y = card.y + card.h - pad - bh;
        let reconnect_w = text_width("Reconnect", font) + self.p(36);
        let close_w = text_width("Close tab", font) + self.p(28);
        let gap = self.p(12);
        let total_w = reconnect_w + gap + close_w;
        let btn_x = card.x + (card.w - total_w) / 2;
        DisconnectCardLayout {
            card,
            title_y,
            body_y,
            reconnect: Rect {
                x: btn_x,
                y: btn_y,
                w: reconnect_w,
                h: bh,
            },
            close: Rect {
                x: btn_x + reconnect_w + gap,
                y: btn_y,
                w: close_w,
                h: bh,
            },
        }
    }

    fn paint_disconnect_card(&self, canvas: &mut Canvas<'_>, size: PhysicalSize<u32>, session: &Session) {
        let layout = self.disconnect_card_layout(size);
        let font = self.font();
        let card = layout.card;
        canvas.rect(card.x, card.y, card.w, card.h, draw::PANEL);
        canvas.frame(card.x, card.y, card.w, card.h, draw::EDGE);

        let kicked = session.status.to_ascii_lowercase().contains("another user connected");
        let title = if kicked {
            "Disconnected by another login"
        } else {
            "Session disconnected"
        };
        let body = if kicked {
            format!(
                "Another computer connected to {}. Click Reconnect to take the session back.",
                session::label(&session.saved)
            )
        } else if session.status.is_empty() {
            "The remote desktop connection ended.".to_owned()
        } else {
            session.status.clone()
        };

        let inner_w = (card.w - self.p(48)).max(self.p(160));
        let shown_title = fit_text(title, inner_w, font);
        let title_w = text_width(&shown_title, font);
        canvas.text(
            card.x + (card.w - title_w) / 2,
            layout.title_y,
            &shown_title,
            draw::TEXT,
            font,
        );

        let mut y = layout.body_y;
        for line in wrap_lines(&body, inner_w, font, 2) {
            let lw = text_width(&line, font);
            canvas.text(card.x + (card.w - lw) / 2, y, &line, draw::MUTED, font);
            y += self.glyph_h() + self.p(6);
        }

        self.paint_button(canvas, layout.reconnect, "Reconnect", draw::ACCENT);
        self.paint_button(canvas, layout.close, "Close tab", draw::FIELD);
    }

    fn paint_bar(&self, canvas: &mut Canvas<'_>, size: PhysicalSize<u32>) {
        self.paint_top_bar(canvas, size, false);
    }

    fn paint_tabs(&self, canvas: &mut Canvas<'_>, size: PhysicalSize<u32>) {
        self.paint_top_bar(canvas, size, true);
    }

    fn paint_button(&self, canvas: &mut Canvas<'_>, rect: Rect, label: &str, fill: u32) {
        let font = self.font();
        canvas.rect(rect.x, rect.y, rect.w, rect.h, fill);
        canvas.frame(rect.x, rect.y, rect.w, rect.h, draw::EDGE);
        let shown = fit_text(label, rect.w - self.p(12), font);
        let tw = text_width(&shown, font);
        let color = if fill == draw::ACCENT || fill == draw::DANGER {
            draw::ACCENT_TEXT
        } else {
            draw::TEXT
        };
        canvas.text(
            rect.x + (rect.w - tw).max(self.p(6)) / 2,
            rect.y + (rect.h - font * 8) / 2,
            &shown,
            color,
            font,
        );
    }

    fn paint_form(&self, canvas: &mut Canvas<'_>, size: PhysicalSize<u32>) {
        canvas.rect(0, 0, size.width as i32, size.height as i32, 0x00_0c_10_16);
        let font = self.font();
        let layout = self.form_layout(size);
        let card = layout.card;
        canvas.rect(card.x, card.y, card.w, card.h, draw::PANEL);
        canvas.frame(card.x, card.y, card.w, card.h, draw::EDGE);
        canvas.rect(card.x + layout.list_w + self.p(16), card.y + self.p(44), 1, card.h - self.p(72), draw::EDGE);
        let title = if self.sessions.is_empty() {
            "LinuxRDP"
        } else {
            "Connections (sessions stay connected)"
        };
        canvas.text(
            card.x + self.p(16),
            card.y + self.p(16),
            &fit_text(title, card.w - self.p(32), font),
            draw::TEXT,
            font,
        );
        let sidebar = &layout.sidebar;
        if let Some(y) = sidebar.open_header_y {
            canvas.text(card.x + self.p(16), y, "Open sessions", draw::MUTED, font);
        }
        for (index, rect) in &sidebar.open_rows {
            let session = &self.sessions[*index];
            let text = if *index == self.active {
                format!("> {}", session::label(&session.saved))
            } else if !session.connected && !session.failed {
                format!("... {}", session::label(&session.saved))
            } else if session.failed {
                format!("! {}", session::label(&session.saved))
            } else {
                session::label(&session.saved)
            };
            let fill = if *index == self.active {
                draw::ACCENT
            } else {
                draw::FIELD
            };
            self.paint_button(canvas, *rect, &text, fill);
        }
        canvas.text(card.x + self.p(16), sidebar.saved_header_y, "Saved servers", draw::MUTED, font);
        if self.store.connections().is_empty() {
            if let Some(y) = sidebar.saved_hint_y {
                canvas.text(
                    card.x + self.p(16),
                    y,
                    &fit_text("Save a bookmark with a name.", layout.list_w, font),
                    draw::MUTED,
                    font,
                );
            }
        } else if let Some(y) = sidebar.saved_hint_y {
            canvas.text(
                card.x + self.p(16),
                y,
                &fit_text("Click to edit", layout.list_w, font),
                draw::MUTED,
                font,
            );
        }
        self.paint_button(canvas, sidebar.new_entry, "New bookmark", draw::PANEL);
        let saved = self.store.connections();
        for (index, rect) in &sidebar.saved_rows {
            let entry = &saved[*index];
            let fill = if self.form.selected == Some(*index) {
                draw::ACCENT
            } else {
                draw::FIELD
            };
            self.paint_button(canvas, *rect, &session::label(entry), fill);
        }
        let labels = [
            "Name",
            "Host",
            if self.form.entra { "User (optional email)" } else { "User" },
            if self.form.entra { "Password (not needed for Entra)" } else { "Password" },
            "Domain",
        ];
        canvas.text(layout.fields_x, layout.details_y, "Bookmark details", draw::MUTED, font);
        for (index, label) in labels.iter().enumerate() {
            let rect = layout.fields[index];
            canvas.text(layout.fields_x, rect.y - self.glyph_h() - self.p(4), label, draw::MUTED, font);
            canvas.rect(rect.x, rect.y, rect.w, rect.h, draw::FIELD);
            if self.form.focus == index {
                canvas.frame(rect.x, rect.y, rect.w, rect.h, draw::ACCENT);
            } else {
                canvas.frame(rect.x, rect.y, rect.w, rect.h, draw::EDGE);
            }
            let (shown, text_color) = if index == 3 {
                if self.form.entra && self.form.password.is_empty() {
                    ("Not needed - Microsoft browser MFA".to_owned(), draw::MUTED)
                } else {
                    ("*".repeat(self.form.password.chars().count()), draw::TEXT)
                }
            } else {
                (self.form.field(index).to_owned(), draw::TEXT)
            };
            let shown = fit_text(&shown, rect.w - self.p(16), font);
            canvas.text(
                rect.x + self.p(8),
                rect.y + (rect.h - font * 8) / 2,
                &shown,
                text_color,
                font,
            );
        }
        canvas.text(layout.fields_x, layout.display_label_y, "Display", draw::MUTED, font);
        let summary_w = (layout.display_btn.x - layout.fields_x - self.p(12)).max(self.p(80));
        canvas.text(
            layout.fields_x,
            layout.display_summary_y,
            &fit_text(&self.form.display.label(), summary_w, font),
            draw::TEXT,
            font,
        );
        self.paint_button(canvas, layout.display_btn, "Configure", draw::PANEL);
        let (remember, remember_color) = if self.form.entra {
            ("[ ] Save password (unused with Entra)", draw::MUTED)
        } else if self.form.remember_password {
            ("[x] Save password in keyring", draw::TEXT)
        } else {
            ("[ ] Save password in keyring", draw::TEXT)
        };
        canvas.text(layout.remember.x, layout.remember.y, remember, remember_color, font);
        #[cfg(feature = "entra-auth")]
        if let Some(entra) = layout.entra {
            let label = if self.form.entra {
                "[x] Entra web sign-in (MFA)"
            } else {
                "[ ] Entra web sign-in (MFA)"
            };
            canvas.text(entra.x, entra.y, label, draw::TEXT, font);
        }
        let connect_label = if self.sessions.is_empty() { "Connect" } else { "Add tab" };
        let back_label = if self.sessions.is_empty() {
            if self.window_count > 1 { "Close" } else { "Quit" }
        } else {
            "Back"
        };
        self.paint_button(canvas, layout.save, "Save", draw::PANEL);
        self.paint_button(canvas, layout.connect, connect_label, draw::ACCENT);
        self.paint_button(canvas, layout.new_window, "New win", draw::PANEL);
        self.paint_button(canvas, layout.remove, "Remove", draw::DANGER);
        self.paint_button(canvas, layout.back, back_label, draw::PANEL);
        let mut message_y = layout.message_y;
        let msg_w = (card.x + card.w - self.p(20) - layout.fields_x).max(self.p(160));
        if !self.form.error.is_empty() {
            for line in wrap_lines(&self.form.error, msg_w, font, 2) {
                canvas.text(layout.fields_x, message_y, &line, 0x00_ff_b4_b4, font);
                message_y += font * 8 + self.p(4);
            }
        }
        if !self.key_note.is_empty() {
            let message = fit_text(&self.key_note, msg_w, font);
            canvas.text(layout.fields_x, message_y, &message, draw::MUTED, font);
        }
        let hint = if self.window_count > 1 {
            "Right Ctrl+Tab switches windows. Tap Right Ctrl to free mouse and keys."
        } else if self.sessions.len() >= 2 {
            "Ctrl+PgUp/PgDn switches tabs. Right Ctrl+Tab switches windows. Tap Right Ctrl to release."
        } else {
            "New win opens another monitor window. Right Ctrl+Tab switches windows."
        };
        canvas.text(
            card.x + self.p(16),
            layout.hint_y,
            &fit_text(hint, card.w - self.p(32), font),
            draw::MUTED,
            font,
        );
        if let Some(forget) = layout.forget {
            self.paint_button(canvas, forget, "Forget certificate", draw::DANGER);
        }
    }

    fn display_panel_layout(&self, size: PhysicalSize<u32>) -> DisplayPanelLayout {
        let glyph = self.glyph_h();
        let pad = self.p(20);
        let bh = self.button_h();
        let card_w = (size.width as i32 - self.p(40)).clamp(self.p(560), self.p(820));
        let card_h = (size.height as i32 - self.p(40)).clamp(self.p(560), self.p(720));
        let card = Rect {
            x: (size.width as i32 - card_w) / 2,
            y: (size.height as i32 - card_h) / 2,
            w: card_w,
            h: card_h,
        };
        let x0 = card.x + pad;
        let inner_w = card.w - pad * 2;
        let section_y = card.y + self.p(52);
        let current_y = section_y + glyph + self.p(6);
        let presets_label_y = current_y + glyph + self.p(18);
        let gap = self.p(10);
        let mut px = x0;
        let mut py = presets_label_y + glyph + self.p(8);
        let mut presets = Vec::with_capacity(display::PRESETS.len());
        for (index, &(label, dims)) in display::PRESETS.iter().enumerate() {
            let w = self.button_w(label);
            if px > x0 && px + w > x0 + inner_w {
                px = x0;
                py += bh + gap;
            }
            presets.push((
                index,
                label,
                dims,
                Rect {
                    x: px,
                    y: py,
                    w,
                    h: bh,
                },
            ));
            px += w + gap;
        }
        let custom_label_y = py + bh + self.p(18);
        let field_y = custom_label_y + glyph + self.p(8) + glyph + self.p(6);
        let field_w = self.p(160);
        let fields = [
            Rect {
                x: x0,
                y: field_y,
                w: field_w,
                h: bh,
            },
            Rect {
                x: x0 + field_w + self.p(28),
                y: field_y,
                w: field_w,
                h: bh,
            },
        ];
        let row_h = glyph + self.p(10);
        let mut ry = field_y + bh + self.p(18);
        let host_match = Rect {
            x: x0,
            y: ry,
            w: inner_w,
            h: row_h,
        };
        ry += row_h;
        let host_fixed = Rect {
            x: x0,
            y: ry,
            w: inner_w,
            h: row_h,
        };
        ry += row_h + self.p(10);
        let aspect_letterbox = Rect {
            x: x0,
            y: ry,
            w: inner_w,
            h: row_h,
        };
        ry += row_h;
        let aspect_fill = Rect {
            x: x0,
            y: ry,
            w: inner_w,
            h: row_h,
        };
        ry += row_h + self.p(16);
        let quality_label_y = ry;
        ry += glyph + self.p(8);
        px = x0;
        let mut quality = Vec::with_capacity(display::QUALITY_PRESETS.len());
        for &(label, preset) in display::QUALITY_PRESETS {
            let w = self.button_w(label);
            if px > x0 && px + w > x0 + inner_w {
                px = x0;
                ry += bh + gap;
            }
            quality.push((
                preset,
                label,
                Rect {
                    x: px,
                    y: ry,
                    w,
                    h: bh,
                },
            ));
            px += w + gap;
        }
        ry += bh + self.p(8);
        let quality_hint_y = ry;
        ry += glyph + self.p(16);
        let apply_w = self.button_w("Apply");
        let close_w = self.button_w("Close");
        let apply = Rect {
            x: x0,
            y: ry,
            w: apply_w,
            h: bh,
        };
        let close = Rect {
            x: x0 + apply_w + gap,
            y: ry,
            w: close_w,
            h: bh,
        };
        let error_y = ry + bh + self.p(12);
        DisplayPanelLayout {
            card,
            section_y,
            current_y,
            presets_label_y,
            presets,
            custom_label_y,
            fields,
            host_match,
            host_fixed,
            aspect_letterbox,
            aspect_fill,
            quality_label_y,
            quality,
            quality_hint_y,
            apply,
            close,
            error_y,
        }
    }

    fn paint_display_panel(&self, canvas: &mut Canvas<'_>, size: PhysicalSize<u32>) {
        canvas.rect(0, 0, size.width as i32, size.height as i32, 0x00_0c_10_16);
        let font = self.font();
        let layout = self.display_panel_layout(size);
        let card = layout.card;
        let x0 = card.x + self.p(20);
        let inner_w = card.w - self.p(40);
        canvas.rect(card.x, card.y, card.w, card.h, draw::PANEL);
        canvas.frame(card.x, card.y, card.w, card.h, draw::EDGE);
        canvas.text(x0, card.y + self.p(16), "Display", draw::TEXT, font);
        let current = self.display_draft.label();
        let section = if self.display_for_form {
            "Bookmark / new connection"
        } else {
            "Current session"
        };
        canvas.text(x0, layout.section_y, section, draw::MUTED, font);
        canvas.text(x0, layout.current_y, &fit_text(&current, inner_w, font), draw::TEXT, font);
        canvas.text(x0, layout.presets_label_y, "Presets", draw::MUTED, font);
        let active_dims = self.display_draft.resolution();
        for &(_, label, dims, rect) in &layout.presets {
            let fill = if dims == active_dims { draw::ACCENT } else { draw::FIELD };
            self.paint_button(canvas, rect, label, fill);
        }
        canvas.text(x0, layout.custom_label_y, "Custom width x height", draw::MUTED, font);
        for (index, label, value) in [
            (0usize, "Width", self.display_w_input.as_str()),
            (1usize, "Height", self.display_h_input.as_str()),
        ] {
            let rect = layout.fields[index];
            canvas.text(rect.x, rect.y - self.glyph_h() - self.p(4), label, draw::MUTED, font);
            canvas.rect(rect.x, rect.y, rect.w, rect.h, draw::FIELD);
            if self.display_focus == index {
                canvas.frame(rect.x, rect.y, rect.w, rect.h, draw::ACCENT);
            } else {
                canvas.frame(rect.x, rect.y, rect.w, rect.h, draw::EDGE);
            }
            let shown = fit_text(value, rect.w - self.p(16), font);
            canvas.text(rect.x + self.p(8), rect.y + (rect.h - font * 8) / 2, &shown, draw::TEXT, font);
        }
        let host_match = self.display_draft.host_resize == HostResizeMode::MatchWindow;
        let host_fixed = self.display_draft.host_resize == HostResizeMode::Fixed;
        canvas.text(
            layout.host_match.x,
            layout.host_match.y,
            if host_match {
                "[x] Remote size follows Linux window"
            } else {
                "[ ] Remote size follows Linux window"
            },
            draw::TEXT,
            font,
        );
        canvas.text(
            layout.host_fixed.x,
            layout.host_fixed.y,
            if host_fixed {
                "[x] Fixed resolution on Windows PC"
            } else {
                "[ ] Fixed resolution on Windows PC"
            },
            draw::TEXT,
            font,
        );
        let letterbox = self.display_draft.view_aspect == ViewAspect::Letterbox;
        let fill = self.display_draft.view_aspect == ViewAspect::Fill;
        canvas.text(
            layout.aspect_letterbox.x,
            layout.aspect_letterbox.y,
            if letterbox {
                "[x] Letterbox when aspect differs"
            } else {
                "[ ] Letterbox when aspect differs"
            },
            draw::TEXT,
            font,
        );
        canvas.text(
            layout.aspect_fill.x,
            layout.aspect_fill.y,
            if fill {
                "[x] Stretch to fill Linux view"
            } else {
                "[ ] Stretch to fill Linux view"
            },
            draw::TEXT,
            font,
        );
        canvas.text(x0, layout.quality_label_y, "Quality", draw::MUTED, font);
        for &(preset, label, rect) in &layout.quality {
            let fill = if preset == self.display_draft.quality {
                draw::ACCENT
            } else {
                draw::FIELD
            };
            self.paint_button(canvas, rect, label, fill);
        }
        canvas.text(
            x0,
            layout.quality_hint_y,
            &fit_text(
                "Best / High reduce pixelation on video; Auto adapts to the link. Quality changes reconnect.",
                inner_w,
                font,
            ),
            draw::MUTED,
            font,
        );
        self.paint_button(canvas, layout.apply, "Apply", draw::ACCENT);
        self.paint_button(canvas, layout.close, "Close", draw::PANEL);
        if !self.display_error.is_empty() {
            canvas.text(
                x0,
                layout.error_y,
                &fit_text(&self.display_error, inner_w, font),
                0x00_ff_b4_b4,
                font,
            );
        }
    }

    fn hit_display_panel(&self, x: f64, y: f64, size: PhysicalSize<u32>) -> Hit {
        let layout = self.display_panel_layout(size);
        for &(index, _, _, rect) in &layout.presets {
            if rect.contains(x, y) {
                return Hit::DisplayPreset(index as u8);
            }
        }
        for (index, rect) in layout.fields.iter().enumerate() {
            if rect.contains(x, y) {
                return Hit::DisplayField(index);
            }
        }
        if layout.host_match.contains(x, y) {
            return Hit::DisplayHostMatch;
        }
        if layout.host_fixed.contains(x, y) {
            return Hit::DisplayHostFixed;
        }
        if layout.aspect_letterbox.contains(x, y) {
            return Hit::DisplayAspectLetterbox;
        }
        if layout.aspect_fill.contains(x, y) {
            return Hit::DisplayAspectFill;
        }
        for &(preset, _, rect) in &layout.quality {
            if rect.contains(x, y) {
                return Hit::DisplayQuality(preset);
            }
        }
        if layout.apply.contains(x, y) {
            return Hit::DisplayApply;
        }
        if layout.close.contains(x, y) {
            return Hit::DisplayClose;
        }
        Hit::None
    }

    fn hit(&self, x: f64, y: f64, size: PhysicalSize<u32>) -> Hit {
        if self.display_open {
            return self.hit_display_panel(x, y, size);
        }
        if self.form_open {
            return self.hit_form(x, y, size);
        }
        if self.tabbed {
            if let Some(hit) = self.hit_top_bar(x, y, size, true) {
                return hit;
            }
        } else if self.bar_shown {
            if let Some(hit) = self.hit_bar(x, y, size) {
                return hit;
            }
        }
        if self.sessions.get(self.active).is_some_and(|session| session.failed) {
            let layout = self.disconnect_card_layout(size);
            if layout.reconnect.contains(x, y) {
                return Hit::Reconnect;
            }
            if layout.close.contains(x, y) {
                return Hit::Disconnect;
            }
            return Hit::None;
        }
        if self.sessions.is_empty() {
            Hit::None
        } else {
            Hit::Desktop
        }
    }

    fn hit_top_bar(&self, x: f64, y: f64, size: PhysicalSize<u32>, tabbed: bool) -> Option<Hit> {
        let layout = self.top_bar_layout(size, tabbed);
        if y > f64::from(layout.height) {
            return None;
        }
        if layout.home.contains(x, y) {
            return Some(Hit::Home);
        }
        if layout.prev.contains(x, y) {
            return Some(Hit::Prev);
        }
        if layout.next.contains(x, y) {
            return Some(Hit::Next);
        }
        for tab in &layout.tabs {
            if tab.close.contains(x, y) {
                return Some(Hit::CloseTab(tab.index));
            }
            if tab.rect.contains(x, y) {
                return Some(Hit::Tab(tab.index));
            }
        }
        for button in &layout.actions {
            if button.rect.contains(x, y) {
                return Some(button.hit);
            }
        }
        Some(Hit::BarDrag)
    }

    fn hit_bar(&self, x: f64, y: f64, size: PhysicalSize<u32>) -> Option<Hit> {
        self.hit_top_bar(x, y, size, false)
    }

    fn hit_form(&self, x: f64, y: f64, size: PhysicalSize<u32>) -> Hit {
        let layout = self.form_layout(size);
        for (index, rect) in &layout.sidebar.open_rows {
            if rect.contains(x, y) {
                return Hit::ActiveSession(*index);
            }
        }
        if layout.sidebar.new_entry.contains(x, y) {
            return Hit::NewEntry;
        }
        for (index, rect) in &layout.sidebar.saved_rows {
            if rect.contains(x, y) {
                return Hit::Saved(*index);
            }
        }
        for (index, rect) in layout.fields.iter().enumerate() {
            if rect.contains(x, y) {
                return Hit::Field(index);
            }
        }
        if layout.display_btn.contains(x, y) {
            return Hit::FormDisplay;
        }
        if layout.remember.contains(x, y) {
            return Hit::ToggleRememberPassword;
        }
        #[cfg(feature = "entra-auth")]
        if layout.entra.is_some_and(|rect| rect.contains(x, y)) {
            return Hit::ToggleEntraAuth;
        }
        if layout.save.contains(x, y) {
            return Hit::SaveProfile;
        }
        if layout.connect.contains(x, y) {
            return Hit::Connect;
        }
        if layout.new_window.contains(x, y) {
            return Hit::ConnectNewWindow;
        }
        if layout.remove.contains(x, y) {
            return Hit::RemoveSaved;
        }
        if layout.back.contains(x, y) {
            return if self.sessions.is_empty() {
                Hit::Quit
            } else {
                Hit::Cancel
            };
        }
        if layout.forget.is_some_and(|rect| rect.contains(x, y)) {
            return Hit::ForgetCert;
        }
        Hit::None
    }

    fn on_hit(&mut self, hit: Hit) {
        match hit {
            Hit::Prev => self.cycle(-1),
            Hit::Next => self.cycle(1),
            Hit::Pin => {
                self.pinned = !self.pinned;
                self.store.set_pinned(self.pinned);
                self.pending.push(PaneAction::StoreChanged);
                self.update_bar();
                self.request_redraw();
            }
            Hit::Mode => {
                if self.fullscreen_suspended {
                    self.fullscreen_suspended = false;
                    self.local_release = false;
                    self.tabbed = false;
                } else {
                    self.tabbed = !self.tabbed;
                    self.store.set_tabbed(self.tabbed);
                    self.pending.push(PaneAction::StoreChanged);
                }
                self.chrome_keys = false;
                self.apply_mode();
            }
            Hit::BarDrag => {
                if let Some((window, _)) = &self.window {
                    if window.fullscreen().is_none() {
                        let _ = window.drag_window();
                    }
                }
            }
            Hit::Disconnect => self.close_active(),
            Hit::Reconnect => self.reconnect_active(),
            Hit::Refresh => {
                if let Some(session) = self.sessions.get(self.active) {
                    if session.connected && !session.failed {
                        session::refresh_display(session);
                    }
                }
            }
            Hit::NewWindow => self.pending.push(PaneAction::OpenNewWindow),
            Hit::ConnectNewWindow => self.connect_in_new_window(),
            Hit::PopOut => self.pop_out_active(),
            Hit::NextMonitor => self.pending.push(PaneAction::CycleMonitor),
            Hit::Home => self.open_servers_menu(),
            Hit::Display | Hit::FormDisplay => self.open_display_panel(),
            Hit::DisplayPreset(preset) => {
                if let Some(&(_, size)) = display::PRESETS.get(usize::from(preset)) {
                    self.display_draft.set_preset(size);
                    self.display_draft.host_resize = HostResizeMode::Fixed;
                    self.display_w_input = size.0.to_string();
                    self.display_h_input = size.1.to_string();
                    self.display_error.clear();
                    self.request_redraw();
                }
            }
            Hit::DisplayApply => self.apply_display_settings(),
            Hit::DisplayClose => {
                self.display_open = false;
                self.display_for_form = false;
                self.chrome_keys = false;
                self.request_redraw();
            }
            Hit::DisplayField(index) => {
                self.display_focus = index;
                self.request_redraw();
            }
            Hit::DisplayHostMatch => {
                self.display_draft.host_resize = HostResizeMode::MatchWindow;
                self.request_redraw();
            }
            Hit::DisplayHostFixed => {
                self.display_draft.host_resize = HostResizeMode::Fixed;
                self.request_redraw();
            }
            Hit::DisplayAspectLetterbox => {
                self.display_draft.view_aspect = ViewAspect::Letterbox;
                self.request_redraw();
            }
            Hit::DisplayAspectFill => {
                self.display_draft.view_aspect = ViewAspect::Fill;
                self.request_redraw();
            }
            Hit::DisplayQuality(preset) => {
                self.display_draft.quality = preset;
                self.request_redraw();
            }
            Hit::NewEntry => {
                let remember = self.form.remember_password;
                let entra = self.form.entra;
                self.form = Form::new();
                self.form.remember_password = remember;
                self.form.entra = entra;
                self.key_note = "New connection (not saved until you click Save or Connect).".to_owned();
                self.request_redraw();
            }
            Hit::CloseTab(index) => self.close_tab(index),
            Hit::Tab(index) => self.switch_session(index),
            Hit::ActiveSession(index) => self.switch_session(index),
            Hit::Saved(index) => {
                let now = Instant::now();
                let double_click = self
                    .last_saved_click
                    .is_some_and(|(last, at)| last == index && now.duration_since(at) < Duration::from_millis(500));
                self.load_saved(index);
                if double_click {
                    self.last_saved_click = None;
                    self.connect();
                } else {
                    self.last_saved_click = Some((index, now));
                    self.request_redraw();
                }
            }
            Hit::Field(index) => {
                self.form.focus = index;
                self.request_redraw();
            }
            Hit::Connect => self.connect(),
            Hit::SaveProfile => {
                self.persist_profile();
            }
            Hit::RemoveSaved => self.remove_saved_profile(),
            Hit::ToggleRememberPassword => {
                self.form.remember_password = !self.form.remember_password;
                self.request_redraw();
            }
            #[cfg(feature = "entra-auth")]
            Hit::ToggleEntraAuth => {
                self.form.entra = !self.form.entra;
                if self.form.entra {
                    self.key_note = "Browser opens for Microsoft sign-in (MFA). Use hostname, not IP.".to_owned();
                }
                self.request_redraw();
            }
            Hit::Cancel => {
                self.form.error.clear();
                if self.sessions.is_empty() {
                    self.form.name.clear();
                    self.form.host.clear();
                    self.form.user.clear();
                    self.form.password.clear();
                    self.form.domain.clear();
                    self.form.selected = None;
                    self.form.saved_snapshot = None;
                    self.form.error.clear();
                } else {
                    self.form_open = false;
                    self.apply_mode();
                }
                self.request_redraw();
            }
            Hit::Quit => {
                self.exit_requested = true;
                self.pending.push(PaneAction::CloseWindow);
            }
            Hit::ForgetCert => {
                if let Some(host) = self.forget_cert_host() {
                    self.store.forget_certificate(&host);
                    self.pending.push(PaneAction::StoreChanged);
                    self.form.error = format!("Forgot the certificate for {host}. Connect again to trust the new one.");
                    self.request_redraw();
                }
            }
            Hit::Desktop => {
                if self.local_release || self.fullscreen_suspended {
                    self.resume_remote_focus();
                } else if self.chrome_keys {
                    self.chrome_keys = false;
                    self.update_bar();
                }
            }
            Hit::None => {}
        }
    }

    fn insert_text(&mut self, text: &str) {
        let focus = self.form.focus;
        self.form.field_mut(focus).push_str(text);
        self.request_redraw();
    }

    fn on_form_key(&mut self, code: KeyCode, text: Option<&str>, pressed: bool) {
        if !pressed {
            return;
        }
        match code {
            KeyCode::Tab => {
                let dir = if self.mods.shift {
                    FORM_FIELDS - 1
                } else {
                    1
                };
                self.form.focus = (self.form.focus + dir) % FORM_FIELDS;
            }
            KeyCode::Backspace => {
                let focus = self.form.focus;
                self.form.field_mut(focus).pop();
            }
            KeyCode::Enter => self.connect(),
            KeyCode::Escape => {
                if self.sessions.is_empty() {
                    self.exit_requested = true;
                    self.pending.push(PaneAction::CloseWindow);
                } else {
                    self.form.error.clear();
                    self.form_open = false;
                    self.apply_mode();
                }
                return;
            }
            _ => {
                if let Some(text) = text {
                    if self.mods.ctrl || self.mods.alt || self.mods.logo {
                        return;
                    }
                    self.insert_text(text);
                    return;
                }
            }
        }
        self.request_redraw();
    }

    fn map_pointer(&self, x: f64, y: f64, size: PhysicalSize<u32>) -> Option<keys::MousePosition> {
        let session = self.sessions.get(self.active)?;
        if session.width == 0 || session.height == 0 {
            return None;
        }
        let content = self.content(size);
        let viewport = display::viewport(
            content.x,
            content.y,
            content.w,
            content.h,
            session.width,
            session.height,
            session.display,
        )?;
        let (rx, ry) = display::pointer_to_desktop(viewport, session.width, session.height, x, y)?;
        Some(keys::MousePosition { x: rx, y: ry })
    }

    fn on_display_key(&mut self, code: KeyCode, text: Option<&str>, pressed: bool) {
        if !pressed {
            return;
        }
        match code {
            KeyCode::Tab => {
                self.display_focus = (self.display_focus + 1) % 2;
            }
            KeyCode::Backspace => {
                let field = if self.display_focus == 0 {
                    &mut self.display_w_input
                } else {
                    &mut self.display_h_input
                };
                field.pop();
            }
            KeyCode::Enter => self.apply_display_settings(),
            KeyCode::Escape => {
                self.display_open = false;
                self.display_for_form = false;
                self.chrome_keys = false;
            }
            _ => {
                if let Some(text) = text {
                    if self.mods.ctrl || self.mods.alt || self.mods.logo {
                        return;
                    }
                    let field = if self.display_focus == 0 {
                        &mut self.display_w_input
                    } else {
                        &mut self.display_h_input
                    };
                    if text.chars().all(|ch| ch.is_ascii_digit()) {
                        field.push_str(text);
                    }
                }
            }
        }
        self.request_redraw();
    }
    fn on_window_event(&mut self, event: WindowEvent, rctrl_held: bool) {
        self.rctrl_held = rctrl_held;
        // Resync before any new key is forwarded.
        if matches!(event, WindowEvent::KeyboardInput { .. } | WindowEvent::ModifiersChanged(_)) {
            self.sync_keyboard();
        }
        match event {
            WindowEvent::CloseRequested => {
                self.exit_requested = true;
                self.pending.push(PaneAction::CloseWindow);
            }
            WindowEvent::RedrawRequested => self.paint(),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if !self.local_release && !self.fullscreen_suspended {
                    self.schedule_resize();
                }
                self.request_redraw();
            }
            WindowEvent::Focused(focused) => {
                self.focused = focused;
                if !focused {
                    if let Some(session) = self.sessions.get_mut(self.active) {
                        session::release_keys(session);
                    }
                    self.lctrl_held = false;
                    self.local_release = false;
                    self.keyboard_owner = None;
                }
                self.sync_grab();
                self.sync_keyboard();
            }
            WindowEvent::CursorLeft { .. } => {
                self.pointer_inside = false;
                self.update_bar();
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = (position.x, position.y);
                self.pointer_inside = true;
                self.update_bar();
                let size = self.window.as_ref().map(|(window, _)| window.inner_size()).unwrap_or(PhysicalSize::new(1, 1));
                if matches!(self.hit(position.x, position.y, size), Hit::Desktop) {
                    if let Some(mapped) = self.map_pointer(position.x, position.y, size) {
                        self.forward_ops([ironrdp::input::Operation::MouseMove(mapped)]);
                    }
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let size = self.window.as_ref().map(|(window, _)| window.inner_size()).unwrap_or(PhysicalSize::new(1, 1));
                let hit = self.hit(self.pointer.0, self.pointer.1, size);
                if state == ElementState::Pressed
                    && (button == winit::event::MouseButton::Left || matches!(hit, Hit::Desktop))
                {
                    self.on_hit(hit);
                }
                // Before the click goes out: a resync afterwards would release the button.
                self.sync_keyboard();
                if matches!(hit, Hit::Desktop)
                    && !self.form_open
                    && !self.display_open
                    && !self.chrome_keys
                    && !self.local_release
                {
                    if let Some(operation) = keys::mouse_button(state, button) {
                        self.forward_ops([operation]);
                    }
                }
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let (raw_x, raw_y, units_x, units_y) = match delta {
                    MouseScrollDelta::LineDelta(x, y) => (f64::from(x), f64::from(y), f64::from(x) * 100.0, f64::from(y) * 100.0),
                    MouseScrollDelta::PixelDelta(PhysicalPosition { x, y }) => (x, y, x, y),
                };
                let mut operations = Vec::new();
                if raw_x.abs() > 0.001 {
                    operations.push(ironrdp::input::Operation::WheelRotations(keys::WheelRotations {
                        is_vertical: false,
                        #[allow(clippy::cast_possible_truncation)]
                        rotation_units: units_x as i16,
                    }));
                }
                if raw_y.abs() > 0.001 {
                    operations.push(ironrdp::input::Operation::WheelRotations(keys::WheelRotations {
                        is_vertical: true,
                        #[allow(clippy::cast_possible_truncation)]
                        rotation_units: units_y as i16,
                    }));
                }
                self.forward_ops(operations);
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                let state = modifiers.state();
                self.mods = Mods {
                    ctrl: state.control_key(),
                    alt: state.alt_key(),
                    shift: state.shift_key(),
                    logo: state.super_key(),
                };
                if !self.local_release {
                    self.forward_ops(keys::modifier_operations(self.remote_mods()));
                }
            }
            WindowEvent::Ime(Ime::Commit(text)) => {
                if self.form_open {
                    self.insert_text(&text);
                    self.suppress_text = true;
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let pressed = event.state == ElementState::Pressed;
                let Some(code) = keys::key_code(event.physical_key) else {
                    return;
                };
                if code == KeyCode::ControlLeft {
                    self.lctrl_held = pressed;
                }
                if let Some(chord) = keys::chord(code, pressed, self.mods) {
                    match chord {
                        Chord::ShowBar => {
                            self.show_bar();
                            return;
                        }
                        Chord::RefreshDisplay => {
                            if let Some(session) = self.sessions.get(self.active) {
                                if session.connected && !session.failed {
                                    session::refresh_display(session);
                                }
                            }
                            return;
                        }
                        Chord::NewWindow => {
                            self.pending.push(PaneAction::OpenNewWindow);
                            return;
                        }
                        Chord::NextMonitor => {
                            self.pending.push(PaneAction::CycleMonitor);
                            return;
                        }
                        Chord::CtrlAltDel => {
                            if let Some(operations) = keys::key_operations(KeyCode::Delete, event.state) {
                                let form = self.form_open;
                                let chrome = self.chrome_keys;
                                let released = self.local_release;
                                self.form_open = false;
                                self.chrome_keys = false;
                                self.local_release = false;
                                self.forward_ops(operations);
                                self.form_open = form;
                                self.chrome_keys = chrome;
                                self.local_release = released;
                            }
                            return;
                        }
                    }
                }
                if pressed && code == KeyCode::Escape && !self.form_open {
                    if self
                        .sessions
                        .get(self.active)
                        .is_some_and(|session| !session.connected)
                    {
                        self.cancel_connect();
                        return;
                    }
                }
                if pressed
                    && self.mods.ctrl
                    && !self.form_open
                    && self.sessions.len() >= 2
                {
                    if code == KeyCode::PageUp {
                        self.cycle(-1);
                        return;
                    }
                    if code == KeyCode::PageDown {
                        self.cycle(1);
                        return;
                    }
                }
                if self.display_open {
                    if self.suppress_text && event.text.is_some() && pressed {
                        self.suppress_text = false;
                        return;
                    }
                    self.on_display_key(code, event.text.as_deref(), pressed);
                    return;
                }
                if self.form_open {
                    if self.suppress_text && event.text.is_some() && pressed {
                        self.suppress_text = false;
                        return;
                    }
                    self.on_form_key(code, event.text.as_deref(), pressed);
                    return;
                }
                if self.chrome_keys {
                    if pressed && code == KeyCode::Escape {
                        self.chrome_keys = false;
                        self.local_release = false;
                        self.sync_grab();
                        self.update_bar();
                    } else if pressed && code == KeyCode::ArrowLeft {
                        self.cycle(-1);
                    } else if pressed && code == KeyCode::ArrowRight {
                        self.cycle(1);
                    }
                    return;
                }
                if pressed
                    && code == KeyCode::Enter
                    && self
                        .sessions
                        .get(self.active)
                        .is_some_and(|session| session.failed)
                {
                    self.reconnect_active();
                    return;
                }
                if pressed && code == KeyCode::Escape {
                    let connecting = self
                        .sessions
                        .get(self.active)
                        .is_some_and(|session| !session.connected && !session.failed);
                    if connecting {
                        let index = self.active;
                        self.abort_handshake(index, "Sign-in cancelled.".to_owned());
                        return;
                    }
                }
                if self.local_release {
                    return;
                }
                if let Some(operations) = keys::key_operations(code, event.state) {
                    self.forward_ops(operations);
                }
            }
            _ => {}
        }
    }

    fn tick(&mut self, now: Instant) -> Option<Instant> {
        self.grab.pump();
        self.fail_stale_handshakes();
        self.sync_keyboard();
        if self.resize_at.is_some_and(|deadline| now >= deadline) {
            self.send_resize();
        }
        let mut wake = self.resize_at;
        if self.keyboard_target() != self.keyboard_owner {
            let retry = now + Duration::from_millis(50);
            wake = Some(wake.map_or(retry, |t| t.min(retry)));
        }
        let mut redraw_bar = false;
        if (self.tabbed || self.bar_shown) && !self.form_open && !self.display_open {
            if let Some(session) = self.sessions.get_mut(self.active) {
                if session.connected && !session.failed {
                    if session::sample_mbps(session, now) {
                        redraw_bar = true;
                    }
                    let due = session.last_rx_at + Duration::from_millis(500);
                    wake = Some(wake.map_or(due, |t| t.min(due)));
                }
            }
        }
        if redraw_bar {
            self.request_redraw();
        }
        if self.dirty.replace(false) {
            if let Some((window, _)) = &self.window {
                window.request_redraw();
            }
        }
        for session in &self.sessions {
            if !session.connected && !session.failed {
                if let Some(started) = session.handshake_started {
                    let due = started + HANDSHAKE_TIMEOUT;
                    wake = Some(wake.map_or(due, |t| t.min(due)));
                }
            } else if session.connected && !session.failed && session.frame.is_empty() {
                if let Some(started) = session.connected_at {
                    let due = started + FIRST_FRAME_TIMEOUT;
                    wake = Some(wake.map_or(due, |t| t.min(due)));
                }
            }
        }
        wake
    }
}

fn monitor_key(monitor: &MonitorHandle) -> (Option<String>, PhysicalPosition<i32>, PhysicalSize<u32>) {
    (monitor.name(), monitor.position(), monitor.size())
}

pub struct App {
    proxy: EventLoopProxy<SessionEvent>,
    context: Context<winit::event_loop::OwnedDisplayHandle>,
    store: Store,
    clipboard: ClipboardHub,
    next_id: Arc<AtomicU64>,
    panes: Vec<Pane>,
    active_pane: usize,
    focus: WindowFocus,
    rctrl_held: bool,
    rctrl_used: bool,
    /// Wall clock + monotonic pair used to detect suspend/resume (Instant freezes in sleep).
    last_wall: SystemTime,
    last_mono: Instant,
}

impl App {
    pub fn new(
        proxy: EventLoopProxy<SessionEvent>,
        context: Context<winit::event_loop::OwnedDisplayHandle>,
        store: Store,
    ) -> Self {
        Self {
            proxy,
            context,
            store,
            clipboard: ClipboardHub::new(),
            next_id: Arc::new(AtomicU64::new(1)),
            panes: Vec::new(),
            active_pane: 0,
            focus: WindowFocus::new(),
            rctrl_held: false,
            rctrl_used: false,
            last_wall: SystemTime::now(),
            last_mono: Instant::now(),
        }
    }

    /// After suspend, Wayland shortcut inhibitors and fullscreen often leave the desktop
    /// feeling locked (keys go to a dead/zombie RDP session). Release host control.
    fn recover_after_suspend(&mut self) {
        tracing::warn!("suspend/resume detected; releasing keyboard grab and fullscreen");
        self.rctrl_held = false;
        self.rctrl_used = false;
        for pane in &mut self.panes {
            pane.grab.force_reset();
            pane.release_to_ubuntu();
            pane.apply_mode();
        }
    }

    fn poll_suspend_resume(&mut self) {
        let wall = SystemTime::now();
        let mono = Instant::now();
        let wall_delta = wall.duration_since(self.last_wall).unwrap_or_default();
        let mono_delta = mono.saturating_duration_since(self.last_mono);
        self.last_wall = wall;
        self.last_mono = mono;
        // During suspend Instant does not advance but SystemTime does.
        if wall_delta > mono_delta + Duration::from_secs(2) {
            self.recover_after_suspend();
        }
    }

    fn pane_index(&self, id: WindowId) -> Option<usize> {
        self.panes
            .iter()
            .position(|pane| pane.window_id() == Some(id))
    }

    fn refresh_pane_counts(&mut self, event_loop: &ActiveEventLoop) {
        let monitor_count = event_loop.available_monitors().count().max(1);
        let window_count = self.panes.len();
        for pane in &mut self.panes {
            let changed = pane.monitor_count != monitor_count || pane.window_count != window_count;
            pane.monitor_count = monitor_count;
            pane.window_count = window_count;
            if changed {
                pane.request_redraw();
            }
        }
    }

    fn pick_free_monitor(&self, event_loop: &ActiveEventLoop) -> Option<MonitorHandle> {
        let used: Vec<_> = self
            .panes
            .iter()
            .filter_map(|pane| {
                pane.window_arc()
                    .and_then(|w| w.current_monitor())
                    .or_else(|| pane.preferred_monitor.clone())
            })
            .map(|m| monitor_key(&m))
            .collect();
        event_loop
            .available_monitors()
            .find(|candidate| !used.contains(&monitor_key(candidate)))
    }

    fn spawn_pane(&mut self, event_loop: &ActiveEventLoop) -> Option<usize> {
        let first = self.panes.is_empty();
        let free_monitor = if first {
            None
        } else {
            self.pick_free_monitor(event_loop)
        };
        // First window honors saved mode; additional windows auto-fullscreen on an unoccupied
        // monitor when in Fullscreen mode, or open windowed if every monitor already has a window.
        let tabbed = if first {
            self.store.tabbed()
        } else if free_monitor.is_some() {
            self.store.tabbed()
        } else {
            true
        };

        let attributes = Window::default_attributes()
            .with_title("LinuxRDP")
            .with_inner_size(LogicalSize::new(1100.0, 700.0))
            .with_min_inner_size(LogicalSize::new(720.0, 480.0));
        #[cfg(target_os = "linux")]
        let attributes = {
            use winit::platform::wayland::WindowAttributesExtWayland;
            use winit::platform::x11::WindowAttributesExtX11;
            WindowAttributesExtX11::with_name(
                WindowAttributesExtWayland::with_name(attributes, "linuxrdp", "linuxrdp"),
                "linuxrdp",
                "linuxrdp",
            )
        };
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                tracing::error!(%error, "could not open the window");
                if first {
                    event_loop.exit();
                }
                return None;
            }
        };
        if let Some(monitor) = &free_monitor {
            if tabbed && !crate::grab::is_wayland(&window) {
                let pos = monitor.position();
                window.set_outer_position(PhysicalPosition::new(pos.x + 40, pos.y + 40));
            }
        }
        let surface = match Surface::new(&self.context, Arc::clone(&window)) {
            Ok(surface) => surface,
            Err(error) => {
                tracing::error!(%error, "could not create the window surface");
                if first {
                    event_loop.exit();
                }
                return None;
            }
        };
        let monitor_count = event_loop.available_monitors().count().max(1);
        let window_count = self.panes.len() + 1;
        self.focus.ensure_init(&window);
        let mut pane = Pane::new(
            self.proxy.clone(),
            window,
            surface,
            self.store.clone(),
            self.clipboard.clone(),
            Arc::clone(&self.next_id),
            tabbed,
            free_monitor,
            monitor_count,
            window_count,
        );
        pane.apply_mode();
        self.panes.push(pane);
        let index = self.panes.len() - 1;
        self.active_pane = index;
        self.refresh_pane_counts(event_loop);
        Some(index)
    }

    fn close_pane(&mut self, event_loop: &ActiveEventLoop, index: usize) {
        if index >= self.panes.len() {
            return;
        }
        let mut pane = self.panes.remove(index);
        pane.close_all_sessions();
        drop(pane);
        if self.panes.is_empty() {
            event_loop.exit();
            return;
        }
        if self.active_pane >= self.panes.len() {
            self.active_pane = self.panes.len() - 1;
        }
        self.refresh_pane_counts(event_loop);
    }

    fn sync_store_from(&mut self, source_idx: usize) {
        let Some(store) = self.panes.get(source_idx).map(|pane| pane.store.clone()) else {
            return;
        };
        self.store = store.clone();
        for (idx, pane) in self.panes.iter_mut().enumerate() {
            if idx != source_idx {
                pane.store = store.clone();
                pane.pinned = store.pinned();
                pane.request_redraw();
            }
        }
    }

    fn cycle_window(&mut self, from_idx: usize, delta: isize) {
        let count = self.panes.len();
        if count < 2 {
            if let Some(pane) = self.panes.get_mut(from_idx) {
                if pane.sessions.len() >= 2 {
                    pane.cycle(delta);
                }
            }
            return;
        }
        let next_idx = ((from_idx as isize + delta).rem_euclid(count as isize)) as usize;
        if next_idx == from_idx {
            return;
        }
        if let Some(from_pane) = self.panes.get_mut(from_idx) {
            if let Some(session) = from_pane.sessions.get_mut(from_pane.active) {
                session::release_keys(session);
            }
            from_pane.release_grab_now();
        }
        let from_win = self.panes[from_idx].window_arc();
        let target_win = self.panes[next_idx].window_arc();
        if let Some(target_pane) = self.panes.get_mut(next_idx) {
            target_pane.local_release = false;
            target_pane.chrome_keys = false;
            target_pane.request_redraw();
        }
        if let (Some(from_win), Some(target_win)) = (from_win, target_win) {
            self.focus.activate(&from_win, &target_win);
        }
        self.active_pane = next_idx;
    }

    fn cycle_monitor(&mut self, event_loop: &ActiveEventLoop, pane_idx: usize) {
        let monitors: Vec<MonitorHandle> = event_loop.available_monitors().collect();
        if monitors.len() < 2 {
            return;
        }
        let Some(pane) = self.panes.get_mut(pane_idx) else {
            return;
        };
        let Some(window) = pane.window_arc() else {
            return;
        };
        let current = window
            .current_monitor()
            .or_else(|| pane.preferred_monitor.clone())
            .map(|m| monitor_key(&m));
        let cur_idx = current
            .as_ref()
            .and_then(|key| monitors.iter().position(|m| &monitor_key(m) == key))
            .unwrap_or(0);
        let next = monitors[(cur_idx + 1) % monitors.len()].clone();
        pane.preferred_monitor = Some(next.clone());
        if window.fullscreen().is_some() {
            window.set_fullscreen(None);
            window.set_fullscreen(Some(Fullscreen::Borderless(Some(next))));
            pane.schedule_resize();
        } else if crate::grab::is_wayland(&window) {
            // Wayland ignores set_outer_position; fullscreen onto the target monitor directly.
            pane.tabbed = false;
            pane.fullscreen_suspended = false;
            window.set_fullscreen(Some(Fullscreen::Borderless(Some(next))));
            pane.schedule_resize();
            pane.update_bar();
        } else {
            let pos = next.position();
            window.set_outer_position(PhysicalPosition::new(pos.x + 40, pos.y + 40));
        }
        pane.request_redraw();
    }

    fn drain_actions(&mut self, event_loop: &ActiveEventLoop, pane_idx: usize) {
        if pane_idx >= self.panes.len() {
            return;
        }
        let actions: Vec<PaneAction> = self.panes[pane_idx].pending.drain(..).collect();
        for action in actions {
            match action {
                PaneAction::StoreChanged => {
                    self.sync_store_from(pane_idx);
                }
                PaneAction::OpenNewWindow => {
                    let from_win = self.panes.get(pane_idx).and_then(Pane::window_arc);
                    if let Some(new_idx) = self.spawn_pane(event_loop) {
                        if let (Some(from_win), Some(target_win)) =
                            (from_win, self.panes[new_idx].window_arc())
                        {
                            self.focus.activate(&from_win, &target_win);
                        }
                    }
                }
                PaneAction::ConnectInNewWindow { saved, password } => {
                    let from_win = self.panes.get(pane_idx).and_then(Pane::window_arc);
                    if let Some(new_idx) = self.spawn_pane(event_loop) {
                        self.panes[new_idx].connect_prepared(saved, password);
                        if let (Some(from_win), Some(target_win)) =
                            (from_win, self.panes[new_idx].window_arc())
                        {
                            self.focus.activate(&from_win, &target_win);
                        }
                    }
                }
                PaneAction::PopOutSession(session) => {
                    let from_win = self.panes.get(pane_idx).and_then(Pane::window_arc);
                    if let Some(new_idx) = self.spawn_pane(event_loop) {
                        self.panes[new_idx].adopt_session(session);
                        if let (Some(from_win), Some(target_win)) =
                            (from_win, self.panes[new_idx].window_arc())
                        {
                            self.focus.activate(&from_win, &target_win);
                        }
                    } else {
                        session::close(&session);
                    }
                }
                PaneAction::CycleMonitor => {
                    self.cycle_monitor(event_loop, pane_idx);
                }
                PaneAction::CloseWindow => {
                    self.close_pane(event_loop, pane_idx);
                    return;
                }
            }
        }
    }
}

impl ApplicationHandler<SessionEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.panes.is_empty() {
            let _ = self.spawn_pane(event_loop);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(pane_idx) = self.pane_index(id) else {
            return;
        };
        match &event {
            WindowEvent::Focused(true) => {
                self.active_pane = pane_idx;
                if let Some(session) = self.panes[pane_idx]
                    .sessions
                    .get(self.panes[pane_idx].active)
                {
                    self.clipboard.on_session_focused(session.id);
                }
            }
            WindowEvent::KeyboardInput { event: key_ev, .. } => {
                if let Some(code) = keys::key_code(key_ev.physical_key) {
                    let pressed = key_ev.state == ElementState::Pressed;
                    if code == KeyCode::ControlRight {
                        if pressed {
                            if !self.rctrl_held {
                                self.rctrl_held = true;
                                self.rctrl_used = false;
                            }
                        } else {
                            let should_release = self.rctrl_held && !self.rctrl_used;
                            self.rctrl_held = false;
                            self.rctrl_used = false;
                            if should_release {
                                self.panes[pane_idx].release_to_ubuntu();
                            }
                        }
                        return;
                    }
                    // Recover cleanly if Right Ctrl was released while focus was moving. This runs
                    // first so a plain Tab afterwards types Tab instead of switching windows.
                    if pressed && self.rctrl_held && !self.panes[pane_idx].mods.ctrl {
                        self.rctrl_held = false;
                        self.rctrl_used = false;
                    }
                    if code == KeyCode::Tab && self.rctrl_held {
                        if pressed {
                            self.rctrl_used = true;
                            let delta = if self.panes[pane_idx].mods.shift { -1 } else { 1 };
                            self.cycle_window(pane_idx, delta);
                        }
                        return;
                    }
                }
            }
            _ => {}
        }
        let rctrl_held = self.rctrl_held;
        self.panes[pane_idx].on_window_event(event, rctrl_held);
        self.drain_actions(event_loop, pane_idx);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        let target_idx = self
            .panes
            .iter()
            .position(|pane| pane.sessions.iter().any(|session| session.id == event.id));
        if let Some(idx) = target_idx {
            self.panes[idx].on_output(event_loop, event);
            self.drain_actions(event_loop, idx);
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        self.poll_suspend_resume();
        let closing: Vec<usize> = self
            .panes
            .iter()
            .enumerate()
            .filter_map(|(i, pane)| pane.exit_requested.then_some(i))
            .collect();
        for idx in closing.into_iter().rev() {
            self.close_pane(event_loop, idx);
        }
        if self.panes.is_empty() {
            event_loop.exit();
            return;
        }
        self.focus.pump();
        self.clipboard.poll_os();
        let now = Instant::now();
        let mut wake: Option<Instant> = None;
        #[cfg(target_os = "macos")]
        {
            wake = Some(now + Duration::from_millis(250));
        }
        // Wake periodically so suspend/resume can be detected even while idle.
        let suspend_poll = now + Duration::from_secs(2);
        wake = Some(wake.map_or(suspend_poll, |t| t.min(suspend_poll)));
        for pane in &mut self.panes {
            if let Some(due) = pane.tick(now) {
                wake = Some(wake.map_or(due, |t| t.min(due)));
            }
        }
        if let Some(deadline) = wake {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        } else {
            event_loop.set_control_flow(ControlFlow::Wait);
        }
    }
}
