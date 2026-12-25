//! Interactive remote Mac screen view with zero-copy Metal `CVPixelBuffer` presentation
//! on macOS, dirty-tile GPU rendering on Windows, and full Apple `RFB 003.889` input forwarding.

#[cfg(not(target_os = "macos"))]
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use blick_net::{SshConnectConfig, SshTunnel, net_runtime};
use blick_rfb::{
    ConnectionConfig, ModifierState, QualityProfile, RemoteScreen, RfbEvent, RfbSession,
    SessionStats, gpui_key_to_keysym, x11,
};
use blick_vault::{ScalingMode, WindowsModifierMap};
use gpui::{
    App, Bounds, ClipboardItem, Context, Corners, Element, ElementId, Entity, EventEmitter,
    FocusHandle, Focusable, GlobalElementId, KeyDownEvent, KeyUpEvent, LayoutId,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels,
    Point, RenderImage, ScrollDelta, ScrollEvent, SharedString, Style, Task, Window, div,
    fill, point, prelude::*, px, relative, size,
};
#[cfg(target_os = "macos")]
use objc2_core_foundation::CFRetained;
#[cfg(target_os = "macos")]
use objc2_core_video::CVPixelBuffer;

#[cfg(target_os = "macos")]
use crate::macos_surface::MetalSurface;
use crate::theme::Theme;

/// Events emitted by [`ScreenView`] up to its owning [`Workspace`].
#[derive(Debug, Clone)]
pub enum ScreenViewEvent {
    TitleChanged(String),
    OpenFileTransfer {
        host_label: String,
        ssh: SshConnectConfig,
    },
    PopOutRequested,
    CloseRequested,
}

/// High-level connection lifecycle state shown in tabs and status overlays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting(String),
    Connected,
    Error(String),
    Disconnected,
}

#[cfg(not(target_os = "macos"))]
struct TileTexture {
    pixel_x: u32,
    pixel_y: u32,
    width: u32,
    height: u32,
    image: Arc<RenderImage>,
}

struct CursorTexture {
    generation: u64,
    width: u32,
    height: u32,
    hotspot_x: u32,
    hotspot_y: u32,
    image: Arc<RenderImage>,
}

/// Active remote Mac screen session view.
pub struct ScreenView {
    config: ConnectionConfig,
    ssh_tunnel_cfg: Option<SshConnectConfig>,
    _ssh_tunnel: Option<SshTunnel>,
    session: Option<RfbSession>,
    _event_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    theme: Theme,
    state: ConnectionState,
    desktop_name: String,
    fb_width: u32,
    fb_height: u32,
    screens: Vec<RemoteScreen>,
    selected_display: Option<usize>,
    server_is_apple: bool,
    apple_889: bool,
    encrypted: bool,
    stats: SessionStats,
    scaling: ScalingMode,
    quality: QualityProfile,
    observe_only: bool,
    keyboard_capture: bool,
    curtain_active: bool,
    special_keys_open: bool,
    sync_clipboard: bool,
    windows_modifier_map: WindowsModifierMap,
    is_standalone_window: bool,

    // GPU presentation state:
    // - macOS: zero-copy double-buffered CVPixelBuffer (`window.paint_surface`)
    // - Windows/other: dirty-tile `RenderImage` cache explicitly released via `window.drop_image`
    #[cfg(target_os = "macos")]
    metal_surface: MetalSurface,
    #[cfg(target_os = "macos")]
    surface_dirty: bool,
    #[cfg(not(target_os = "macos"))]
    gpu_tiles: HashMap<(u32, u32), TileTexture>,
    gpu_cursor: Option<CursorTexture>,
    last_pulled_gen: u64,
    viewport_bounds: Bounds<Pixels>,
    viewport_scale: f32,

    // Pointer & modifier tracking
    mouse_buttons: u8,
    hover_pos: Option<Point<Pixels>>,
    last_pointer_sent: Instant,
    remote_modifiers: ModifierState,
    last_remote_clipboard: Option<String>,
}

impl EventEmitter<ScreenViewEvent> for ScreenView {}

impl Focusable for ScreenView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ScreenView {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        config: ConnectionConfig,
        ssh_tunnel_cfg: Option<SshConnectConfig>,
        scaling: ScalingMode,
        sync_clipboard: bool,
        windows_modifier_map: WindowsModifierMap,
        is_standalone_window: bool,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let initial_name = config.host.clone();
        let quality = config.quality;
        let observe_only = config.observe_only;

        // Release any held remote modifiers if this view loses focus.
        let _blur_sub = cx.on_blur(&focus_handle, window, |this, _window, _cx| {
            this.release_all_modifiers();
        });
        _blur_sub.detach();

