//! Blick desktop application entrypoint.

#![deny(unsafe_code)]
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod actions;
mod command_palette;
mod host_editor;
mod observe_grid;
mod quick_connect;
mod screen_view;
mod settings_view;
mod text_input;
mod theme;
mod vault_modal;
mod workspace;

use blick_rfb::ConnectionConfig;
use gpui::{
    App, Bounds, Menu, MenuItem, QuitMode, TitlebarOptions, WindowBounds, WindowOptions, point,
    prelude::*, px, size,
};

use crate::actions::{
    AddHost, CloseTab, CloseWindow, LockVault, NewWindow, NextTab, OpenCommandPalette,
    OpenObserveGrid, OpenSettings, PopOutSession, PrevTab, QuickConnect, Quit, ToggleFullScreen,
    ToggleKeyboardCapture, ToggleObserveOnly, ToggleScaling, ToggleSidebar, ToggleTheme,
};
use crate::workspace::Workspace;

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("blick=info,warn")),
        )
        .init();

    let app = gpui_platform::application().with_quit_mode(QuitMode::LastWindowClosed);

    app.run(|cx: &mut App| {
        actions::bind_default_keys(cx);
        configure_menus(cx);

        cx.on_action(|_: &Quit, cx| cx.quit());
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
    });
}

/// Open the primary tabbed Blick workspace window.
pub fn open_main_window(cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(1260.0), px(800.0)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(680.0), px(440.0))),
        titlebar: Some(TitlebarOptions {
            title: Some("Blick".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(13.0), px(12.0))),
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
pub fn open_session_window(cx: &mut App, config: ConnectionConfig) {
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
        cx.new(|cx| Workspace::new_standalone(cfg, window, cx))
    })
    .detach_and_log_err(cx);
}

fn configure_menus(cx: &mut App) {
    cx.set_menus(vec![
        Menu {
            name: "Blick".into(),
            items: vec![
                MenuItem::action("Settings…", OpenSettings),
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
