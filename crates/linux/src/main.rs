//! `nix3code-linux` — native Linux desktop client powered by Iced 0.14 and `nc-client`.

use std::path::PathBuf;
use std::sync::Arc;

use iced::Theme;
use nc_client::Hub;
use nc_linux::app::App;
use nc_linux::key::FileDeviceKey;

fn state_dir() -> PathBuf {
    if let Ok(home) = std::env::var("NIX3CODE_HOME") {
        return PathBuf::from(home).join("linux-client");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".nix3code").join("linux-client")
}

fn main() -> iced::Result {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .try_init();

    let dir = state_dir();
    let key = Arc::new(FileDeviceKey::load_or_create(&dir).expect("load or create device key"));

    // Hub::new spawns per-host supervisors on the active tokio runtime.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("nix3code-linux-core")
        .build()
        .expect("tokio runtime");
    let hub = {
        let _guard = rt.enter();
        Hub::new(dir, key)
    };

    // Keep the core runtime alive for the duration of the GUI process.
    let _keep_rt = Box::leak(Box::new(rt));

    iced::application(move || App::new(hub.clone()), App::update, App::view)
        .title(App::title)
        .subscription(App::subscription)
        .theme(Theme::Dark)
        .run()
}