        let mut view = Self {
            config,
            ssh_tunnel_cfg,
            _ssh_tunnel: None,
            session: None,
            _event_task: None,
            focus_handle,
            theme,
            state: ConnectionState::Connecting("Connecting…".to_string()),
            desktop_name: initial_name,
            fb_width: 0,
            fb_height: 0,
            screens: Vec::new(),
            selected_display: None,
            server_is_apple: false,
            apple_889: false,
            encrypted: false,
            stats: SessionStats::default(),
            scaling,
            quality,
            observe_only,
            keyboard_capture: false,
            curtain_active: false,
            special_keys_open: false,
            sync_clipboard,
            windows_modifier_map,
            is_standalone_window,
            #[cfg(target_os = "macos")]
            metal_surface: MetalSurface::new(),
            #[cfg(target_os = "macos")]
            surface_dirty: true,
            #[cfg(not(target_os = "macos"))]
            gpu_tiles: HashMap::new(),
            gpu_cursor: None,
            last_pulled_gen: u64::MAX,
            viewport_bounds: Bounds::default(),
            viewport_scale: 1.0,
            mouse_buttons: 0,
            hover_pos: None,
            last_pointer_sent: Instant::now() - Duration::from_secs(1),
            remote_modifiers: ModifierState::default(),
            last_remote_clipboard: None,
        };
        view.start_connection(cx);
        view
    }

    /// Extract a clone of the connection config + optional SSH tunnel config (for Pop Out).
    pub fn connection_config(&self) -> (ConnectionConfig, Option<SshConnectConfig>) {
        let mut cfg = self.config.clone();
        cfg.quality = self.quality;
        cfg.observe_only = self.observe_only;
        (cfg, self.ssh_tunnel_cfg.clone())
    }

    pub fn host_label(&self) -> String {
        if self.config.port == 5900 {
            self.config.host.clone()
        } else {
            format!("{}:{}", self.config.host, self.config.port)
        }
    }

    pub fn connection_state(&self) -> &ConnectionState {
        &self.state
    }

    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }

    pub fn toggle_scaling(&mut self, cx: &mut Context<Self>) {
        self.scaling = match self.scaling {
            ScalingMode::Fit => ScalingMode::Native,
            ScalingMode::Native => ScalingMode::Fit,
        };
        cx.notify();
    }

    pub fn toggle_keyboard_capture(&mut self, cx: &mut Context<Self>) {
        self.keyboard_capture = !self.keyboard_capture;
        if !self.keyboard_capture {
            self.release_all_modifiers();
        }
        cx.notify();
    }

    pub fn toggle_observe_only(&mut self, cx: &mut Context<Self>) {
        self.observe_only = !self.observe_only;
        if self.observe_only {
            self.release_all_modifiers();
        }
        if let Some(ref session) = self.session {
            session.set_observe_only(self.observe_only);
        }
        cx.notify();
    }

    pub fn cycle_quality(&mut self, cx: &mut Context<Self>) {
        self.quality = self.quality.next();
        if let Some(ref session) = self.session {
            session.set_quality(self.quality);
        }
        cx.notify();
    }

    pub fn cycle_display(&mut self, cx: &mut Context<Self>) {
        if self.screens.len() <= 1 {
            self.selected_display = None;
        } else {
            self.selected_display = match self.selected_display {
                None => Some(0),
                Some(i) if i + 1 < self.screens.len() => Some(i + 1),
                Some(_) => None,
            };
        }
        if self.apple_889
            && let Some(ref session) = self.session
        {
            let target_id = self
                .selected_display
                .and_then(|idx| self.screens.get(idx))
                .map(|s| s.id);
            session.select_display(target_id);
        }
        #[cfg(target_os = "macos")]
        {
            self.surface_dirty = true;
        }
        cx.notify();
    }

    pub fn toggle_curtain(&mut self, cx: &mut Context<Self>) {
        self.curtain_active = !self.curtain_active;
        if self.curtain_active {
            self.release_all_modifiers();
        }
        cx.notify();
    }

    fn active_source_rect(&self) -> (f32, f32, f32, f32) {
        // On Apple RFB 003.889, `SetDisplay` already crops the remote framebuffer server-side.
        if !self.apple_889
            && let Some(idx) = self.selected_display
            && let Some(sc) = self.screens.get(idx)
            && sc.width > 0
            && sc.height > 0
        {
            return (sc.x as f32, sc.y as f32, sc.width as f32, sc.height as f32);
        }
        (0.0, 0.0, self.fb_width.max(1) as f32, self.fb_height.max(1) as f32)
    }

    /// Release all cached GPU surface/tile and cursor textures.
    pub fn release_gpu_textures(&mut self, window: &mut Window) {
        #[cfg(target_os = "macos")]
        self.metal_surface.clear();
        #[cfg(not(target_os = "macos"))]
        for (_, tile) in self.gpu_tiles.drain() {
            let _ = window.drop_image(tile.image);
        }
        if let Some(cursor) = self.gpu_cursor.take() {
            let _ = window.drop_image(cursor.image);
        }
    }

    /// Force a full GPU refresh (useful after switching back to this tab).
    pub fn mark_all_dirty(&mut self) {
        #[cfg(target_os = "macos")]
        {
            self.surface_dirty = true;
        }
        if let Some(ref session) = self.session {
            session.mark_all_dirty();
        }
    }

    /// Disconnect the active RFB session and any encrypted SSH tunnel cleanly.
    pub fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.release_all_modifiers();
        if let Some(session) = self.session.take() {
            session.disconnect();
        }
        self._ssh_tunnel = None;
        self._event_task = None;
        self.state = ConnectionState::Disconnected;
        cx.notify();
    }

    /// Reconnect using the stored connection config.
    pub fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.disconnect(cx);
        self.state = ConnectionState::Connecting(format!("Reconnecting to {}…", self.config.host));
        self.start_connection(cx);
        cx.notify();
    }

    fn start_connection(&mut self, cx: &mut Context<Self>) {
        let mut cfg = self.config.clone();
        cfg.quality = self.quality;
        cfg.observe_only = self.observe_only;

        if let Some(ssh_cfg) = self.ssh_tunnel_cfg.clone() {
            self.state = ConnectionState::Connecting(format!(
                "Opening encrypted SSH tunnel via {}…",
                ssh_cfg.host
            ));
            let target_host = if ssh_cfg.host.eq_ignore_ascii_case(&cfg.host) {
                "127.0.0.1".to_string()
            } else {
                cfg.host.clone()
            };
            let target_port = cfg.port;
            let (tx, rx) = tokio::sync::oneshot::channel();
            net_runtime().spawn(async move {
                let res = SshTunnel::start(ssh_cfg, target_host, target_port).await;
                let _ = tx.send(res);
            });
            let task = cx.spawn(async move |weak, cx| {
                let Ok(tunnel_res) = rx.await else {
                    return;
                };
                cx.update(|cx| {
                    let Some(entity) = weak.upgrade() else {
                        return;
                    };
                    entity.update(cx, |this, cx| match tunnel_res {
                        Ok(tunnel) => {
                            let mut tunneled_cfg = cfg.clone();
                            tunneled_cfg.host = "127.0.0.1".to_string();
                            tunneled_cfg.port = tunnel.local_port();
                            this._ssh_tunnel = Some(tunnel);
                            this.start_rfb_direct(tunneled_cfg, cx);
                        }
                        Err(err) => {
                            this.state = ConnectionState::Error(err.to_string());
                            cx.notify();
                        }
                    });
                });
            });
            self._event_task = Some(task);
        } else {
            self.start_rfb_direct(cfg, cx);
        }
    }

    fn start_rfb_direct(&mut self, cfg: ConnectionConfig, cx: &mut Context<Self>) {
        self.last_pulled_gen = u64::MAX;
        let (session, mut event_rx) = RfbSession::connect(cfg);
        self.session = Some(session);

        let task = cx.spawn(async move |weak, cx| {
            while let Some(ev) = event_rx.recv().await {
                let keep_going = cx.update(|cx| {
                    let Some(entity) = weak.upgrade() else {
                        return false;
                    };
                    entity.update(cx, |this, cx| {
                        this.handle_rfb_event(ev, cx);
                    });
                    true
                });
                if !keep_going {
                    break;
                }
            }
        });
        self._event_task = Some(task);
    }

    fn handle_rfb_event(&mut self, ev: RfbEvent, cx: &mut Context<Self>) {
        match ev {
            RfbEvent::Status(msg) => {
                self.state = ConnectionState::Connecting(msg);
                cx.notify();
            }
            RfbEvent::Connected {
                desktop_name,
                width,
                height,
                server_is_apple,
                apple_889,
                encrypted,
            } => {
                self.state = ConnectionState::Connected;
                if !desktop_name.trim().is_empty() {
                    self.desktop_name = desktop_name.clone();
                    cx.emit(ScreenViewEvent::TitleChanged(desktop_name));
                }
                self.fb_width = width;
                self.fb_height = height;
                self.server_is_apple = server_is_apple;
                self.apple_889 = apple_889;
                self.encrypted = encrypted;
                #[cfg(target_os = "macos")]
                {
                    self.surface_dirty = true;
                }
                cx.notify();
            }
            RfbEvent::DesktopResized { width, height } => {
                self.fb_width = width;
                self.fb_height = height;
                #[cfg(target_os = "macos")]
                {
                    self.surface_dirty = true;
                }
                cx.notify();
            }
            RfbEvent::ScreensChanged(screens) => {
                self.screens = screens;
                if let Some(idx) = self.selected_display
                    && idx >= self.screens.len()
                {
                    self.selected_display = None;
                }
                cx.notify();
            }
            RfbEvent::FrameUpdated => {
                cx.notify();
            }
            RfbEvent::ClipboardText(text) => {
                if self.sync_clipboard && self.last_remote_clipboard.as_deref() != Some(&text) {
                    self.last_remote_clipboard = Some(text.clone());
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            RfbEvent::Bell => {}
            RfbEvent::Stats(stats) => {
                self.stats = stats;
                cx.notify();
            }
            RfbEvent::Error(err) => {
                self.state = ConnectionState::Error(err);
                self.session = None;
                cx.notify();
            }
            RfbEvent::Disconnected => {
                if !matches!(self.state, ConnectionState::Error(_)) {
                    self.state = ConnectionState::Disconnected;
                }
                self.session = None;
                cx.notify();
            }
        }
    }

    fn sync_local_clipboard_to_remote(&mut self, cx: &mut App) {
        if let Some(ref session) = self.session
            && let Some(item) = cx.read_from_clipboard()
            && let Some(text) = item.text()
        {
            self.last_remote_clipboard = Some(text.clone());
            session.send_clipboard(text);
        }
    }

    fn map_window_point_to_remote(&self, pos: Point<Pixels>) -> Option<(u16, u16)> {
        if self.fb_width == 0 || self.fb_height == 0 {
            return None;
        }
        let vb = self.viewport_bounds;
        let vw = f32::from(vb.size.width);
        let vh = f32::from(vb.size.height);
        if vw <= 1.0 || vh <= 1.0 {
            return None;
        }
        let rel_x = ((f32::from(pos.x) - f32::from(vb.origin.x)) / vw).clamp(0.0, 1.0);
        let rel_y = ((f32::from(pos.y) - f32::from(vb.origin.y)) / vh).clamp(0.0, 1.0);
        let (sx, sy, sw, sh) = self.active_source_rect();
        let rx = (sx + rel_x * (sw - 1.0).max(0.0))
            .clamp(0.0, self.fb_width.saturating_sub(1) as f32)
            .round() as u16;
        let ry = (sy + rel_y * (sh - 1.0).max(0.0))
            .clamp(0.0, self.fb_height.saturating_sub(1) as f32)
            .round() as u16;
        Some((rx, ry))
    }

    fn sync_modifiers(&mut self, raw: gpui::Modifiers) {
        let local = ModifierState {
            shift: raw.shift,
            control: raw.control,
            alt: raw.alt,
            super_key: raw.platform,
        };
        let mapped = local.map_for_remote_mac(
            cfg!(target_os = "windows"),
            self.windows_modifier_map == WindowsModifierMap::CtrlToCommand,
        );
        if let Some(ref session) = self.session {
            for (ks, down) in ModifierState::diff_events(self.remote_modifiers, mapped) {
                session.send_key(ks, down);
            }
        }
        self.remote_modifiers = mapped;
    }

    fn release_all_modifiers(&mut self) {
        if let Some(ref session) = self.session {
            for (ks, down) in
                ModifierState::diff_events(self.remote_modifiers, ModifierState::default())
            {
                session.send_key(ks, down);
            }
        }
        self.remote_modifiers = ModifierState::default();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hover_pos = Some(event.position);
        // Coalesce pointer-move packets to ~60Hz (16ms) so 120Hz trackpads never flood screensharingd.
        let now = Instant::now();
        let should_send = now.duration_since(self.last_pointer_sent) >= Duration::from_millis(16);
        if !self.observe_only
            && should_send
            && let Some((rx, ry)) = self.map_window_point_to_remote(event.position)
            && let Some(ref session) = self.session
        {
            self.last_pointer_sent = now;
            session.send_pointer(rx, ry, self.mouse_buttons);
        }
        if self.gpu_cursor.is_some() && should_send {
            cx.notify();
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        if self.observe_only {
            return;
        }
        let bit = mouse_button_bit(event.button);
        self.mouse_buttons |= bit;
        if let Some((rx, ry)) = self.map_window_point_to_remote(event.position)
            && let Some(ref session) = self.session
        {
            session.send_pointer(rx, ry, self.mouse_buttons);
        }
    }

    fn on_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if self.observe_only {
            return;
        }
        let bit = mouse_button_bit(event.button);
        self.mouse_buttons &= !bit;
        if let Some((rx, ry)) = self.map_window_point_to_remote(event.position)
            && let Some(ref session) = self.session
        {
            session.send_pointer(rx, ry, self.mouse_buttons);
        }
    }

    fn on_scroll(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if self.observe_only {
            return;
        }
        let Some((rx, ry)) = self.map_window_point_to_remote(event.position) else {
            return;
        };
        let Some(ref session) = self.session else {
            return;
        };
        let (dx_pts, dy_pts, continuous) = match event.delta {
            ScrollDelta::Pixels(p) => (
                f32::from(p.x).round() as i32,
                f32::from(p.y).round() as i32,
                true,
            ),
            ScrollDelta::Lines(l) => (
                (l.x * 24.0).round() as i32,
                (l.y * 24.0).round() as i32,
                false,
            ),
        };
        if dx_pts != 0 || dy_pts != 0 {
            session.send_scroll(dx_pts, dy_pts, rx, ry, continuous);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.observe_only || self.session.is_none() {
            return;
        }
        let mods = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();

        // `Ctrl+Alt+G` always toggles keyboard capture rather than being swallowed.
        if mods.control && mods.alt && !mods.platform && key == "g" {
            self.toggle_keyboard_capture(cx);
            cx.stop_propagation();
            return;
        }

        // Unless Keyboard Capture is enabled, let local app shortcuts (Cmd+W, Cmd+T, Cmd+K, Cmd+Q, Cmd+0) bubble.
        if !self.keyboard_capture && is_local_app_shortcut(mods, key) {
            return;
        }

        // Sync local clipboard right before forwarding a Paste chord (`Cmd+V` / Windows `Ctrl+V`).
        let is_paste = if cfg!(target_os = "windows")
            && self.windows_modifier_map == WindowsModifierMap::CtrlToCommand
        {
            mods.control && key == "v"
        } else {
            mods.platform && key == "v"
        };
        if self.sync_clipboard && is_paste {
            self.sync_local_clipboard_to_remote(cx);
        }

        self.sync_modifiers(mods);
        if let Some(ks) = gpui_key_to_keysym(key, event.keystroke.key_char.as_deref())
            && let Some(ref session) = self.session
        {
            session.send_key(ks, true);
        }
        cx.stop_propagation();
    }

    fn on_key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.observe_only || self.session.is_none() {
            return;
        }
        let mods = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        self.sync_modifiers(mods);
        if let Some(ks) = gpui_key_to_keysym(key, event.keystroke.key_char.as_deref())
            && let Some(ref session) = self.session
        {
            session.send_key(ks, false);
        }
        cx.stop_propagation();
    }

    fn on_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if self.observe_only || self.session.is_none() {
            return;
        }
        self.sync_modifiers(event.modifiers);
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let (dot_color, status_text) = match &self.state {
            ConnectionState::Connected => (
                theme.status_connected,
                format!(
                    "{}×{} · {} fps · {} ms · {}",
                    self.fb_width,
                    self.fb_height,
                    self.stats.fps,
                    self.stats.frame_ms,
                    self.stats.encoding
                ),
            ),
            ConnectionState::Connecting(msg) => (theme.status_connecting, msg.clone()),
            ConnectionState::Error(_) => (theme.status_error, "Error".to_string()),
            ConnectionState::Disconnected => (theme.text_muted, "Disconnected".to_string()),
        };

        let scaling_label = match self.scaling {
            ScalingMode::Fit => "Fit",
            ScalingMode::Native => "1:1",
        };
        let observe_label = if self.observe_only {
            "Observe"
        } else {
            "Control"
        };
        let capture_label = if self.keyboard_capture {
            "Captured"
        } else {
            "Capture"
        };

        div()
            .w_full()
            .h(px(36.0))
            .px(px(10.0))
            .bg(theme.chrome_bg)
            .border_b_1()
            .border_color(theme.border_subtle)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .overflow_hidden()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .w(px(7.0))
                            .h(px(7.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(dot_color),
                    )
                    .child(
                        div()
                            .max_w(px(210.0))
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(theme.text_primary)
                            .child(SharedString::from(self.desktop_name.clone())),
                    )
                    .when(self.ssh_tunnel_cfg.is_some(), |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(theme.accent_soft)
                                .text_size(px(10.0))
                                .text_color(theme.accent)
                                .child("SSH"),
                        )
                    })
                    .when(self.apple_889, |el| {
                        el.child(
                            div()
                                .flex_shrink_0()
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(theme.accent_soft)
                                .text_size(px(10.0))
                                .text_color(theme.accent)
                                .child(if self.encrypted { "ARD · Enc" } else { "ARD" }),
                        )
                    })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child(SharedString::from(status_text)),
                    ),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .child(toolbar_pill(
                        "toggle-observe",
                        observe_label,
                        self.observe_only,
                        theme,
                        cx.listener(|this, _, _, cx| this.toggle_observe_only(cx)),
                    ))
                    .child(toolbar_pill(
                        "toggle-scaling",
                        scaling_label,
                        self.scaling == ScalingMode::Native,
                        theme,
                        cx.listener(|this, _, _, cx| this.toggle_scaling(cx)),
                    ))
                    .child(toolbar_pill(
                        "cycle-quality",
                        self.quality.label(),
                        false,
                        theme,
                        cx.listener(|this, _, _, cx| this.cycle_quality(cx)),
                    ))
                    .child(toolbar_pill(
                        "toggle-capture",
                        capture_label,
                        self.keyboard_capture,
                        theme,
                        cx.listener(|this, _, _, cx| this.toggle_keyboard_capture(cx)),
                    ))
                    .when(self.screens.len() > 1, |el| {
                        let disp_label: &'static str = match self.selected_display {
                            None => "All Displays",
                            Some(0) => "Display 1",
                            Some(1) => "Display 2",
                            Some(2) => "Display 3",
                            Some(_) => "Display N",
                        };
                        el.child(toolbar_pill(
                            "cycle-display",
                            disp_label,
                            self.selected_display.is_some(),
                            theme,
                            cx.listener(|this, _, _, cx| this.cycle_display(cx)),
                        ))
                    })
                    .child(toolbar_pill(
                        "toggle-keys-bar",
                        "Actions",
                        self.special_keys_open,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            this.special_keys_open = !this.special_keys_open;
                            cx.notify();
                        }),
                    ))
                    .child(toolbar_pill(
                        "open-files",
                        "Files",
                        false,
                        theme,
                        cx.listener(|this, _, _, cx| {
                            let ssh = this.ssh_tunnel_cfg.clone().unwrap_or_else(|| {
                                SshConnectConfig::new(
                                    this.config.host.clone(),
                                    22,
                                    this.config
                                        .username
                                        .clone()
                                        .unwrap_or_else(|| "root".to_string()),
                                    this.config.password.clone(),
                                )
                            });
                            cx.emit(ScreenViewEvent::OpenFileTransfer {
                                host_label: this.desktop_name.clone(),
                                ssh,
                            });
                        }),
                    ))
                    .when(!self.is_standalone_window, |el| {
                        el.child(toolbar_pill(
                            "pop-out-win",
                            "Pop Out",
                            false,
                            theme,
                            cx.listener(|_, _, _, cx| {
                                cx.emit(ScreenViewEvent::PopOutRequested);
                            }),
                        ))
                    }),
            )
    }

    fn render_status_overlay(&self, cx: &mut Context<Self>) -> Option<impl IntoElement + use<>> {
        let theme = &self.theme;
        match &self.state {
            ConnectionState::Connected => None,
            ConnectionState::Connecting(msg) => Some(
                div()
                    .absolute()
                    .inset_0()
                    .bg(theme.overlay_backdrop)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(360.0))
                            .p(px(24.0))
                            .rounded(px(12.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .text_color(theme.text_primary)
                                    .child(SharedString::from(self.host_label())),
                            )
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(msg.clone())),
                            ),
                    ),
            ),
            ConnectionState::Error(err) => Some(
                div()
                    .absolute()
                    .inset_0()
                    .bg(theme.overlay_backdrop)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(420.0))
                            .p(px(24.0))
                            .rounded(px(12.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.status_error)
                            .flex()
                            .flex_col()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .text_color(theme.text_primary)
                                    .child(SharedString::from(format!(
                                        "Could not connect to {}",
                                        self.host_label()
                                    ))),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(err.clone())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("reconnect-btn")
                                            .px(px(12.0))
                                            .py(px(6.0))
                                            .rounded(px(6.0))
                                            .bg(theme.accent)
                                            .text_color(theme.accent_fg)
                                            .text_size(px(12.0))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.reconnect(cx);
                                            }))
                                            .child("Reconnect"),
                                    )
                                    .child(
                                        div()
                                            .id("close-err-btn")
                                            .px(px(12.0))
                                            .py(px(6.0))
                                            .rounded(px(6.0))
                                            .bg(theme.tab_hover_bg)
                                            .text_color(theme.text_primary)
                                            .text_size(px(12.0))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(ScreenViewEvent::CloseRequested);
                                            }))
                                            .child("Close"),
                                    ),
                            ),
                    ),
            ),
            ConnectionState::Disconnected => Some(
                div()
                    .absolute()
                    .inset_0()
                    .bg(theme.overlay_backdrop)
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .w(px(360.0))
                            .p(px(24.0))
                            .rounded(px(12.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .flex_col()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .text_color(theme.text_primary)
                                    .child("Session Disconnected"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(self.host_label())),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("reconnect-disc-btn")
                                            .px(px(12.0))
                                            .py(px(6.0))
                                            .rounded(px(6.0))
                                            .bg(theme.accent)
                                            .text_color(theme.accent_fg)
                                            .text_size(px(12.0))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.reconnect(cx);
                                            }))
                                            .child("Reconnect"),
                                    )
                                    .child(
                                        div()
                                            .id("close-disc-btn")
                                            .px(px(12.0))
                                            .py(px(6.0))
                                            .rounded(px(6.0))
                                            .bg(theme.tab_hover_bg)
                                            .text_color(theme.text_primary)
                                            .text_size(px(12.0))
                                            .cursor_pointer()
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(ScreenViewEvent::CloseRequested);
                                            }))
                                            .child("Close"),
                                    ),
                            ),
                    ),
            ),
        }
    }
}

