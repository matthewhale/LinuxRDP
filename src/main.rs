mod app;
mod clipboard_hub;
mod clipboard_os;
mod display;
#[cfg(feature = "entra-auth")]
mod entra_login;
mod draw;
mod font;
mod grab;
mod keys;
mod session;
mod store;

use std::fs::OpenOptions;

use tracing_subscriber::EnvFilter;
use winit::event_loop::EventLoop;

use crate::app::App;
use crate::session::SessionEvent;
use crate::store::Store;

fn main() -> anyhow::Result<()> {
    #[cfg(feature = "entra-auth")]
    if let Some(uri) = std::env::args()
        .nth(1)
        .filter(|arg| crate::entra_login::is_oauth_callback_uri(arg))
    {
        return crate::entra_login::forward_callback_uri(&uri);
    }

    let store = Store::load();
    init_log();
    install_panic_hook();
    let event_loop = EventLoop::<SessionEvent>::with_user_event().build()?;
    let context = softbuffer::Context::new(event_loop.owned_display_handle())
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let mut app = App::new(event_loop.create_proxy(), context, store);
    event_loop.run_app(&mut app)?;
    Ok(())
}

fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        tracing::error!(thread = name, %info, "panic");
        prev(info);
    }));
}

fn init_log() {
    let filter = EnvFilter::try_from_env("LINUXRDP_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let file = log_file();
    if let Some(file) = file {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .with_writer(file)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
    }
}

fn log_file() -> Option<std::fs::File> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| std::env::var_os("USERPROFILE"))
                .map(|home| std::path::PathBuf::from(home).join(".local").join("share"))
        })?;
    let dir = home.join("linuxrdp");
    std::fs::create_dir_all(&dir).ok()?;
    OpenOptions::new().create(true).append(true).open(dir.join("linuxrdp.log")).ok()
}
