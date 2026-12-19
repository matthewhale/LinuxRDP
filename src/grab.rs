//! Keep Ubuntu from eating Alt+Tab while a remote session is focused.
//!
//! Wayland: `zwp_keyboard_shortcuts_inhibit_manager_v1` on the window's surface,
//! using the display connection winit already owns.
//! X11: a keyboard grab for as long as the session wants the keys.
//! There is no setting. The grab is on while the session has keyboard focus.

#[cfg(target_os = "linux")]
mod platform {
    use std::sync::atomic::{AtomicBool, Ordering};

    use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
    use winit::window::Window;

    use wayland_client::protocol::wl_keyboard::{self, WlKeyboard};
    use wayland_client::protocol::wl_pointer::{self, WlPointer};
    use wayland_client::protocol::wl_registry;
    use wayland_client::protocol::wl_seat::{self, WlSeat};
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum};
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1;
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1;
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_token_v1::{
        self, XdgActivationTokenV1,
    };
    use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, GrabStatus};
    use x11rb::rust_connection::RustConnection;

    static LOGGED_MISS: AtomicBool = AtomicBool::new(false);

    struct InhibitState {
        manager: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
        seat: Option<WlSeat>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for InhibitState {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: <wl_registry::WlRegistry as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global { name, interface, version } = event {
                if interface == "zwp_keyboard_shortcuts_inhibit_manager_v1" && state.manager.is_none() {
                    state.manager = Some(registry.bind(name, version.min(1), qh, ()));
                } else if interface == "wl_seat" && state.seat.is_none() {
                    state.seat = Some(registry.bind(name, version.min(1), qh, ()));
                }
            }
        }
    }

    impl Dispatch<ZwpKeyboardShortcutsInhibitManagerV1, ()> for InhibitState {
        fn event(
            _state: &mut Self,
            _proxy: &ZwpKeyboardShortcutsInhibitManagerV1,
            _event: <ZwpKeyboardShortcutsInhibitManagerV1 as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for InhibitState {
        fn event(
            _state: &mut Self,
            _proxy: &ZwpKeyboardShortcutsInhibitorV1,
            _event: <ZwpKeyboardShortcutsInhibitorV1 as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<WlSeat, ()> for InhibitState {
        fn event(
            _state: &mut Self,
            _proxy: &WlSeat,
            _event: <WlSeat as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
        }
    }

    struct WaylandGrab {
        queue: EventQueue<InhibitState>,
        state: InhibitState,
        surface: wayland_client::protocol::wl_surface::WlSurface,
        inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    }

    struct X11Grab {
        conn: RustConnection,
        window: u32,
        held: bool,
    }

    pub struct Grab {
        wayland: Option<WaylandGrab>,
        x11: Option<X11Grab>,
        active: bool,
    }

    impl Grab {
        pub fn new() -> Self {
            Self {
                wayland: None,
                x11: None,
                active: false,
            }
        }

        pub fn set(&mut self, window: &Window, on: bool) {
            if on == self.active && (self.wayland.is_some() || self.x11.is_some()) {
                return;
            }
            if on {
                self.engage(window);
            } else {
                self.release();
            }
        }

        /// Drop compositor grab state entirely (needed after suspend/resume when inhibitors go stale).
        pub fn force_reset(&mut self) {
            self.release();
            self.wayland = None;
            self.x11 = None;
        }

        pub fn pump(&mut self) {
            if let Some(wl) = &mut self.wayland {
                let WaylandGrab { queue, state, .. } = wl;
                if let Err(error) = queue.dispatch_pending(state) {
                    tracing::debug!(%error, "shortcut inhibitor queue");
                }
            }
        }

        fn engage(&mut self, window: &Window) {
            let Ok(handle) = window.window_handle() else {
                return;
            };
            match handle.as_raw() {
                RawWindowHandle::Wayland(surface) => self.engage_wayland(window, surface.surface.as_ptr()),
                RawWindowHandle::Xlib(window_handle) => {
                    self.engage_x11(u32::try_from(window_handle.window as usize).unwrap_or(0));
                }
                RawWindowHandle::Xcb(window_handle) => {
                    self.engage_x11(u32::try_from(window_handle.window.get()).unwrap_or(0));
                }
                _ => log_once("this window system does not provide a keyboard grab"),
            }
        }

        fn engage_wayland(&mut self, window: &Window, surface_ptr: *mut std::ffi::c_void) {
            if self.wayland.is_none() {
                match setup_wayland(window, surface_ptr) {
                    Ok(grab) => self.wayland = Some(grab),
                    Err(error) => {
                        log_once(&error);
                        return;
                    }
                }
            }
            let ready = self
                .wayland
                .as_ref()
                .is_some_and(|wl| wl.state.manager.is_some() && wl.state.seat.is_some());
            if !ready {
                log_once("this desktop has no keyboard-shortcuts inhibitor");
                return;
            }
            {
                let Some(wl) = &mut self.wayland else {
                    return;
                };
                if wl.inhibitor.is_none() {
                    let manager = wl.state.manager.clone().expect("manager");
                    let seat = wl.state.seat.clone().expect("seat");
                    let inhibitor = {
                        let qh = wl.queue.handle();
                        manager.inhibit_shortcuts(&wl.surface, &seat, &qh, ())
                    };
                    wl.inhibitor = Some(inhibitor);
                    if let Err(error) = wl.queue.flush() {
                        tracing::warn!(%error, "could not send the shortcut inhibitor");
                        wl.inhibitor = None;
                        return;
                    }
                    let WaylandGrab { queue, state, .. } = wl;
                    let _ = queue.dispatch_pending(state);
                }
            }
            self.active = true;
        }

        fn engage_x11(&mut self, window: u32) {
            if window == 0 {
                return;
            }
            if self.x11.is_none() {
                match x11rb::connect(None) {
                    Ok((conn, _)) => {
                        self.x11 = Some(X11Grab {
                            conn,
                            window,
                            held: false,
                        });
                    }
                    Err(error) => {
                        log_once(&format!("X11 connection for the keyboard grab failed: {error}"));
                        return;
                    }
                }
            }
            let grabbed = {
                let Some(x11) = &mut self.x11 else {
                    return;
                };
                x11.window = window;
                if x11.held {
                    true
                } else {
                    match x11.conn.grab_keyboard(
                        false,
                        window,
                        x11rb::CURRENT_TIME,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    ) {
                        Ok(cookie) => match cookie.reply() {
                            Ok(reply) if matches!(reply.status, GrabStatus::SUCCESS | GrabStatus::ALREADY_GRABBED) => {
                                x11.held = true;
                                true
                            }
                            Ok(reply) => {
                                log_once(&format!("X11 keyboard grab was refused ({:?})", reply.status));
                                false
                            }
                            Err(error) => {
                                log_once(&format!("X11 keyboard grab failed: {error}"));
                                false
                            }
                        },
                        Err(error) => {
                            log_once(&format!("X11 keyboard grab failed: {error}"));
                            false
                        }
                    }
                }
            };
            if grabbed {
                self.active = true;
            }
        }

        fn release(&mut self) {
            if let Some(wl) = &mut self.wayland {
                if let Some(inhibitor) = wl.inhibitor.take() {
                    inhibitor.destroy();
                    let _ = wl.queue.flush();
                }
            }
            if let Some(x11) = &mut self.x11 {
                if x11.held {
                    let _ = x11.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
                    let _ = x11.conn.flush();
                    x11.held = false;
                }
            }
            self.active = false;
        }
    }

    impl Drop for Grab {
        fn drop(&mut self) {
            self.release();
        }
    }

    struct ActivationState {
        activation: Option<XdgActivationV1>,
        seat: Option<WlSeat>,
        keyboard: Option<WlKeyboard>,
        pointer: Option<WlPointer>,
        last_serial: Option<u32>,
        token: Option<String>,
    }

    impl Dispatch<wl_registry::WlRegistry, ()> for ActivationState {
        fn event(
            state: &mut Self,
            registry: &wl_registry::WlRegistry,
            event: <wl_registry::WlRegistry as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_registry::Event::Global {
                name,
                interface,
                version,
            } = event
            {
                if interface == "xdg_activation_v1" && state.activation.is_none() {
                    state.activation = Some(registry.bind(name, version.min(1), qh, ()));
                } else if interface == "wl_seat" && state.seat.is_none() {
                    state.seat = Some(registry.bind(name, version.min(5), qh, ()));
                }
            }
        }
    }

    impl Dispatch<WlSeat, ()> for ActivationState {
        fn event(
            state: &mut Self,
            seat: &WlSeat,
            event: <WlSeat as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            qh: &QueueHandle<Self>,
        ) {
            if let wl_seat::Event::Capabilities {
                capabilities: WEnum::Value(caps),
            } = event
            {
                if caps.contains(wl_seat::Capability::Keyboard) && state.keyboard.is_none() {
                    state.keyboard = Some(seat.get_keyboard(qh, ()));
                }
                if caps.contains(wl_seat::Capability::Pointer) && state.pointer.is_none() {
                    state.pointer = Some(seat.get_pointer(qh, ()));
                }
            }
        }
    }

    impl Dispatch<WlKeyboard, ()> for ActivationState {
        fn event(
            state: &mut Self,
            _proxy: &WlKeyboard,
            event: <WlKeyboard as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
            match event {
                wl_keyboard::Event::Key { serial, .. }
                | wl_keyboard::Event::Enter { serial, .. }
                | wl_keyboard::Event::Modifiers { serial, .. } => {
                    state.last_serial = Some(serial);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlPointer, ()> for ActivationState {
        fn event(
            state: &mut Self,
            _proxy: &WlPointer,
            event: <WlPointer as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
            if let wl_pointer::Event::Button { serial, .. } = event {
                state.last_serial = Some(serial);
            }
        }
    }

    impl Dispatch<XdgActivationV1, ()> for ActivationState {
        fn event(
            _state: &mut Self,
            _proxy: &XdgActivationV1,
            _event: <XdgActivationV1 as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
        }
    }

    impl Dispatch<XdgActivationTokenV1, ()> for ActivationState {
        fn event(
            state: &mut Self,
            proxy: &XdgActivationTokenV1,
            event: <XdgActivationTokenV1 as Proxy>::Event,
            _data: &(),
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
            if let xdg_activation_token_v1::Event::Done { token } = event {
                state.token = Some(token);
                proxy.destroy();
            }
        }
    }

    struct WaylandFocus {
        connection: Connection,
        queue: EventQueue<ActivationState>,
        state: ActivationState,
    }

    /// Persistent helper for cross-window focus switching on Wayland (`xdg_activation_v1`
    /// with live seat input serials) and X11 (`Window::focus_window`).
    pub struct WindowFocus {
        wayland: Option<WaylandFocus>,
        wayland_failed: bool,
    }

    impl WindowFocus {
        pub fn new() -> Self {
            Self {
                wayland: None,
                wayland_failed: false,
            }
        }

        pub fn ensure_init(&mut self, window: &Window) {
            if self.wayland.is_some() || self.wayland_failed || !is_wayland(window) {
                return;
            }
            match setup_wayland_focus(window) {
                Ok(wl) => self.wayland = Some(wl),
                Err(error) => {
                    tracing::debug!(%error, "Wayland xdg_activation_v1 init skipped");
                    self.wayland_failed = true;
                }
            }
        }

        pub fn pump(&mut self) {
            if let Some(wl) = &mut self.wayland {
                let WaylandFocus { queue, state, .. } = wl;
                let _ = queue.dispatch_pending(state);
            }
        }

        pub fn activate(&mut self, from: &Window, target: &Window) {
            self.ensure_init(from);
            if let (Ok(from_handle), Ok(target_handle)) =
                (from.window_handle(), target.window_handle())
            {
                if let (RawWindowHandle::Wayland(from_wl), RawWindowHandle::Wayland(target_wl)) =
                    (from_handle.as_raw(), target_handle.as_raw())
                {
                    if let Err(error) = self.activate_wayland(
                        from_wl.surface.as_ptr(),
                        target_wl.surface.as_ptr(),
                    ) {
                        tracing::debug!(%error, "Wayland xdg_activation_v1 window switch failed");
                    }
                }
            }
            target.focus_window();
        }

        fn activate_wayland(
            &mut self,
            from_surface_ptr: *mut std::ffi::c_void,
            target_surface_ptr: *mut std::ffi::c_void,
        ) -> Result<(), String> {
            let Some(wl) = &mut self.wayland else {
                return Err("Wayland activation unavailable".to_owned());
            };
            let WaylandFocus {
                connection,
                queue,
                state,
            } = wl;
            // Drain any keyboard/pointer events already queued from winit's read so
            // `state.last_serial` holds the exact compositor serial of this keypress/click.
            let _ = queue.dispatch_pending(state);
            let activation = state
                .activation
                .clone()
                .ok_or_else(|| "compositor has no xdg_activation_v1".to_owned())?;

            let from_id = unsafe {
                wayland_client::backend::ObjectId::from_ptr(
                    &wayland_client::protocol::wl_surface::WlSurface::interface(),
                    from_surface_ptr.cast(),
                )
                .map_err(|_| "invalid source wl_surface".to_owned())?
            };
            let target_id = unsafe {
                wayland_client::backend::ObjectId::from_ptr(
                    &wayland_client::protocol::wl_surface::WlSurface::interface(),
                    target_surface_ptr.cast(),
                )
                .map_err(|_| "invalid target wl_surface".to_owned())?
            };
            let from_surface =
                wayland_client::protocol::wl_surface::WlSurface::from_id(connection, from_id)
                    .map_err(|error| error.to_string())?;
            let target_surface =
                wayland_client::protocol::wl_surface::WlSurface::from_id(connection, target_id)
                    .map_err(|error| error.to_string())?;

            state.token = None;
            let qh = queue.handle();
            let token_obj = activation.get_activation_token(&qh, ());
            token_obj.set_surface(&from_surface);
            if let (Some(seat), Some(serial)) = (state.seat.as_ref(), state.last_serial) {
                token_obj.set_serial(serial, seat);
            }
            token_obj.commit();
            queue.roundtrip(state).map_err(|error| error.to_string())?;

            let token = state
                .token
                .take()
                .ok_or_else(|| "compositor did not return an activation token".to_owned())?;
            activation.activate(token, &target_surface);
            queue.flush().map_err(|error| error.to_string())?;
            Ok(())
        }
    }

    fn setup_wayland_focus(window: &Window) -> Result<WaylandFocus, String> {
        let display = window.display_handle().map_err(|error| error.to_string())?;
        let RawDisplayHandle::Wayland(wayland) = display.as_raw() else {
            return Err("not a Wayland display".to_owned());
        };
        let backend = unsafe {
            wayland_client::backend::Backend::from_foreign_display(wayland.display.as_ptr().cast())
        };
        let connection = Connection::from_backend(backend);
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let _registry = connection.display().get_registry(&qh, ());
        let mut state = ActivationState {
            activation: None,
            seat: None,
            keyboard: None,
            pointer: None,
            last_serial: None,
            token: None,
        };
        // First roundtrip binds globals; second roundtrip receives wl_seat capabilities
        // and creates wl_keyboard / wl_pointer serial listeners.
        queue.roundtrip(&mut state).map_err(|error| error.to_string())?;
        if state.activation.is_none() {
            return Err("compositor has no xdg_activation_v1".to_owned());
        }
        queue.roundtrip(&mut state).map_err(|error| error.to_string())?;
        Ok(WaylandFocus {
            connection,
            queue,
            state,
        })
    }

    pub fn is_wayland(window: &Window) -> bool {
        window
            .window_handle()
            .is_ok_and(|handle| matches!(handle.as_raw(), RawWindowHandle::Wayland(_)))
    }

    fn setup_wayland(window: &Window, surface_ptr: *mut std::ffi::c_void) -> Result<WaylandGrab, String> {
        let display = window.display_handle().map_err(|error| error.to_string())?;
        let RawDisplayHandle::Wayland(wayland) = display.as_raw() else {
            return Err("the window is not a Wayland surface".to_owned());
        };
        let backend = unsafe {
            wayland_client::backend::Backend::from_foreign_display(wayland.display.as_ptr().cast())
        };
        let connection = Connection::from_backend(backend);
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let _registry = connection.display().get_registry(&qh, ());
        let mut state = InhibitState {
            manager: None,
            seat: None,
        };
        queue.roundtrip(&mut state).map_err(|error| error.to_string())?;
        if state.manager.is_none() || state.seat.is_none() {
            return Err("this desktop has no keyboard-shortcuts inhibitor".to_owned());
        }
        let surface_id = unsafe {
            wayland_client::backend::ObjectId::from_ptr(
                &wayland_client::protocol::wl_surface::WlSurface::interface(),
                surface_ptr.cast(),
            )
            .map_err(|_| "the window surface is not a wl_surface".to_owned())?
        };
        let surface = wayland_client::protocol::wl_surface::WlSurface::from_id(&connection, surface_id)
            .map_err(|error| error.to_string())?;
        Ok(WaylandGrab {
            queue,
            state,
            surface,
            inhibitor: None,
        })
    }

    fn log_once(message: &str) {
        if !LOGGED_MISS.swap(true, Ordering::Relaxed) {
            tracing::warn!("{message}. Alt+Tab will stay on Ubuntu while that lasts.");
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use winit::window::Window;

    pub struct Grab;

    impl Grab {
        pub fn new() -> Self {
            Self
        }

        pub fn set(&mut self, _window: &Window, _on: bool) {}

        pub fn force_reset(&mut self) {}

        pub fn pump(&mut self) {}
    }

    pub struct WindowFocus;

    impl WindowFocus {
        pub fn new() -> Self {
            Self
        }

        pub fn ensure_init(&mut self, _window: &Window) {}

        pub fn pump(&mut self) {}

        pub fn activate(&mut self, _from: &Window, target: &Window) {
            target.focus_window();
        }
    }

    pub fn is_wayland(_window: &Window) -> bool {
        false
    }
}

pub use platform::{Grab, WindowFocus, is_wayland};
