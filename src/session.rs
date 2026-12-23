//! One live IronRDP session. The window owns the framebuffer and sends input.

use std::num::NonZeroU16;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ironrdp::client::config::{ClipboardType, Config, ConfigBuilder, Destination};
use ironrdp::client::output_channel::output_channel;
use ironrdp::client::rdp::{DesktopUpdate, RdpClient, RdpInputEvent, RdpInputSender, RdpOutputEvent};
use ironrdp::pdu::geometry::InclusiveRectangle;
use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;
use winit::event_loop::EventLoopProxy;

use crate::clipboard_hub::ClipboardHub;
use crate::display::{DisplaySettings, QualityPreset};
use crate::keys::{self, Database};
use crate::store::{SavedConnection, Store};

pub enum SessionNotice {
    InputReady(RdpInputSender),
    #[allow(dead_code)]
    Status(String),
    SetupFailed(String),
    Rdp(RdpOutputEvent),
}

pub struct SessionEvent {
    pub id: u64,
    pub notice: SessionNotice,
}

pub struct Session {
    pub id: u64,
    pub saved: SavedConnection,
    pub display: DisplaySettings,
    pub input: Option<RdpInputSender>,
    pub cancel: tokio::sync::watch::Sender<bool>,
    pub keys: Database,
    pub frame: Vec<u32>,
    pub width: u16,
    pub height: u16,
    pub last_resize: Option<(u16, u16)>,
    pub status: String,
    pub connected: bool,
    pub failed: bool,
    pub suppressed: bool,
    /// Set once setup / browser sign-in completes and the RDP handshake begins.
    pub handshake_started: Option<Instant>,
    /// Set when the RDP session reports Connected, even if the first desktop frame is still missing.
    pub connected_at: Option<Instant>,
    pub last_rx_bytes: u64,
    pub last_rx_at: Instant,
    pub stream_mbps: f64,
}

pub fn label(saved: &SavedConnection) -> String {
    let name = saved.name.trim();
    if !name.is_empty() {
        return name.to_owned();
    }
    subtitle(saved)
}

pub fn subtitle(saved: &SavedConnection) -> String {
    if saved.user.is_empty() {
        saved.host.clone()
    } else if saved.domain.is_empty() {
        format!("{}@{}", saved.user, saved.host)
    } else {
        format!("{}\\{}@{}", saved.domain, saved.user, saved.host)
    }
}

#[allow(dead_code)]
pub fn list_label(saved: &SavedConnection) -> String {
    let name = saved.name.trim();
    let sub = subtitle(saved);
    let suffix = if saved.entra { " [Entra]" } else { "" };
    if name.is_empty() {
        format!("{sub}{suffix}")
    } else {
        format!("{name} — {sub}{suffix}")
    }
}

pub fn start(
    proxy: EventLoopProxy<SessionEvent>,
    id: u64,
    saved: SavedConnection,
    password: String,
    desktop: (u16, u16),
    scale: u32,
    store: Store,
    clipboard: ClipboardHub,
) -> anyhow::Result<Session> {
    #[cfg(feature = "entra-auth")]
    if saved.entra {
        crate::entra_login::normalize_hostname(saved.host.trim())
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let user = saved.user.trim();
        if !user.is_empty() && !user.contains('@') {
            anyhow::bail!("Entra sign-in needs your work email (UPN), e.g. you@company.com");
        }
    }

    let initial_status = if saved.entra {
        "Finish Microsoft sign-in in your browser... (Esc to cancel)".to_owned()
    } else {
        "Connecting...".to_owned()
    };
    let display = saved.display;
    let (cancel, cancel_rx) = tokio::sync::watch::channel(false);
    spawn(proxy, id, saved.clone(), password, desktop, scale, store, clipboard, cancel_rx);
    Ok(Session {
        id,
        saved,
        display,
        input: None,
        cancel,
        keys: Database::new(),
        frame: Vec::new(),
        width: desktop.0,
        height: desktop.1,
        last_resize: Some(desktop),
        status: initial_status,
        connected: false,
        failed: false,
        suppressed: false,
        handshake_started: None,
        connected_at: None,
        last_rx_bytes: 0,
        last_rx_at: Instant::now(),
        stream_mbps: 0.0,
    })
}

