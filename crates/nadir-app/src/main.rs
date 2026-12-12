//! Nadir — an unofficial desktop controller and local WebSocket server for OBSBOT Tail 2 cameras.

mod backend;
mod convert;
mod gamepad;
mod instance;
#[cfg(target_os = "macos")]
mod mac_capture;
mod preview;
mod server;
mod steam_controller;
mod ui;

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use clap::Parser;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    AppContext as _, Bounds, KeyBinding, Menu, MenuItem, Size, TitlebarOptions, WindowBounds,
    WindowOptions, actions, point, px,
};
use nadir_core::{Config, ShotStore};
use tracing_subscriber::EnvFilter;

use crate::backend::BackendRuntime;
use crate::gamepad::GamepadRuntime;
use crate::instance::InstanceGuard;
use crate::preview::PreviewRuntime;
use crate::ui::NadirView;
use crate::ui::theme::apply_nadir_theme;

actions!(nadir, [Quit, CloseWindow]);

/// Owns all background runtimes and guarantees the preview & gamepad threads shut down
/// (stopping any gamepad-owned jog) before the Tokio backend tears down.
struct AppRuntimes {
    preview: Option<PreviewRuntime>,
    gamepad: GamepadRuntime,
    backend: BackendRuntime,
}

impl AppRuntimes {
    fn shutdown(self) {
        if let Some(preview) = self.preview {
            preview.shutdown();
        }
        self.gamepad.shutdown();
        self.backend.shutdown();
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "nadir",
    version,
    about = "Nadir — an unofficial controller for OBSBOT Tail 2 cameras"
)]
struct Cli {
    /// Camera LAN IP address (overrides config.toml and NADIR_CAMERA_IP).
    #[arg(long, env = "NADIR_CAMERA_IP")]
    ip: Option<IpAddr>,

    /// Local 127.0.0.1 WebSocket API port (overrides config.toml and NADIR_API_PORT).
    #[arg(long, env = "NADIR_API_PORT")]
    port: Option<u16>,

    /// Explicit path to config.toml (defaults to platform config directory).
    #[arg(long)]
    config: Option<PathBuf>,

    /// Explicit path to shots.json (defaults to platform data directory).
    #[arg(long)]
    shots: Option<PathBuf>,