impl Render for ScreenView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity().clone();
        let overlay = self.render_status_overlay(cx);

        div()
            .id("screen-view-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(self.theme.canvas_bg)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_key_up(cx.listener(Self::on_key_up))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
            .child(self.render_toolbar(cx))
            .when(self.special_keys_open, |el| {
                let theme = &self.theme;
                el.child(
                    div()
                        .w_full()
                        .h(px(32.0))
                        .px(px(12.0))
                        .bg(theme.card_bg)
                        .border_b_1()
                        .border_color(theme.border_subtle)
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            div()
                                .text_size(px(10.0))
                                .text_color(theme.text_muted)
                                .child("SEND MAC CHORD:"),
                        )
                        .child(chord_btn(
                            "sk-spotlight",
                            "⌘ Space",
                            &[x11::SUPER_L, 0x20],
                            theme,
                            cx,
                        ))
                        .child(chord_btn(
                            "sk-apptab",
                            "⌘ Tab",
                            &[x11::SUPER_L, x11::TAB],
                            theme,
                            cx,
                        ))
                        .child(chord_btn(
                            "sk-forcequit",
                            "⌘ ⌥ Esc",
                            &[x11::SUPER_L, x11::ALT_L, x11::ESCAPE],
                            theme,
                            cx,
                        ))
                        .child(chord_btn(
                            "sk-mission",
                            "⌃ ↑ Mission Ctrl",
                            &[x11::CONTROL_L, x11::UP],
                            theme,
                            cx,
                        ))
                        .child(chord_btn(
                            "sk-shot",
                            "⌘ ⇧ 4",
                            &[x11::SUPER_L, x11::SHIFT_L, b'4' as u32],
                            theme,
                            cx,
                        ))
                        .child(chord_btn(
                            "sk-lock",
                            "⌃ ⌘ Q Lock",
                            &[x11::CONTROL_L, x11::SUPER_L, b'q' as u32],
                            theme,
                            cx,
                        ))
                        .child(chord_btn(
                            "sk-quitapp",
                            "⌘ Q",
                            &[x11::SUPER_L, b'q' as u32],
                            theme,
                            cx,
                        ))
                        .child(chord_btn(
                            "sk-closewin",
                            "⌘ W",
                            &[x11::SUPER_L, b'w' as u32],
                            theme,
                            cx,
                        ))
                        .child(div().flex_1())
                        .child(toolbar_pill(
                            "sk-curtain",
                            if self.curtain_active {
                                "Curtain On"
                            } else {
                                "Curtain"
                            },
                            self.curtain_active,
                            theme,
                            cx.listener(|this, _, _, cx| this.toggle_curtain(cx)),
                        ))
                        .child(toolbar_pill(
                            "sk-clip",
                            "Paste Clip",
                            false,
                            theme,
                            cx.listener(|this, _, _, cx| this.sync_local_clipboard_to_remote(cx)),
                        ))
                        .child(toolbar_pill(
                            "sk-refresh",
                            "Refresh",
                            false,
                            theme,
                            cx.listener(|this, _, _, _| {
                                if let Some(ref s) = this.session {
                                    s.request_full_refresh();
                                }
                            }),
                        )),
                )
            })
            .child(
                div()
                    .id("screen-canvas-host")
                    .relative()
                    .flex_1()
                    .w_full()
                    .overflow_hidden()
                    .on_mouse_move(cx.listener(Self::on_mouse_move))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Right, cx.listener(Self::on_mouse_down))
                    .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_mouse_down))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
                    .on_mouse_up(MouseButton::Right, cx.listener(Self::on_mouse_up))
                    .on_mouse_up(MouseButton::Middle, cx.listener(Self::on_mouse_up))
                    .on_scroll(cx.listener(Self::on_scroll))
                    .child(ScreenCanvasElement { view: entity })
                    .when(self.curtain_active, |el| {
                        let theme = &self.theme;
                        el.child(
                            div()
                                .id("curtain-overlay")
                                .absolute()
                                .inset_0()
                                .bg(theme.canvas_bg)
                                .flex()
                                .flex_col()
                                .items_center()
                                .justify_center()
                                .gap(px(10.0))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_curtain(cx)))
                                .child(
                                    div()
                                        .text_size(px(16.0))
                                        .text_color(theme.text_primary)
                                        .child("Privacy Curtain Active"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.text_muted)
                                        .child("Session stays connected. Click anywhere to reveal the remote Mac screen."),
                                ),
                        )
                    })
                    .children(overlay),
            )
    }
}