async fn build_config(
    saved: &SavedConnection,
    password: String,
    desktop: (u16, u16),
    scale: u32,
    store: Store,
    #[allow(unused_variables)] cancel: &mut tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<Config> {
    let host_key = saved.host.clone();
    let destination = Destination::new(saved.host.trim()).map_err(|error| anyhow::anyhow!("{error}"))?;
    let quality = saved.display.quality;
    let mut builder = ConfigBuilder::new()
        .with_destination(destination)
        .with_desktop_width(desktop.0.max(640))
        .with_desktop_height(desktop.1.max(480))
        .with_desktop_scale_factor(rdp_scale(scale))
        .with_connection_type(quality_connection_type(quality))
        .with_lossy_compression(quality_lossy_compression(quality))
        .with_performance_flags(quality_performance_flags(quality))
        .with_drawing_orders(false)
        .with_graphics_pipeline(true)
        .with_egfx_persistent_cache(ironrdp::client::egfx_cache::default_cache_path())
        .with_autologon(true)
        .with_sound(true)
        .with_audio_capture(true)
        .with_clipboard(ClipboardType::Enable)
        // Keep the TCP path warm so a laptop sleep/dead route fails the session instead of
        // leaving a fullscreen zombie with the keyboard inhibitor still held.
        .with_input_keepalive_interval(Duration::from_secs(30))
        .with_client_name(client_name())
        .with_client_build(client_build())
        .with_client_dir("C:\\Windows\\System32\\mstscax.dll")
        .with_platform(client_platform());
    if !saved.user.trim().is_empty() {
        builder = builder.with_username(saved.user.trim());
    }
    if !saved.domain.trim().is_empty() {
        builder = builder.with_domain(saved.domain.trim());
    }

    #[cfg(feature = "entra-auth")]
    if saved.entra {
        let login_hint = saved.user.trim();
        let hint = if login_hint.is_empty() {
            None
        } else {
            Some(login_hint)
        };
        let entra_session = crate::entra_login::sign_in(saved.host.trim(), hint, cancel).await?;
        builder = builder
            .with_entra_auth(Arc::new(entra_session))
            .with_certificate_validation_callback(cert_callback(store, host_key, true));
    } else {
        builder = builder
            .with_password(password)
            .with_certificate_validation_callback(cert_callback(store, host_key, false));
    }

    #[cfg(not(feature = "entra-auth"))]
    {
        builder = builder
            .with_password(password)
            .with_certificate_validation_callback(cert_callback(store, host_key, false));
    }

    builder.build().map_err(|error| anyhow::anyhow!("{error}"))
}

fn spawn(
    proxy: EventLoopProxy<SessionEvent>,
    id: u64,
    saved: SavedConnection,
    password: String,
    desktop: (u16, u16),
    scale: u32,
    store: Store,
    clipboard: ClipboardHub,
    mut cancel_rx: tokio::sync::watch::Receiver<bool>,
) {
    std::thread::Builder::new()
        .name(format!("linuxrdp-session-{id}"))
        .spawn(move || {
            let panic_proxy = proxy.clone();
            let panic_clipboard = clipboard.clone();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .thread_name("linuxrdp-tokio")
                    .build()
                    .expect("session runtime");
                runtime.block_on(async move {
                    let run_result: anyhow::Result<()> = async {
                        tracing::info!(id, host = %saved.host, entra = saved.entra, "session setup");
                        let config =
                            build_config(&saved, password, desktop, scale, store, &mut cancel_rx).await?;
                        if *cancel_rx.borrow() {
                            return Ok(());
                        }
                        let (sender, mut receiver) = output_channel(64);
                        let client = RdpClient::new(config, sender)
                            .with_auto_reconnect(2)
                            .with_desktop_updates()
                            .with_cliprdr_backend_factory(clipboard.factory_for(id));
                        let input = client.input_sender();
                        clipboard.attach_sender(id, input.clone());
                        if proxy
                            .send_event(SessionEvent {
                                id,
                                notice: SessionNotice::InputReady(input),
                            })
                            .is_err()
                        {
                            clipboard.detach_session(id);
                            return Ok(());
                        }
                        let fwd_proxy = proxy.clone();
                        let forwarder = tokio::spawn(async move {
                            while let Some(event) = receiver.recv().await {
                                if fwd_proxy
                                    .send_event(SessionEvent {
                                        id,
                                        notice: SessionNotice::Rdp(event),
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        });
                        tracing::info!(id, "rdp handshake starting");
                        client.run().await;
                        tracing::info!(id, "rdp session ended");
                        clipboard.detach_session(id);
                        forwarder.abort();
                        Ok(())
                    }
                    .await;
                    if let Err(error) = run_result {
                        clipboard.detach_session(id);
                        if *cancel_rx.borrow() {
                            tracing::info!(id, "session setup cancelled");
                        } else {
                            tracing::error!(id, %error, "session setup failed");
                            let _ = proxy.send_event(SessionEvent {
                                id,
                                notice: SessionNotice::SetupFailed(error.to_string()),
                            });
                        }
                    }
                });
            }));
            if outcome.is_err() {
                panic_clipboard.detach_session(id);
                tracing::error!(id, "rdp session thread panicked");
                let _ = panic_proxy.send_event(SessionEvent {
                    id,
                    notice: SessionNotice::Rdp(RdpOutputEvent::Terminated(Err(
                        ironrdp::session::SessionError::new(
                            "session crashed (see linuxrdp.log)",
                            ironrdp::session::SessionErrorKind::General,
                        ),
                    ))),
                });
            }
        })
        .expect("session thread");
}

