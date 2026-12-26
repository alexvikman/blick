//! Blick desktop application entrypoint.

#![deny(unsafe_code)]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod aac_eld;
mod actions;
mod command_palette;
mod file_transfer;
mod host_editor;
mod icons;
#[cfg(target_os = "macos")]
mod macos_audio;
#[cfg(target_os = "macos")]
mod macos_edr_layer;
mod macos_hotkeys;
#[cfg(target_os = "macos")]
mod macos_surface;
#[cfg(target_os = "macos")]
mod macos_video_decoder;
mod media_worker;
mod observe_grid;
mod probe;
mod quick_connect;
mod screen_view;
mod settings_view;
mod text_input;
mod theme;
mod updater;
mod url_handler;
mod vault_modal;
mod virtual_display_window;
mod window_state;
#[cfg(target_os = "windows")]
mod windows_audio;
mod windows_keyboard_hook;
#[cfg(target_os = "windows")]
mod windows_video_decoder;
mod workspace;

use blick_net::SshConnectConfig;
use blick_rfb::ConnectionConfig;
use gpui::{
    App, Bounds, Menu, MenuItem, QuitMode, TitlebarOptions, WindowBounds, WindowOptions, point,
    prelude::*, px, size,
};
use tracing::warn;

use crate::actions::{
    AddHost, CheckForUpdates, CloseTab, CloseWindow, LockVault, NewWindow, NextTab,
    OpenCommandPalette, OpenObserveGrid, OpenSettings, PopOutSession, PrevTab, QuickConnect, Quit,
    ToggleFullScreen, ToggleKeyboardCapture, ToggleObserveOnly, ToggleScaling, ToggleSidebar,
    ToggleTheme,
};
use crate::url_handler::{BlickUrlAction, parse_blick_url};
use crate::workspace::Workspace;

fn init_logging(cli_args: &[String]) {
    let is_probe = cli_args.iter().any(|a| a == "--probe");
    let debug_enabled = !is_probe
        && (cli_args.iter().any(|a| a == "--debug" || a == "--profile")
            || std::env::var("BLICK_DEBUG").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            || std::env::var("BLICK_PROFILE")
                .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            || std::env::var("RUST_LOG").is_ok_and(|v| !v.trim().is_empty()));

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        if debug_enabled {
            tracing_subscriber::EnvFilter::new(
                "blick=debug,blick_rfb=debug,blick_net=debug,blick_vault=debug,warn",
            )
        } else {
            tracing_subscriber::EnvFilter::new("blick=info,warn")
        }
    });

    if debug_enabled {
        let log_dir = dirs::config_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("Blick");
        let dir_ok = match std::fs::symlink_metadata(&log_dir) {
            Ok(meta) => !meta.file_type().is_symlink() && meta.is_dir(),
            Err(_) => {
                if std::fs::create_dir_all(&log_dir).is_ok() {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = std::fs::set_permissions(
                            &log_dir,
                            std::fs::Permissions::from_mode(0o700),
                        );
                    }
                    true
                } else {
                    false
                }
            }
        };
        let log_path = log_dir.join("debug.log");
        let log_not_symlink = std::fs::symlink_metadata(&log_path)
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(true);
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        if dir_ok
            && log_not_symlink
            && let Ok(file) = opts.open(&log_path)
        {
            let shared = std::sync::Arc::new(std::sync::Mutex::new(file));
            tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_ansi(false)
                .with_writer(move || FlushingLogWriter(std::sync::Arc::clone(&shared)))
                .init();
            tracing::info!(path = %log_path.display(), "Blick debug log file initialized");
            return;
        }
    }

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .init();
}

struct FlushingLogWriter(std::sync::Arc<std::sync::Mutex<std::fs::File>>);

impl std::io::Write for FlushingLogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Ok(mut f) = self.0.lock() {
            let n = f.write(buf)?;
            let _ = f.flush();
            Ok(n)
        } else {
            Ok(buf.len())
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if let Ok(mut f) = self.0.lock() {
            f.flush()
        } else {
            Ok(())
        }
    }
}