fn chord_btn(
    id: &'static str,
    label: &'static str,
    chord: &'static [u32],
    theme: &Theme,
    cx: &mut Context<ScreenView>,
) -> impl IntoElement {
    div()
        .id(id)
        .px(px(8.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .bg(theme.tab_hover_bg)
        .border_1()
        .border_color(theme.border_subtle)
        .text_size(px(10.0))
        .text_color(theme.text_secondary)
        .cursor_pointer()
        .hover(|s| s.bg(theme.card_hover_bg).text_color(theme.text_primary))
        .on_click(cx.listener(move |this, _, _, _| {
            if let Some(ref s) = this.session {
                s.send_key_chord(chord);
            }
        }))
        .child(label)
}

fn toolbar_pill<F>(
    id: &'static str,
    label: &'static str,
    active: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    let bg = if active {
        theme.accent_soft
    } else {
        theme.tab_hover_bg
    };
    let fg = if active {
        theme.accent
    } else {
        theme.text_secondary
    };
    let border = if active {
        theme.accent
    } else {
        theme.border_subtle
    };

    div()
        .id(id)
        .px(px(8.0))
        .py(px(3.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(11.0))
        .text_color(fg)
        .cursor_pointer()
        .hover(|s| s.bg(theme.card_hover_bg).text_color(theme.text_primary))
        .on_click(on_click)
        .child(label)
}

fn mouse_button_bit(btn: MouseButton) -> u8 {
    match btn {
        MouseButton::Left => 1 << 0,
        MouseButton::Middle => 1 << 1,
        MouseButton::Right => 1 << 2,
        _ => 0,
    }
}

fn is_local_app_shortcut(mods: gpui::Modifiers, key: &str) -> bool {
    if cfg!(target_os = "macos") {
        mods.platform && matches!(key, "k" | "t" | "n" | "w" | "q" | "0" | "[" | "]")
    } else {
        mods.control && mods.shift && matches!(key, "t" | "n" | "w" | "p" | "o")
    }
}

/// Custom GPUI `Element` rendering the remote desktop framebuffer and cursor sprite.
/// - macOS: single zero-copy Metal `CVPixelBuffer` (`window.paint_surface`)
/// - Windows/other: incremental 256x256 dirty-tile `RenderImage` quads
struct ScreenCanvasElement {
    view: Entity<ScreenView>,
}

struct ScreenCanvasPrepaint {
    viewport: Bounds<Pixels>,
    #[cfg(target_os = "macos")]
    surface: Option<CFRetained<CVPixelBuffer>>,
    #[cfg(not(target_os = "macos"))]
    tiles: Vec<(Bounds<Pixels>, Arc<RenderImage>)>,
    cursor: Option<(Bounds<Pixels>, Arc<RenderImage>)>,
    bg_color: gpui::Hsla,
}

impl Element for ScreenCanvasElement {
    type RequestLayoutState = ();
    type PrepaintState = ScreenCanvasPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.0).into();
        style.size.height = relative(1.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.view.update(cx, |view, _cx| {
            // Pull updated framebuffer data ONLY when the RFB generation counter actually advanced.
            #[cfg(target_os = "macos")]
            {
                if let Some(ref session) = view.session {
                    let cur_gen = session.generation();
                    if cur_gen != view.last_pulled_gen || view.surface_dirty {
                        view.last_pulled_gen = cur_gen;
                        view.surface_dirty = false;
                        let (fw, fh) = session.dimensions();
                        if fw > 1 && fh > 1 {
                            view.fb_width = fw;
                            view.fb_height = fh;
                            let (sx, sy, sw, sh) = view.active_source_rect();
                            let (_w, _h, cursor_opt) = view.metal_surface.update_from_session(
                                session,
                                sx as u32,
                                sy as u32,
                                sw as u32,
                                sh as u32,
                            );
                            if let Some(cur) = cursor_opt {
                                upload_cursor_if_changed(view, cur, window);
                            }
                        }
                    }
                }
            }

            #[cfg(not(target_os = "macos"))]
            {
                if let Some(ref session) = view.session {
                    let cur_gen = session.generation();
                    if cur_gen != view.last_pulled_gen {
                        view.last_pulled_gen = cur_gen;
                        let delta = session.pull_delta();
                        if delta.resized {
                            for (_, old) in view.gpu_tiles.drain() {
                                let _ = window.drop_image(old.image);
                            }
                            view.fb_width = delta.fb_width;
                            view.fb_height = delta.fb_height;
                        }

                        for tile in delta.dirty_tiles {
                            if let Some(buf) =
                                image::RgbaImage::from_raw(tile.width, tile.height, tile.bgra)
                            {
                                let img =
                                    Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                                if let Some(old) = view.gpu_tiles.insert(
                                    (tile.tile_x, tile.tile_y),
                                    TileTexture {
                                        pixel_x: tile.pixel_x,
                                        pixel_y: tile.pixel_y,
                                        width: tile.width,
                                        height: tile.height,
                                        image: img,
                                    },
                                ) {
                                    let _ = window.drop_image(old.image);
                                }
                            }
                        }

                        if let Some(cur) = delta.cursor {
                            upload_cursor_if_changed(view, cur, window);
                        }
                    }
                }
            }

            let (_src_x, _src_y, src_w, src_h) = view.active_source_rect();
            let avail_w = f32::from(bounds.size.width).max(1.0);
            let avail_h = f32::from(bounds.size.height).max(1.0);

            let scale = match view.scaling {
                ScalingMode::Fit => (avail_w / src_w).min(avail_h / src_h),
                ScalingMode::Native => 1.0 / window.scale_factor().max(1.0),
            };

            let draw_w = src_w * scale;
            let draw_h = src_h * scale;
            let origin_x = f32::from(bounds.origin.x) + ((avail_w - draw_w) * 0.5).max(0.0);
            let origin_y = f32::from(bounds.origin.y) + ((avail_h - draw_h) * 0.5).max(0.0);
            let viewport =
                Bounds::new(point(px(origin_x), px(origin_y)), size(px(draw_w), px(draw_h)));

            view.viewport_bounds = viewport;
            view.viewport_scale = scale;

            #[cfg(not(target_os = "macos"))]
            let tiles = {
                let mut tiles = Vec::with_capacity(view.gpu_tiles.len());
                for tile in view.gpu_tiles.values() {
                    let tx = origin_x + ((tile.pixel_x as f32) - _src_x) * scale;
                    let ty = origin_y + ((tile.pixel_y as f32) - _src_y) * scale;
                    let tw = (tile.width as f32) * scale + 0.5;
                    let th = (tile.height as f32) * scale + 0.5;
                    tiles.push((
                        Bounds::new(point(px(tx), px(ty)), size(px(tw), px(th))),
                        Arc::clone(&tile.image),
                    ));
                }
                tiles
            };

            let cursor = view.hover_pos.and_then(|pos| {
                let cur = view.gpu_cursor.as_ref()?;
                if !viewport.contains(&pos) {
                    return None;
                }
                let cx_px = f32::from(pos.x) - (cur.hotspot_x as f32) * scale;
                let cy_px = f32::from(pos.y) - (cur.hotspot_y as f32) * scale;
                let cw = (cur.width as f32) * scale;
                let ch = (cur.height as f32) * scale;
                Some((
                    Bounds::new(point(px(cx_px), px(cy_px)), size(px(cw), px(ch))),
                    Arc::clone(&cur.image),
                ))
            });

            ScreenCanvasPrepaint {
                viewport,
                #[cfg(target_os = "macos")]
                surface: view.metal_surface.current(),
                #[cfg(not(target_os = "macos"))]
                tiles,
                cursor,
                bg_color: view.theme.canvas_bg,
            }
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        window.paint_quad(fill(bounds, prepaint.bg_color));

        #[cfg(target_os = "macos")]
        if let Some(ref surface) = prepaint.surface {
            window.paint_surface(prepaint.viewport, surface.clone());
        }

        let clip = prepaint.viewport.intersect(&bounds);
        #[cfg(not(target_os = "macos"))]
        for (tile_bounds, img) in &prepaint.tiles {
            let _ = window.paint_image(
                clip,
                *tile_bounds,
                Corners::default(),
                Arc::clone(img),
                0,
                false,
            );
        }

        if let Some((cursor_bounds, ref cur_img)) = prepaint.cursor {
            let _ = window.paint_image(
                clip,
                cursor_bounds,
                Corners::default(),
                Arc::clone(cur_img),
                0,
                false,
            );
        }
    }
}

fn upload_cursor_if_changed(
    view: &mut ScreenView,
    cur: blick_rfb::RemoteCursor,
    window: &mut Window,
) {
    let needs_upload = view
        .gpu_cursor
        .as_ref()
        .is_none_or(|c| c.generation != cur.generation);
    if !needs_upload {
        return;
    }
    if let Some(old) = view.gpu_cursor.take() {
        let _ = window.drop_image(old.image);
    }
    if let Some(buf) = image::RgbaImage::from_raw(cur.width, cur.height, (*cur.bgra).clone()) {
        let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
        view.gpu_cursor = Some(CursorTexture {
            generation: cur.generation,
            width: cur.width,
            height: cur.height,
            hotspot_x: cur.hotspot_x,
            hotspot_y: cur.hotspot_y,
            image: img,
        });
    }
}