fn rdp_scale(scale: u32) -> u32 {
    match scale {
        0..=119 => 100,
        120..=159 => 140,
        _ => 180,
    }
}

fn quality_connection_type(quality: QualityPreset) -> ironrdp::pdu::gcc::ConnectionType {
    match quality {
        QualityPreset::Auto => ironrdp::pdu::gcc::ConnectionType::Autodetect,
        QualityPreset::Best => ironrdp::pdu::gcc::ConnectionType::Lan,
        QualityPreset::High => ironrdp::pdu::gcc::ConnectionType::BroadbandHigh,
        QualityPreset::Balanced => ironrdp::pdu::gcc::ConnectionType::Wan,
        QualityPreset::Low => ironrdp::pdu::gcc::ConnectionType::BroadbandLow,
    }
}

fn quality_lossy_compression(quality: QualityPreset) -> bool {
    !matches!(quality, QualityPreset::Best)
}

fn quality_performance_flags(
    quality: QualityPreset,
) -> ironrdp::pdu::rdp::client_info::PerformanceFlags {
    use ironrdp::pdu::rdp::client_info::PerformanceFlags;
    match quality {
        QualityPreset::Low => {
            PerformanceFlags::DISABLE_WALLPAPER
                | PerformanceFlags::DISABLE_FULLWINDOWDRAG
                | PerformanceFlags::DISABLE_MENUANIMATIONS
                | PerformanceFlags::DISABLE_THEMING
                | PerformanceFlags::DISABLE_CURSOR_SHADOW
        }
        _ => {
            PerformanceFlags::ENABLE_FONT_SMOOTHING
                | PerformanceFlags::ENABLE_DESKTOP_COMPOSITION
                | PerformanceFlags::DISABLE_MENUANIMATIONS
        }
    }
}

fn cert_callback(
    store: Store,
    host: String,
    entra: bool,
) -> std::sync::Arc<dyn Fn(&[u8], &str, &str) -> bool + Send + Sync> {
    std::sync::Arc::new(move |der: &[u8], _dns: &str, _ip: &str| {
        if entra {
            store.accept_entra_certificate(&host, der)
        } else {
            store.accept_certificate(&host, der)
        }
    })
}

fn client_name() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "linuxrdp".to_owned())
}

fn client_build() -> u32 {
    semver::Version::parse(env!("CARGO_PKG_VERSION"))
        .map_or(0, |version| u32::try_from(version.major * 100 + version.minor * 10 + version.patch).unwrap_or(0))
}