fn main() {
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    init_logging(&cli_args);

    // Headless live probe / profiler mode (`blick-app --probe [options]`).
    if cli_args.iter().any(|a| a == "--probe") {
        let code = probe::run_cli(&cli_args);
        std::process::exit(code);
    }

    // Opt-in flight-recorder profiler via `--profile` CLI flag (or `BLICK_PROFILE=1` env var).
    if cli_args.iter().any(|a| a == "--profile") {
        blick_rfb::profiler::set_global_profiling_enabled(true);
    }

    // Clean up any leftover `.old` or staged `.msi` files from a completed self-update.
    if let Some(target) = updater::InstallTarget::detect() {
        target.cleanup_previous_update();
    }

    // Optional initial `blick://` URL passed on the CLI
    let initial_url_action: Option<BlickUrlAction> = std::env::args()
        .skip(1)
        .find(|a| a.starts_with("blick://"))
        .and_then(|raw| match parse_blick_url(&raw) {
            Ok(act) => Some(act),
            Err(err) => {
                warn!(url = %raw, %err, "Ignoring invalid CLI blick:// URL");
                None
            }
        });

    let (url_tx, mut url_rx) = tokio::sync::mpsc::unbounded_channel::<BlickUrlAction>();
    if let Some(act) = initial_url_action {
        let _ = url_tx.send(act);
    }

    let app = gpui_platform::application()
        .with_assets(icons::BlickAssets)
        .with_quit_mode(QuitMode::LastWindowClosed);
    let url_tx_open = url_tx.clone();
    app.on_open_urls(move |urls| {
        for raw in urls {
            match parse_blick_url(&raw) {
                Ok(act) => {
                    let _ = url_tx_open.send(act);
                }
                Err(err) => warn!(url = %raw, %err, "Ignoring invalid blick:// URL"),
            }
        }
    });

    app.run(move |cx: &mut App| {
        actions::bind_default_keys(cx);
        configure_menus(cx);

        cx.on_action(|_: &Quit, cx| {
            macos_hotkeys::restore_all();
            cx.quit();
        });
        cx.on_action(|_: &NewWindow, cx| open_main_window(cx));
        cx.on_action(|_: &CloseWindow, cx| {
            if let Some(window) = cx.active_window() {
                let _ = window.update(cx, |_, window, _| window.remove_window());
            } else {
                cx.quit();
            }
        });
        cx.on_action(|_: &ToggleFullScreen, cx| {
            if let Some(window) = cx.active_window() {
                let _ = window.update(cx, |_, window, _| window.toggle_fullscreen());
            }
        });

        open_main_window(cx);
        cx.activate(true);

        // Dispatch incoming `blick://` URL actions into the active workspace window.
        cx.spawn(async move |cx| {
            while let Some(action) = url_rx.recv().await {
                cx.update(|cx| {
                    let target = cx
                        .active_window()
                        .and_then(|w| w.downcast::<Workspace>())
                        .or_else(|| {
                            cx.windows()
                                .into_iter()
                                .find_map(|w| w.downcast::<Workspace>())
                        });
                    if let Some(handle) = target {
                        let _ = handle.update(cx, |ws, window, cx| {
                            cx.activate(true);
                            window.activate_window();
                            ws.handle_url_action(action, window, cx);
                        });
                    }
                });
            }
        })
        .detach();
    });
}

/// Open the primary tabbed Blick workspace window.
pub fn open_main_window(cx: &mut App) {
    let placement = window_state::resolve_startup_placement(cx);
    let options = WindowOptions {
        window_bounds: Some(placement.window_bounds),
        display_id: placement.display_id,
        window_min_size: Some(size(px(680.0), px(440.0))),
        titlebar: Some(TitlebarOptions {
            title: Some("Blick".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(12.0), px(13.0))),
        }),
        app_owns_titlebar_drag: true,
        focus: true,
        show: true,
        ..Default::default()
    };

    cx.open_window(options, |window, cx| {
        cx.new(|cx| Workspace::new_main(window, cx))
    })
    .detach_and_log_err(cx);
}

/// Open a dedicated standalone window for a single remote Mac session (Pop Out / New Window).
pub fn open_session_window(
    cx: &mut App,
    config: ConnectionConfig,
    ssh_tunnel: Option<SshConnectConfig>,
) {
    let title = config.host.clone();
    let bounds = Bounds::centered(None, size(px(1280.0), px(820.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(480.0), px(320.0))),
        titlebar: Some(TitlebarOptions {
            title: Some(format!("Blick — {title}").into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(13.0), px(12.0))),
        }),
        app_owns_titlebar_drag: true,
        focus: true,
        show: true,
        ..Default::default()
    };

    cx.open_window(options, move |window, cx| {
        let cfg = config.clone();
        let ssh = ssh_tunnel.clone();
        cx.new(|cx| Workspace::new_standalone(cfg, ssh, window, cx))
    })
    .detach_and_log_err(cx);
}

fn configure_menus(cx: &mut App) {
    cx.set_menus(vec![
        Menu {
            name: "Blick".into(),
            items: vec![
                MenuItem::action("Settings…", OpenSettings),
                MenuItem::action("Check for Updates…", CheckForUpdates),
                MenuItem::action("Toggle Light / Dark Theme", ToggleTheme),
                MenuItem::separator(),
                MenuItem::action("Lock Vault", LockVault),
                MenuItem::separator(),
                MenuItem::action("Quit Blick", Quit),
            ],
            disabled: false,
        },
        Menu {
            name: "Session".into(),
            items: vec![
                MenuItem::action("Command Palette…", OpenCommandPalette),
                MenuItem::action("Live Observe Grid", OpenObserveGrid),
                MenuItem::action("Quick Connect…", QuickConnect),
                MenuItem::action("Save New Mac to Vault…", AddHost),
                MenuItem::action("New Window", NewWindow),
                MenuItem::separator(),
                MenuItem::action("Pop Out Session to Window", PopOutSession),
                MenuItem::action("Next Tab", NextTab),
                MenuItem::action("Previous Tab", PrevTab),
                MenuItem::separator(),
                MenuItem::action("Close Tab", CloseTab),
                MenuItem::action("Close Window", CloseWindow),
            ],
            disabled: false,
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Toggle Macs Sidebar", ToggleSidebar),
                MenuItem::separator(),
                MenuItem::action("Toggle Fit / 1:1 Scaling", ToggleScaling),
                MenuItem::action("Toggle Observe Only", ToggleObserveOnly),
                MenuItem::action("Toggle Keyboard Capture", ToggleKeyboardCapture),
                MenuItem::separator(),
                MenuItem::action("Toggle Full Screen", ToggleFullScreen),
            ],
            disabled: false,
        },
    ]);
}