    /// Run only the camera backend and local 127.0.0.1 WebSocket server without opening a GUI window.
    #[arg(long)]
    headless: bool,
}

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(s) = sigterm.as_mut() {
                    let _ = s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();

    let config_path = match cli.config {
        Some(p) => p,
        None => Config::default_path().context("resolving default config path")?,
    };
    let shots_path = match cli.shots {
        Some(p) => p,
        None => ShotStore::default_path().context("resolving default shot store path")?,
    };

    let mut config = Config::load(&config_path)
        .with_context(|| format!("loading config from {}", config_path.display()))?;
    config.ensure_cameras();
    config.ensure_virtual_cameras();
    config
        .apply_env()
        .context("applying environment overrides")?;
    if let Some(ip) = cli.ip {
        config.camera_ip = Some(ip);
        if let Some(active) = config.active_camera_mut() {
            active.ip = Some(ip);
        }
    }
    if let Some(port) = cli.port {
        config.api_port = port;
    }
    let initial_theme = config.theme;

    let store = ShotStore::open(&shots_path)
        .with_context(|| format!("opening shot store at {}", shots_path.display()))?;

    let _instance_guard = InstanceGuard::acquire_default()?;
    let runtime = BackendRuntime::start(config, config_path, store)?;
    let handle = runtime.handle();
    if cli.headless {
        handle.set_gamepad_background_input(true);
    }
    let gamepad = GamepadRuntime::start(handle.clone());
    let preview_rt = if cli.headless {
        None
    } else {
        Some(PreviewRuntime::start())
    };
    let preview_handle = preview_rt.as_ref().map(PreviewRuntime::handle);
    let runtimes = AppRuntimes {
        preview: preview_rt,
        gamepad,
        backend: runtime,
    };
    let api_addr = handle.api_addr();
    tracing::info!("Nadir local API ready at ws://{api_addr}/ws");

    if cli.headless {
        tracing::info!("running in headless mode; press Ctrl-C or send SIGTERM to stop");
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("creating signal runtime")?;
        rt.block_on(wait_for_termination_signal());
        runtimes.shutdown();
        return Ok(());
    }

    let runtime_slot = Arc::new(Mutex::new(Some(runtimes)));
    let quit_slot = Arc::clone(&runtime_slot);

    let preview_for_ui = preview_handle.context("preview runtime missing in GUI mode")?;

    gpui_kit::application()
        .with_assets(gpui_kit::assets::AllAssets)
        .run(move |cx| {
            gpui_kit::init(cx);
            apply_nadir_theme(initial_theme, cx);

            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.on_action(|_: &CloseWindow, cx| {
                if let Some(window) = cx.active_window() {
                    let _ = window.update(cx, |_, window, _| window.remove_window());
                }
            });
            #[cfg(target_os = "macos")]
            cx.bind_keys([
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("cmd-w", CloseWindow, None),
            ]);
            #[cfg(not(target_os = "macos"))]
            cx.bind_keys([
                KeyBinding::new("ctrl-q", Quit, None),
                KeyBinding::new("alt-f4", Quit, None),
                KeyBinding::new("ctrl-w", CloseWindow, None),
            ]);
            cx.set_menus([
                Menu::new("Nadir").items([MenuItem::action("Quit Nadir", Quit)]),
                Menu::new("Window").items([MenuItem::action("Close Window", CloseWindow)]),
            ]);

            let main_window_slot: Arc<Mutex<Option<gpui_kit::AnyWindowHandle>>> =
                Arc::new(Mutex::new(None));
            let main_slot_for_close = Arc::clone(&main_window_slot);
            // Quit whenever the main controller window closes (so an open pop-out preview never
            // leaves a control-less process behind) or when all windows are closed.
            cx.on_window_closed(move |cx, _| {
                let main_closed = main_slot_for_close
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .is_some_and(|main_handle| !cx.windows().contains(&main_handle));
                if main_closed || cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            // On macOS, Cmd-Q calls [NSApp terminate:] which exits without returning from .run().
            // Shut down the backend inside on_app_quit so any active jog always stops cleanly.
            let slot_for_quit = Arc::clone(&quit_slot);
            cx.on_app_quit(move |_| {
                let maybe_rt = slot_for_quit.lock().ok().and_then(|mut guard| guard.take());
                async move {
                    if let Some(rt) = maybe_rt {
                        rt.shutdown();
                    }
                }
            })
            .detach();

            let bounds = Bounds::centered(
                None,
                Size {
                    width: px(1280.0),
                    height: px(840.0),
                },
                cx,
            );
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(Size {
                    width: px(960.0),
                    height: px(640.0),
                }),
                titlebar: Some(TitlebarOptions {
                    title: None,
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(12.0), px(14.0))),
                }),
                ..TitleBar::window_options()
            };
            match gpui_kit::open_window(options, cx, move |window, cx| {
                window.set_window_title("Nadir — Unofficial Controller for OBSBOT Tail 2");
                cx.new(|cx| NadirView::new(handle.clone(), preview_for_ui.clone(), window, cx))
            }) {
                Ok((win_handle, _)) => {
                    if let Ok(mut guard) = main_window_slot.lock() {
                        *guard = Some(win_handle);
                    }
                }
                Err(err) => {
                    tracing::error!("failed to open Nadir window: {err}");
                    cx.quit();
                }
            }
        });

    if let Ok(mut guard) = runtime_slot.lock()
        && let Some(rt) = guard.take()
    {
        rt.shutdown();
    }
    Ok(())
}