fn client_platform() -> MajorPlatformType {
    #[cfg(target_os = "linux")]
    {
        MajorPlatformType::UNIX
    }
    #[cfg(target_os = "macos")]
    {
        MajorPlatformType::MACINTOSH
    }
    #[cfg(target_os = "windows")]
    {
        MajorPlatformType::WINDOWS
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
    {
        MajorPlatformType::UNSPECIFIED
    }
}

pub fn apply_image(session: &mut Session, buffer: Vec<u32>, width: NonZeroU16, height: NonZeroU16) {
    session.width = width.get();
    session.height = height.get();
    session.frame = buffer;
}

pub fn apply_update(session: &mut Session, update: DesktopUpdate) {
    let width = update.width().get();
    let height = update.height().get();
    let region = update.region();
    ensure_frame(session, width, height);
    blit_region(&mut session.frame, width, &region, update.buffer());
}

fn ensure_frame(session: &mut Session, width: u16, height: u16) {
    let pixels = usize::from(width) * usize::from(height);
    if session.width != width || session.height != height || session.frame.len() != pixels {
        session.frame = vec![0; pixels];
        session.width = width;
        session.height = height;
    }
}

fn blit_region(frame: &mut [u32], frame_width: u16, region: &InclusiveRectangle, src: &[u32]) {
    let Some(region_width) = region.right.checked_sub(region.left).and_then(|span| span.checked_add(1)) else {
        return;
    };
    let Some(region_height) = region.bottom.checked_sub(region.top).and_then(|span| span.checked_add(1)) else {
        return;
    };
    for row in 0..region_height {
        let y = u32::from(region.top) + u32::from(row);
        let dst = (y as usize) * usize::from(frame_width) + usize::from(region.left);
        let from = usize::from(row) * usize::from(region_width);
        let to = from + usize::from(region_width);
        let end = dst + usize::from(region_width);
        if to <= src.len() && end <= frame.len() {
            frame[dst..end].copy_from_slice(&src[from..to]);
        }
    }
}

pub fn send_fast_path(session: &mut Session, operations: impl IntoIterator<Item = ironrdp::input::Operation>) -> bool {
    let Some(input) = &session.input else {
        return true;
    };
    let permit = match input.try_reserve() {
        Ok(permit) => permit,
        Err(tokio::sync::mpsc::error::TrySendError::Full(())) => return false,
        Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => return true,
    };
    let events = session.keys.apply(operations);
    if !events.is_empty() {
        permit.send(RdpInputEvent::FastPath(events));
    }
    true
}

/// Resynchronizes the remote keyboard when a session takes the keys. Returns `false` when the
/// input queue is full, so the caller tries again.
pub fn reset_keyboard(session: &mut Session, locks: Option<keys::LockKeys>, held: keys::Mods) -> bool {
    let Some(input) = &session.input else {
        return false;
    };
    let Ok(permit) = input.try_reserve() else {
        return false;
    };
    permit.send(RdpInputEvent::FastPath(keys::keyboard_reset(&mut session.keys, locks, held)));
    true
}

pub fn release_keys(session: &mut Session) {
    let Some(input) = &session.input else {
        return;
    };
    let permit = match input.try_reserve() {
        Ok(permit) => permit,
        Err(_) => return,
    };
    let events = session.keys.release_all();
    if !events.is_empty() {
        permit.send(RdpInputEvent::FastPath(events));
    }
}

pub fn resize(session: &Session, width: u16, height: u16, scale: u32) {
    if let Some(input) = &session.input {
        let _ = input.try_send(RdpInputEvent::Resize {
            width,
            height,
            scale_factor: rdp_scale(scale),
            physical_size: None,
        });
    }
}

pub fn refresh_display(session: &Session) {
    if let Some(input) = &session.input {
        let _ = input.try_send(RdpInputEvent::RefreshDisplay);
    }
}

pub fn set_output_suppressed(session: &mut Session, suppressed: bool) {
    if !session.connected || session.failed || session.suppressed == suppressed {
        return;
    }
    if let Some(input) = &session.input {
        if input.try_send(RdpInputEvent::SetOutputSuppressed(suppressed)).is_ok() {
            session.suppressed = suppressed;
            if suppressed {
                session.stream_mbps = 0.0;
            }
        }
    }
}

/// Updates `session.stream_mbps` from the incoming RDP wire-byte counter.
/// Returns `true` if a new sample was taken.
pub fn sample_mbps(session: &mut Session, now: Instant) -> bool {
    let dt = now.duration_since(session.last_rx_at).as_secs_f64();
    if dt < 0.45 {
        return false;
    }
    let Some(input) = &session.input else {
        session.stream_mbps = 0.0;
        session.last_rx_at = now;
        return true;
    };
    let total = input.rx_bytes();
    let delta = total.saturating_sub(session.last_rx_bytes);
    session.last_rx_bytes = total;
    session.last_rx_at = now;
    let instant_mbps = (delta as f64 * 8.0) / (dt * 1_000_000.0);
    // Light smoothing so spikes show up fast while idle decays cleanly to 0.0.
    session.stream_mbps = if instant_mbps < 0.005 && session.stream_mbps < 0.05 {
        0.0
    } else {
        session.stream_mbps * 0.35 + instant_mbps * 0.65
    };
    true
}

pub fn close(session: &Session) {
    let _ = session.cancel.send(true);
    if let Some(input) = &session.input {
        input.request_close();
    }
}

#[cfg(test)]
mod tests {
    use ironrdp::client::audio::{Direction, list_devices};

    #[test]
    fn audio_devices_are_enumerable() {
        let outputs = list_devices(Direction::Output);
        let inputs = list_devices(Direction::Input);
        assert!(outputs.iter().any(|dev| dev.is_default), "expected default output audio device");
        assert!(inputs.iter().any(|dev| dev.is_default), "expected default input audio device");
    }
}