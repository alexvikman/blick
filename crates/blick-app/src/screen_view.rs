//! Interactive remote Mac screen view with zero-copy Metal `CVPixelBuffer` presentation
//! on macOS, dirty-tile GPU rendering on Windows, and full Apple `RFB 003.889` input forwarding.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use blick_net::{SshConnectConfig, SshTunnel, net_runtime};
use blick_rfb::{
    ClipboardImageFormat, ConnectionConfig, FileTransferDirection, MediaCodec, ModifierState,
    QualityProfile, RemoteScreen, RfbEvent, RfbSession, SessionStats,
    apple_proto::{compute_virtual_display_mode, gesture_phase, scroll_phase},
    gpui_key_to_keysym_for_mode, gpui_key_to_mac_keycode,
};
use blick_vault::{ScalingMode, WindowsModifierMap};
#[cfg(not(target_os = "macos"))]
use gpui::{Corners, RenderImage};
use gpui::{
    App, Bounds, ClipboardEntry, ClipboardItem, Context, CursorStyle, DragMoveEvent, Element,
    ElementId, Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable, GlobalElementId,
    Hitbox, HitboxBehavior, Image, ImageFormat, KeyDownEvent, KeyUpEvent, LayoutId,
    ModifiersChangedEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PinchEvent,
    Pixels, Point, ScrollDelta, ScrollEvent, SharedString, Style, Task, TouchPhase, Window, div,
    fill, point, prelude::*, px, relative, size,
};
#[cfg(target_os = "macos")]
use objc2_core_foundation::CFRetained;
#[cfg(target_os = "macos")]
use objc2_core_video::CVPixelBuffer;

#[cfg(target_os = "macos")]
use crate::macos_edr_layer::{MacEdrLayer, window_supports_edr};
#[cfg(target_os = "macos")]
use crate::macos_surface::MetalSurface;
#[cfg(target_os = "macos")]
use crate::macos_video_decoder::{is_hdr_p010, is_sdr_nv12_full_range};
use crate::media_worker::{MediaDecodeWorker, MediaWorkerEvent};
use crate::text_input::TextField;
use crate::theme::Theme;

#[path = "screen_drawer.rs"]
mod drawer;
pub use drawer::open_logs_folder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawerTab {
    Controls,
    Diagnostics,
}

/// Events emitted by [`ScreenView`] up to its owning [`Workspace`].
#[derive(Debug, Clone)]
pub enum ScreenViewEvent {
    TitleChanged(String),
    ToolbarStateChanged,
    ScalingChanged(ScalingMode),
    OpenFileTransfer {
        host_label: String,
        ssh: SshConnectConfig,
    },
    /// Emitted when an RSA-SRP (`Type 33`) host public key is observed on first connect (TOFU)
    /// or explicitly accepted by the user after a key-change warning.
    HostKeyObserved {
        fingerprint: String,
        replace_existing: bool,
    },
    PopOutRequested,
    CloseRequested,
}

/// High-level connection lifecycle state shown in tabs and status overlays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting(String),
    Connected,
    HostKeyMismatch {
        expected: String,
        actual: String,
    },
    Error(String),
    Disconnected,
}

#[cfg(not(target_os = "macos"))]
struct TileTexture {
    pixel_x: u32,
    pixel_y: u32,
    width: u32,
    height: u32,
    border: u32,
    image: Arc<RenderImage>,
}

/// Active or recently completed native RFB (`0x22`) file transfer tracked by [`ScreenView`].
#[derive(Debug, Clone)]
pub struct FileTransferRecord {
    pub id: u32,
    pub direction: FileTransferDirection,
    pub name: String,
    pub remote_dest: Option<String>,
    pub local_path: Option<PathBuf>,
    pub bytes_done: u64,
    pub total_bytes: u64,
    pub percent: f64,
    pub finished: bool,
    pub error: Option<String>,
    pub dismissed_toast: bool,
}

/// Snapshot of active session metadata rendered in the workspace's single top titlebar.
#[derive(Debug, Clone)]
pub struct SessionToolbarSnapshot {
    pub high_performance_active: bool,
    pub audio_muted: bool,
    pub session_menu_open: bool,
    pub profiler_recording: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipboardFingerprint {
    Text(u64),
    Image(u64),
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn gpui_image_format_to_rfb(fmt: ImageFormat) -> Option<ClipboardImageFormat> {
    match fmt {
        ImageFormat::Png => Some(ClipboardImageFormat::Png),
        ImageFormat::Jpeg => Some(ClipboardImageFormat::Jpeg),
        ImageFormat::Tiff => Some(ClipboardImageFormat::Tiff),
        ImageFormat::Bmp => Some(ClipboardImageFormat::Bmp),
        ImageFormat::Gif => Some(ClipboardImageFormat::Gif),
        ImageFormat::Webp => Some(ClipboardImageFormat::Webp),
        _ => None,
    }
}

fn short_keyboard_source_label(source_id: &str) -> String {
    source_id
        .rsplit('.')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(source_id)
        .replace('-', " ")
}

/// In-progress window-aware local -> remote OS file drag backed by Apple `0x20` (`DropEvent`).
struct ActiveLocalDrag {
    drag_id: u32,
    last_remote_pos: (u16, u16),
    last_move_sent: Instant,
}

/// Result of submitting a local pointer move to [`PointerCoalescer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerAction {
    /// Send `(rx, ry, buttons)` over RFB immediately.
    SendNow(u16, u16, u8),
    /// Inside the throttle window: schedule a trailing flush after `Duration`.
    ScheduleFlush(Duration),
    /// Duplicate coordinate or suppressed; nothing to send.
    Noop,
}

/// Pure, testable leading + trailing-edge pointer coalescer (125 Hz / 8 ms).
///
/// Guarantees that fast sweeps stopping inside the throttle window always flush their final
/// resting coordinate (eliminating Dock/menu hover lag), while deduplicating identical packets
/// and dropping pending moves when the cursor leaves the remote viewport.
struct PointerCoalescer {
    min_interval: Duration,
    last_sent_at: Instant,
    last_sent: Option<(u16, u16, u8)>,
    pending: Option<(u16, u16)>,
}

impl PointerCoalescer {
    fn new(min_interval: Duration, now: Instant) -> Self {
        Self {
            min_interval,
            last_sent_at: now.checked_sub(Duration::from_secs(1)).unwrap_or(now),
            last_sent: None,
            pending: None,
        }
    }

    fn reset(&mut self) {
        self.pending = None;
        self.last_sent = None;
    }

    fn cancel_pending(&mut self) {
        self.pending = None;
    }

    fn on_move(&mut self, now: Instant, rx: u16, ry: u16, buttons: u8) -> PointerAction {
        let elapsed = now.saturating_duration_since(self.last_sent_at);
        if elapsed >= self.min_interval {
            self.pending = None;
            if self.last_sent == Some((rx, ry, buttons)) {
                return PointerAction::Noop;
            }
            self.last_sent_at = now;
            self.last_sent = Some((rx, ry, buttons));
            PointerAction::SendNow(rx, ry, buttons)
        } else {
            self.pending = Some((rx, ry));
            PointerAction::ScheduleFlush(self.min_interval - elapsed)
        }
    }

    fn on_flush(&mut self, now: Instant, buttons: u8) -> Option<(u16, u16, u8)> {
        let (rx, ry) = self.pending.take()?;
        if self.last_sent == Some((rx, ry, buttons)) {
            return None;
        }
        self.last_sent_at = now;
        self.last_sent = Some((rx, ry, buttons));
        Some((rx, ry, buttons))
    }

    fn on_button(&mut self, now: Instant, rx: u16, ry: u16, buttons: u8) -> Option<(u16, u16, u8)> {
        self.pending = None;
        if self.last_sent == Some((rx, ry, buttons)) {
            return None;
        }
        self.last_sent_at = now;
        self.last_sent = Some((rx, ry, buttons));
        Some((rx, ry, buttons))
    }

    /// Immediately send an edge-snap coordinate (e.g. a fast downward sweep exiting the bottom
    /// edge toward macOS's auto-hiding Dock), clearing any throttled intermediate position.
    fn on_edge_snap(
        &mut self,
        now: Instant,
        rx: u16,
        ry: u16,
        buttons: u8,
    ) -> Option<(u16, u16, u8)> {
        self.on_button(now, rx, ry, buttons)
    }
}

/// Compute exact stage canvas dimensions in logical points from the window's viewport size,
/// accounting for the unified titlebar, left rail, inset stage 1-px borders, and the manual
/// 1-px outer window frame on non-macOS windowed frames.
///
/// Uses `floor()` so the requested virtual display never exceeds the actual canvas bounds in
/// `ScalingMode::Native` (which would otherwise clip the bottom Dock-trigger pixel row).
pub(crate) fn compute_stage_viewport_points(
    viewport_width: f32,
    viewport_height: f32,
    titlebar_height: f32,
    rail_width: f32,
    show_titlebar: bool,
    show_rail: bool,
    has_manual_window_border: bool,
) -> (u16, u16) {
    let outer_border = if has_manual_window_border { 2.0 } else { 0.0 };
    let used_w = outer_border + if show_rail { rail_width + 1.0 } else { 0.0 };
    let used_h = outer_border + if show_titlebar { titlebar_height + 1.0 } else { 0.0 };
    let w_pts = (viewport_width - used_w).floor().clamp(800.0, 3840.0) as u16;
    let h_pts = (viewport_height - used_h).floor().clamp(600.0, 2160.0) as u16;
    (w_pts, h_pts)
}

/// Decide whether a virtual-display resize (`0x1d`) should be sent for `(target_w, target_h)`.
///
/// Applies an 8-point hysteresis for normal drift, but always shrinks when the previously
/// requested virtual display mode would overflow the available canvas (preventing `Native`
/// scaling from clipping off the bottom edge where macOS's auto-hiding Dock lives).
fn should_request_virtual_display_resize(
    last_requested: Option<(u16, u16, u8)>,
    target_w: u16,
    target_h: u16,
    scale_factor: f32,
) -> bool {
    let density_key: u8 = if scale_factor >= 1.5 { 2 } else { 1 };
    let Some((pw, ph, pd)) = last_requested else {
        return true;
    };
    if pd != density_key {
        return true;
    }
    let next_mode = compute_virtual_display_mode(target_w, target_h, scale_factor);
    let prev_mode = compute_virtual_display_mode(pw, ph, scale_factor);
    if next_mode.pixels == prev_mode.pixels && next_mode.scaled == prev_mode.scaled {
        return false;
    }
    if (target_w as i32 - pw as i32).abs() >= 8 || (target_h as i32 - ph as i32).abs() >= 8 {
        return true;
    }
    prev_mode.scaled.0 > target_w || prev_mode.scaled.1 > target_h
}

/// Active remote Mac screen session view.
pub struct ScreenView {
    config: ConnectionConfig,
    ssh_tunnel_cfg: Option<SshConnectConfig>,
    _ssh_tunnel: Option<SshTunnel>,
    session: Option<RfbSession>,
    _event_task: Option<Task<()>>,
    _resize_debounce_task: Option<Task<()>>,
    _reconnect_delay_task: Option<Task<()>>,
    focus_handle: FocusHandle,
    theme: Theme,
    state: ConnectionState,
    desktop_name: String,
    display_title: Option<String>,
    fb_width: u32,
    fb_height: u32,
    display_density: f32,
    screens: Vec<RemoteScreen>,
    selected_display: Option<usize>,
    server_is_apple: bool,
    apple_889: bool,
    encrypted: bool,
    host_rsa_fingerprint: Option<String>,
    supports_virtual_display: bool,
    supports_file_copy: bool,
    supports_keyboard_sync: bool,
    supports_curtain: bool,
    supports_drag_drop: bool,
    supports_assist_cursor: bool,
    assist_cursor_enabled: bool,
    assist_cursor_active: bool,
    remote_keyboard_source: Option<String>,
    on_virtual_display: bool,
    hp_active: bool,
    hp_codec: Option<MediaCodec>,
    hp_hdr_active: bool,
    hp_video_streams: u8,
    active_virtual_display: u8,
    audio_muted: bool,
    received_first_frame: bool,
    last_requested_viewport: Option<(u16, u16, u8)>,
    fullscreen_hud_visible: bool,
    stats: SessionStats,
    scaling: ScalingMode,
    quality: QualityProfile,
    observe_only: bool,
    keyboard_capture: bool,
    curtain_active: bool,
    server_curtain_active: bool,
    curtain_message_field: TextField,
    curtain_message_focused: bool,
    special_keys_open: bool,
    drawer_tab: DrawerTab,
    recent_events: VecDeque<String>,
    diag_feedback: Option<String>,
    sync_clipboard: bool,
    windows_modifier_map: WindowsModifierMap,
    _is_standalone_window: bool,

    // GPU presentation state:
    // - macOS: zero-copy double-buffered CVPixelBuffer (`window.paint_surface`) + off-thread VideoToolbox HP surface
    //   + native `AVSampleBufferDisplayLayer` sublayer for 10-bit `P010` (`x420`) EDR frames
    // - Windows/other: dirty-tile `RenderImage` cache explicitly released via `window.drop_image`
    #[cfg(target_os = "macos")]
    metal_surface: MetalSurface,
    #[cfg(target_os = "macos")]
    surface_dirty: bool,
    #[cfg(target_os = "macos")]
    edr_layer: MacEdrLayer,
    #[cfg(target_os = "macos")]
    edr_active: bool,
    #[cfg(target_os = "macos")]
    workspace_overlay_active: bool,
    media_worker: Option<MediaDecodeWorker>,
    _media_worker_task: Option<Task<()>>,
    secondary_window: Option<gpui::WindowHandle<crate::virtual_display_window::VirtualDisplayWindow>>,
    #[cfg(not(target_os = "macos"))]
    gpu_tiles: HashMap<(u32, u32), TileTexture>,
    #[cfg(not(target_os = "macos"))]
    clear_gpu_tiles_pending: bool,
    remote_cursor_gen: u64,
    remote_cursor_style: CursorStyle,
    last_pulled_gen: u64,
    viewport_bounds: Bounds<Pixels>,
    viewport_scale: f32,

    // Pointer & modifier tracking
    mouse_buttons: u8,
    hover_pos: Option<Point<Pixels>>,
    pointer_coalescer: PointerCoalescer,
    _pointer_flush_task: Option<Task<()>>,
    last_local_modifiers: ModifierState,
    remote_modifiers: ModifierState,
    /// Set while a Windows `AltGr` (`Ctrl+Alt`) chord just produced a printable glyph so
    /// releasing the character key before `AltGr` does not briefly re-press `Ctrl+Alt` on macOS.
    windows_altgr_suppressed: bool,
    /// Exact `(keysym, mac_keycode)` sent on `key_down` per logical key so `key_up` and
    /// Command-up flush always release the matching event (preventing stuck keys on Shift release
    /// or macOS withheld keyup during Command chords).
    pressed_keys: HashMap<String, (u32, Option<u16>)>,
    last_synced_clipboard: Option<ClipboardFingerprint>,
    last_sent_png_fp: Option<u64>,
    file_transfers: Vec<FileTransferRecord>,
    active_local_drag: Option<ActiveLocalDrag>,
    pending_drop_uploads: HashMap<u32, Vec<PathBuf>>,
    remote_drag_paths: Vec<String>,
    queried_remote_drag_this_press: bool,
    macos_hotkey_owner_id: u64,
    win_hook_owner_id: u64,
    win_hook_tx: tokio::sync::mpsc::UnboundedSender<bool>,
    _win_hook_task: Option<Task<()>>,
}

impl Drop for ScreenView {
    fn drop(&mut self) {
        crate::macos_hotkeys::deactivate_if_owner(self.macos_hotkey_owner_id);
        crate::windows_keyboard_hook::deactivate_if_owner(self.win_hook_owner_id);
    }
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

        let mut config = config;
        if config.initial_viewport.is_none() {
            let vp = window.viewport_size();
            let show_titlebar = !window.is_fullscreen();
            let has_manual_border =
                !cfg!(target_os = "macos") && !window.is_fullscreen() && !window.is_maximized();
            let (w_pts, h_pts) = compute_stage_viewport_points(
                f32::from(vp.width),
                f32::from(vp.height),
                theme.titlebar_height,
                theme.rail_width,
                show_titlebar,
                false,
                has_manual_border,
            );
            config.initial_viewport = Some((w_pts, h_pts, window.scale_factor()));
        }
        let initial_viewport_key = config.initial_viewport.map(|(w, h, s)| {
            let d: u8 = if s >= 1.5 { 2 } else { 1 };
            (w, h, d)
        });

        let initial_name = config.host.clone();
        let quality = config.quality;
        let observe_only = config.observe_only;

        // Release any held remote keys, mouse buttons, and modifiers on blur (e.g. when a modal opens).
        let _blur_sub = cx.on_blur(&focus_handle, window, |this, _window, _cx| {
            crate::macos_hotkeys::deactivate_if_owner(this.macos_hotkey_owner_id);
            crate::windows_keyboard_hook::deactivate_if_owner(this.win_hook_owner_id);
            this.release_all_input();
        });
        _blur_sub.detach();

        let _focus_sub = cx.on_focus(&focus_handle, window, |this, window, cx| {
            this.sync_system_key_capture(window);
            if this.sync_clipboard && !this.observe_only {
                this.sync_local_clipboard_to_remote(cx, false);
            }
        });
        _focus_sub.detach();

        // Keep OS-level hotkey capture, clipboard, & remote modifiers in sync across Alt+Tab / Cmd+Tab.
        let _win_act_sub = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.sync_system_key_capture(window);
                if this.sync_clipboard && !this.observe_only {
                    this.sync_local_clipboard_to_remote(cx, false);
                }
            } else {
                crate::macos_hotkeys::deactivate_if_owner(this.macos_hotkey_owner_id);
                crate::windows_keyboard_hook::deactivate_if_owner(this.win_hook_owner_id);
                this.release_all_input();
            }
        });
        _win_act_sub.detach();

        let macos_hotkey_owner_id = crate::macos_hotkeys::next_owner_id();
        let win_hook_owner_id = crate::windows_keyboard_hook::next_owner_id();
        let (win_hook_tx, mut win_hook_rx) = tokio::sync::mpsc::unbounded_channel::<bool>();
        let win_hook_task = if cfg!(target_os = "windows") {
            Some(cx.spawn(async move |weak, cx| {
                while let Some(win_down) = win_hook_rx.recv().await {
                    let keep = cx.update(|cx| {
                        let Some(entity) = weak.upgrade() else {
                            return false;
                        };
                        entity.update(cx, |this, _cx| {
                            this.apply_windows_hook_super(win_down);
                        });
                        true
                    });
                    if !keep {
                        break;
                    }
                }
            }))
        } else {
            None
        };

        let mut view = Self {
            config,
            ssh_tunnel_cfg,
            _ssh_tunnel: None,
            session: None,
            _event_task: None,
            _resize_debounce_task: None,
            _reconnect_delay_task: None,
            focus_handle,
            theme,
            state: ConnectionState::Connecting("Connecting…".to_string()),
            desktop_name: initial_name,
            display_title: None,
            fb_width: 0,
            fb_height: 0,
            display_density: 1.0,
            screens: Vec::new(),
            selected_display: None,
            server_is_apple: false,
            apple_889: false,
            encrypted: false,
            host_rsa_fingerprint: None,
            supports_virtual_display: false,
            supports_file_copy: false,
            supports_keyboard_sync: false,
            supports_curtain: false,
            supports_drag_drop: false,
            supports_assist_cursor: false,
            assist_cursor_enabled: true,
            assist_cursor_active: false,
            remote_keyboard_source: None,
            on_virtual_display: false,
            hp_active: false,
            hp_codec: None,
            hp_hdr_active: false,
            hp_video_streams: 1,
            active_virtual_display: 0,
            audio_muted: false,
            received_first_frame: false,
            last_requested_viewport: initial_viewport_key,
            fullscreen_hud_visible: false,
            stats: SessionStats::default(),
            scaling,
            quality,
            observe_only,
            // Capture Mac shortcuts (Cmd+W, Cmd+T, Cmd+Q, Cmd+Space, etc.) by default when focused on the remote Mac.
            keyboard_capture: true,
            curtain_active: false,
            server_curtain_active: false,
            curtain_message_field: TextField::with_text("Remote session in progress", false),
            curtain_message_focused: false,
            special_keys_open: false,
            drawer_tab: DrawerTab::Controls,
            recent_events: VecDeque::new(),
            diag_feedback: None,
            sync_clipboard,
            windows_modifier_map,
            _is_standalone_window: is_standalone_window,
            #[cfg(target_os = "macos")]
            metal_surface: MetalSurface::new(),
            #[cfg(target_os = "macos")]
            surface_dirty: true,
            #[cfg(target_os = "macos")]
            edr_layer: MacEdrLayer::new(),
            #[cfg(target_os = "macos")]
            edr_active: false,
            #[cfg(target_os = "macos")]
            workspace_overlay_active: false,
            media_worker: None,
            _media_worker_task: None,
            secondary_window: None,
            #[cfg(not(target_os = "macos"))]
            gpu_tiles: HashMap::new(),
            #[cfg(not(target_os = "macos"))]
            clear_gpu_tiles_pending: false,
            remote_cursor_gen: 0,
            remote_cursor_style: CursorStyle::Arrow,
            last_pulled_gen: u64::MAX,
            viewport_bounds: Bounds::default(),
            viewport_scale: 1.0,
            mouse_buttons: 0,
            hover_pos: None,
            pointer_coalescer: PointerCoalescer::new(Duration::from_millis(8), Instant::now()),
            _pointer_flush_task: None,
            last_local_modifiers: ModifierState::default(),
            remote_modifiers: ModifierState::default(),
            windows_altgr_suppressed: false,
            pressed_keys: HashMap::new(),
            last_synced_clipboard: None,
            last_sent_png_fp: None,
            file_transfers: Vec::new(),
            active_local_drag: None,
            pending_drop_uploads: HashMap::new(),
            remote_drag_paths: Vec::new(),
            queried_remote_drag_this_press: false,
            macos_hotkey_owner_id,
            win_hook_owner_id,
            win_hook_tx,
            _win_hook_task: win_hook_task,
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

    pub fn set_display_title(&mut self, title: Option<String>, cx: &mut Context<Self>) {
        self.display_title = title.filter(|t| !t.trim().is_empty());
        cx.notify();
    }

    pub fn display_name(&self) -> String {
        self.display_title
            .clone()
            .unwrap_or_else(|| self.desktop_name.clone())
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

    /// Lightweight snapshot for the workspace's unified top titlebar controls.
    pub fn toolbar_snapshot(&self) -> SessionToolbarSnapshot {
        let profiler_recording = self
            .session
            .as_ref()
            .is_some_and(|s| s.profiler().is_enabled());
        SessionToolbarSnapshot {
            high_performance_active: self.hp_active,
            audio_muted: self.audio_muted,
            session_menu_open: self.special_keys_open,
            profiler_recording,
        }
    }

    pub(super) fn send_chord(&self, keys: &[u32]) {
        if let Some(ref s) = self.session {
            s.send_key_chord(keys);
        }
    }

    pub fn toggle_special_keys(&mut self, cx: &mut Context<Self>) {
        self.special_keys_open = !self.special_keys_open;
        self.curtain_message_focused = false;
        if !self.special_keys_open {
            self.diag_feedback = None;
        }
        if self.special_keys_open {
            self.release_all_input();
        }
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    /// Whether this session is currently configured for a Window-Matched Virtual Display.
    pub fn is_virtual_display(&self) -> bool {
        self.config.virtual_display
    }

    /// Whether this session is currently in View Only (observe) mode.
    pub fn is_observe_only(&self) -> bool {
        self.config.observe_only
    }

    /// Switch live between Window-Matched Virtual Display and Mac's physical screen.
    pub fn set_virtual_display(&mut self, virtual_display: bool, cx: &mut Context<Self>) {
        if self.config.virtual_display != virtual_display {
            self.toggle_virtual_display(cx);
        }
    }

    /// Enable or disable View Only (observe) mode on this live session.
    pub fn set_observe_only(&mut self, observe_only: bool, cx: &mut Context<Self>) {
        if self.config.observe_only != observe_only {
            self.toggle_observe_only(cx);
        }
    }

    /// Toggle between native Window-Matched Virtual Display (`0x1d` + High Performance 60 fps)
    /// and Physical Display mode.
    pub fn toggle_virtual_display(&mut self, cx: &mut Context<Self>) {
        self.config.virtual_display = !self.config.virtual_display;
        self.config.high_performance = self.config.virtual_display;
        self.last_requested_viewport = None;
        self.special_keys_open = false;
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        // Give macOS `screensharingd` a brief window to tear down the previous RFB session
        // cleanly before opening the new display mode connection.
        self.reconnect_after_delay(Duration::from_millis(350), cx);
    }

    /// Toggle High Performance 60 fps hardware video + audio streaming (`1010` / `0x1c`).
    pub fn toggle_high_performance(&mut self, cx: &mut Context<Self>) {
        let next = !self.config.high_performance;
        self.config.high_performance = next;
        if !next {
            self.clear_hp_media_state();
        }
        if let Some(ref session) = self.session {
            session.set_high_performance(next);
        }
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    /// Toggle 10-bit HDR mode (`0x1d` mode flag bit 0) on Apple virtual displays.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn toggle_hdr(&mut self, cx: &mut Context<Self>) {
        let next = !self.config.hdr;
        self.config.hdr = next;
        if !next {
            self.hp_hdr_active = false;
        }
        if let Some(ref session) = self.session {
            session.set_hdr(next);
        }
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    /// Toggle between 1 and 2 virtual displays (`0x1d` + secondary `video2_port`).
    pub fn set_virtual_display_count(&mut self, count: u8, cx: &mut Context<Self>) {
        let next = count.clamp(1, 2);
        if self.config.virtual_display_count == next {
            return;
        }
        self.config.virtual_display_count = next;
        if next == 1 {
            self.active_virtual_display = 0;
            if let Some(ref worker) = self.media_worker {
                worker.set_active_display(0);
            }
            self.close_secondary_window(cx);
        }
        if let Some(ref session) = self.session {
            session.set_virtual_display_count(next);
        }
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    /// Open (or focus) the dedicated Virtual Display #2 window sharing this RFB session.
    pub fn open_or_focus_secondary_window(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.secondary_window {
            let still_open = handle
                .update(cx, |win, window, cx| {
                    window.activate_window();
                    win.mark_frame_ready(cx);
                })
                .is_ok();
            if still_open {
                return;
            }
            self.secondary_window = None;
        }
        let primary = cx.entity();
        crate::virtual_display_window::VirtualDisplayWindow::open(
            primary,
            self.desktop_name.clone(),
            self.theme.clone(),
            cx,
        );
    }

    pub fn attach_secondary_window(
        &mut self,
        handle: gpui::WindowHandle<crate::virtual_display_window::VirtualDisplayWindow>,
        cx: &mut Context<Self>,
    ) {
        self.secondary_window = Some(handle);
        if let Some(ref worker) = self.media_worker {
            worker.set_secondary_window_open(true);
        }
        cx.notify();
    }

    /// Close the dedicated Virtual Display #2 window if it is currently open.
    pub fn close_secondary_window(&mut self, cx: &mut App) {
        if let Some(handle) = self.secondary_window.take() {
            let _ = handle.update(cx, |_win, window, _cx| {
                window.remove_window();
            });
        }
        if let Some(ref worker) = self.media_worker {
            worker.set_secondary_window_open(false);
        }
    }

    /// Called by [`crate::virtual_display_window::VirtualDisplayWindow`] when closed by the user.
    pub fn on_secondary_window_closed(&mut self) {
        self.secondary_window = None;
        if let Some(ref worker) = self.media_worker {
            worker.set_secondary_window_open(false);
        }
    }

    fn notify_secondary_window(&mut self, cx: &mut App) {
        if let Some(handle) = self.secondary_window
            && handle
                .update(cx, |win, _window, cx| {
                    win.mark_frame_ready(cx);
                })
                .is_err()
        {
            self.secondary_window = None;
            if let Some(ref worker) = self.media_worker {
                worker.set_secondary_window_open(false);
            }
        }
    }

    pub fn desktop_name_snapshot(&self) -> String {
        self.desktop_name.clone()
    }

    pub fn secondary_display_info(
        &self,
    ) -> (u32, u32, Vec<RemoteScreen>, bool, CursorStyle) {
        (
            self.fb_width,
            self.fb_height,
            self.screens.clone(),
            self.hp_active,
            self.remote_cursor_style,
        )
    }

    #[cfg(target_os = "macos")]
    pub fn secondary_hp_surface(&self) -> Option<CFRetained<CVPixelBuffer>> {
        if !self.hp_active {
            return None;
        }
        self.media_worker.as_ref().and_then(|w| w.latest_surface(1))
    }

    #[cfg(target_os = "windows")]
    pub fn secondary_generation(&self) -> u64 {
        self.media_worker
            .as_ref()
            .map(|w| w.secondary_generation())
            .unwrap_or(0)
    }

    #[cfg(target_os = "windows")]
    pub fn pull_secondary_delta(&self) -> Option<blick_rfb::FrameDelta> {
        self.media_worker
            .as_ref()
            .and_then(|w| w.pull_secondary_delta())
    }

    pub fn sync_secondary_key_capture(
        &self,
        owner_id_mac: u64,
        owner_id_win: u64,
        window: &Window,
        focused: bool,
    ) {
        let should_capture = !self.observe_only
            && self.session.is_some()
            && self.state == ConnectionState::Connected
            && (self.keyboard_capture || window.is_fullscreen())
            && window.is_window_active()
            && focused;
        if cfg!(target_os = "macos") {
            if should_capture {
                crate::macos_hotkeys::activate(owner_id_mac);
            } else {
                crate::macos_hotkeys::deactivate_if_owner(owner_id_mac);
            }
        }
        if cfg!(target_os = "windows") {
            if should_capture {
                crate::windows_keyboard_hook::activate(owner_id_win, self.win_hook_tx.clone());
            } else {
                crate::windows_keyboard_hook::deactivate_if_owner(owner_id_win);
            }
        }
    }

    #[cfg(target_os = "macos")]
    pub fn session_ref(&self) -> Option<&RfbSession> {
        self.session.as_ref()
    }

    pub fn forward_secondary_pointer(&mut self, rx: u16, ry: u16, buttons: u8) {
        if self.observe_only {
            return;
        }
        if let Some(ref session) = self.session {
            session.send_pointer(rx, ry, buttons);
        }
    }

    pub fn forward_secondary_scroll(
        &mut self,
        dx_pts: i32,
        dy_pts: i32,
        rx: u16,
        ry: u16,
        continuous: bool,
        phase: u32,
    ) {
        if self.observe_only {
            return;
        }
        if let Some(ref session) = self.session {
            session.send_scroll_with_phase(dx_pts, dy_pts, rx, ry, continuous, phase, 0);
        }
    }

    pub fn forward_secondary_pinch(&mut self, delta: f64, rx: u16, ry: u16, phase: u64) {
        if self.observe_only || !self.apple_889 {
            return;
        }
        if let Some(ref session) = self.session {
            session.send_pinch(delta, rx, ry, phase);
        }
    }

    pub fn forward_secondary_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.on_key_down(event, window, cx);
    }

    pub fn forward_secondary_key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.on_key_up(event, window, cx);
    }

    pub fn forward_secondary_modifiers(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.on_modifiers_changed(event, window, cx);
    }

    /// Switch which virtual display stream (`0` = Display 1, `1` = Display 2) is shown in the canvas.
    pub fn select_virtual_display(&mut self, index: u8, cx: &mut Context<Self>) {
        let next = index.min(1);
        if self.active_virtual_display == next {
            return;
        }
        self.active_virtual_display = next;
        if let Some(ref worker) = self.media_worker {
            worker.set_active_display(next);
        }
        if let Some(ref session) = self.session {
            let screen_id = self.screens.get(usize::from(next)).map(|s| s.id);
            session.select_display(screen_id);
        }
        #[cfg(target_os = "macos")]
        {
            self.surface_dirty = true;
        }
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    /// Mute or unmute remote AAC-ELD audio during High Performance streaming.
    pub fn toggle_audio_mute(&mut self, cx: &mut Context<Self>) {
        self.audio_muted = !self.audio_muted;
        if let Some(ref worker) = self.media_worker {
            worker.set_muted(self.audio_muted);
        }
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    fn ensure_media_worker(&mut self, cx: &mut Context<Self>) {
        if self.media_worker.is_some() {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<MediaWorkerEvent>();
        #[cfg(target_os = "macos")]
        let worker = {
            let Some(ref session) = self.session else {
                return;
            };
            MediaDecodeWorker::spawn(self.audio_muted, tx, Arc::clone(session.profiler()))
        };
        #[cfg(target_os = "windows")]
        let worker = {
            let Some(ref session) = self.session else {
                return;
            };
            MediaDecodeWorker::spawn(
                self.audio_muted,
                tx,
                session.framebuffer_handle(),
                Arc::clone(session.profiler()),
            )
        };
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let worker = MediaDecodeWorker::spawn(self.audio_muted, tx);

        worker.set_secondary_window_open(self.secondary_window.is_some());
        self.media_worker = Some(worker);
        self._media_worker_task = Some(cx.spawn(async move |weak, cx| {
            while let Some(first) = rx.recv().await {
                let mut latest_primary: Option<(u32, u32)> = None;
                let mut last_disp_idx: Option<u8> = None;
                let mut secondary_ready = false;
                let mut unavail: Option<String> = None;
                match first {
                    MediaWorkerEvent::FrameReady {
                        display_index,
                        width,
                        height,
                    } => {
                        if display_index == 1 {
                            secondary_ready = true;
                        }
                        last_disp_idx = Some(display_index);
                        latest_primary = Some((width, height));
                    }
                    MediaWorkerEvent::DecoderUnavailable(e) => unavail = Some(e),
                }
                while let Ok(next) = rx.try_recv() {
                    match next {
                        MediaWorkerEvent::FrameReady {
                            display_index,
                            width,
                            height,
                        } => {
                            if display_index == 1 {
                                secondary_ready = true;
                            }
                            last_disp_idx = Some(display_index);
                            latest_primary = Some((width, height));
                        }
                        MediaWorkerEvent::DecoderUnavailable(e) => unavail = Some(e),
                    }
                }
                let keep = cx.update(|cx| {
                    let Some(entity) = weak.upgrade() else {
                        return false;
                    };
                    entity.update(cx, |this, cx| {
                        if let Some(err) = unavail {
                            tracing::warn!(error = %err, "Hardware video decoder unavailable; falling back to Adaptive DCT");
                            this.config.high_performance = false;
                            this.clear_hp_media_state();
                            if let Some(ref session) = this.session {
                                session.set_high_performance(false);
                            }
                            cx.emit(ScreenViewEvent::ToolbarStateChanged);
                            cx.notify();
                            return;
                        }
                        if secondary_ready {
                            this.notify_secondary_window(cx);
                        }
                        if let (Some(disp_idx), Some((w, h))) = (last_disp_idx, latest_primary)
                            && disp_idx == this.active_virtual_display
                        {
                            if w > 0 && h > 0 {
                                this.fb_width = w;
                                this.fb_height = h;
                            }
                            if !this.received_first_frame {
                                this.received_first_frame = true;
                                if matches!(this.state, ConnectionState::Connecting(_)) {
                                    this.state = ConnectionState::Connected;
                                    cx.emit(ScreenViewEvent::ToolbarStateChanged);
                                }
                            }
                            cx.notify();
                        }
                    });
                    true
                });
                if !keep {
                    break;
                }
            }
        }));
    }

    fn clear_hp_media_state(&mut self) {
        self.hp_active = false;
        self.hp_codec = None;
        self.hp_hdr_active = false;
        self.hp_video_streams = 1;
        if let Some(ref worker) = self.media_worker {
            worker.reset();
        }
        self.media_worker = None;
        self._media_worker_task = None;
        #[cfg(target_os = "macos")]
        {
            self.edr_layer.hide();
            self.edr_active = false;
            self.surface_dirty = true;
        }
    }

    /// Notify this session view whether it is the active tab and whether any workspace-level
    /// modal, drawer, or toast is covering it. Immediately hides the native macOS EDR sublayer
    /// whenever covered or inactive so GPUI overlays are never obscured.
    #[cfg(target_os = "macos")]
    pub fn sync_workspace_visibility(&mut self, is_active_tab: bool, overlay_covered: bool) {
        let blocked = !is_active_tab || overlay_covered;
        self.workspace_overlay_active = blocked;
        if blocked {
            self.edr_layer.hide();
            self.edr_active = false;
            if let Some(ref worker) = self.media_worker {
                worker.set_prefer_edr(false);
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn has_local_overlay_chrome(&self, window: &Window) -> bool {
        let has_visible_toasts = self.file_transfers.iter().any(|r| !r.dismissed_toast);
        self.special_keys_open
            || self.curtain_active
            || self.server_curtain_active
            || (window.is_fullscreen() && self.fullscreen_hud_visible)
            || !self.remote_drag_paths.is_empty()
            || has_visible_toasts
    }

    pub fn emit_open_files(&mut self, cx: &mut Context<Self>) {
        let ssh = self.ssh_tunnel_cfg.clone().unwrap_or_else(|| {
            SshConnectConfig::new(
                self.config.host.clone(),
                22,
                self.config
                    .username
                    .clone()
                    .unwrap_or_else(|| "root".to_string()),
                self.config.password.clone(),
            )
        });
        cx.emit(ScreenViewEvent::OpenFileTransfer {
            host_label: self.display_name(),
            ssh,
        });
    }

    pub fn emit_pop_out(&mut self, cx: &mut Context<Self>) {
        cx.emit(ScreenViewEvent::PopOutRequested);
    }

    pub fn supports_file_copy(&self) -> bool {
        self.apple_889 && self.supports_file_copy && !self.observe_only
    }

    pub fn file_transfers(&self) -> &[FileTransferRecord] {
        &self.file_transfers
    }

    pub fn upload_local_path(
        &mut self,
        local_path: PathBuf,
        remote_dest_dir: String,
        cx: &mut Context<Self>,
    ) {
        let Some(ref session) = self.session else {
            return;
        };
        let name = local_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        let id = session.upload_path(local_path, remote_dest_dir.clone());
        self.file_transfers.insert(
            0,
            FileTransferRecord {
                id,
                direction: FileTransferDirection::Upload,
                name,
                remote_dest: Some(remote_dest_dir),
                local_path: None,
                bytes_done: 0,
                total_bytes: 0,
                percent: 0.0,
                finished: false,
                error: None,
                dismissed_toast: false,
            },
        );
        self.file_transfers.truncate(30);
        cx.notify();
    }

    pub fn download_remote_path(
        &mut self,
        remote_path: String,
        local_dest_dir: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(ref session) = self.session else {
            return;
        };
        let trimmed = remote_path.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        let name = trimmed
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("download")
            .to_string();
        let id = session.download_path(trimmed, local_dest_dir);
        self.file_transfers.insert(
            0,
            FileTransferRecord {
                id,
                direction: FileTransferDirection::Download,
                name,
                remote_dest: None,
                local_path: None,
                bytes_done: 0,
                total_bytes: 0,
                percent: 0.0,
                finished: false,
                error: None,
                dismissed_toast: false,
            },
        );
        self.file_transfers.truncate(30);
        cx.notify();
    }

    pub fn cancel_file_transfer(&mut self, transfer_id: u32, cx: &mut Context<Self>) {
        if let Some(ref session) = self.session {
            session.cancel_file_transfer(transfer_id);
        }
        if let Some(rec) = self.file_transfers.iter_mut().find(|r| r.id == transfer_id) {
            rec.finished = true;
            rec.error = Some("Cancelled".to_string());
        }
        cx.notify();
    }

    pub fn clear_finished_transfers(&mut self, cx: &mut Context<Self>) {
        self.file_transfers.retain(|r| !r.finished);
        cx.notify();
    }

    fn default_local_downloads_dir() -> PathBuf {
        dirs::download_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
            .unwrap_or_else(std::env::temp_dir)
    }

    fn download_remote_drag_paths(&mut self, cx: &mut Context<Self>) {
        if !self.supports_file_copy() {
            return;
        }
        let paths = std::mem::take(&mut self.remote_drag_paths);
        if paths.is_empty() {
            return;
        }
        let dest_dir = Self::default_local_downloads_dir();
        for remote_path in paths {
            self.download_remote_path(remote_path, dest_dir.clone(), cx);
        }
        cx.notify();
    }

    fn on_external_drag_move(
        &mut self,
        event: &DragMoveEvent<ExternalPaths>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.supports_drag_drop || !self.supports_file_copy() || self.observe_only {
            return;
        }
        let Some(ref session) = self.session else {
            return;
        };
        let inside = event.bounds.contains(&event.event.position);
        if !inside {
            if let Some(drag) = self.active_local_drag.take() {
                session.cancel_remote_drag(drag.drag_id);
                session.send_pointer(drag.last_remote_pos.0, drag.last_remote_pos.1, 0);
            }
            return;
        }
        let Some((rx, ry)) = self.map_window_point_to_remote(event.event.position) else {
            return;
        };
        let now = Instant::now();
        if let Some(ref mut drag) = self.active_local_drag {
            if now.duration_since(drag.last_move_sent) >= Duration::from_millis(16)
                && drag.last_remote_pos != (rx, ry)
            {
                drag.last_remote_pos = (rx, ry);
                drag.last_move_sent = now;
                session.send_pointer(rx, ry, 1);
            }
        } else {
            let paths = event.drag(cx).paths().to_vec();
            if paths.is_empty() {
                return;
            }
            session.send_pointer(rx, ry, 0);
            let drag_id = session.start_remote_drag(&paths);
            session.send_pointer(rx, ry, 1);
            self.active_local_drag = Some(ActiveLocalDrag {
                drag_id,
                last_remote_pos: (rx, ry),
                last_move_sent: now,
            });
        }
    }

    fn on_external_file_drop(
        &mut self,
        paths: &ExternalPaths,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.supports_file_copy() {
            return;
        }
        let local_paths = paths.paths().to_vec();
        if local_paths.is_empty() {
            return;
        }

        if let Some(drag) = self.active_local_drag.take() {
            if let Some(ref session) = self.session {
                session.send_pointer(drag.last_remote_pos.0, drag.last_remote_pos.1, 0);
            }
            let drag_id = drag.drag_id;
            self.pending_drop_uploads.insert(drag_id, local_paths);
            // If the target app/window does not reply with 0x1e FILE_DROP_DESTINATION
            // within 1.2s, fall back cleanly to ~/Desktop so the drop is never lost.
            cx.spawn(async move |weak, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(1200))
                    .await;
                cx.update(|cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            if let Some(fallback_paths) = this.pending_drop_uploads.remove(&drag_id)
                            {
                                for path in fallback_paths {
                                    this.upload_local_path(path, "~/Desktop".to_string(), cx);
                                }
                            }
                        });
                    }
                });
            })
            .detach();
            return;
        }

        for path in local_paths {
            self.upload_local_path(path, "~/Desktop".to_string(), cx);
        }
    }

    fn schedule_virtual_display_resize(
        &mut self,
        width_pts: u16,
        height_pts: u16,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        let density_key: u8 = if scale_factor >= 1.5 { 2 } else { 1 };
        let clamped_w = width_pts.clamp(800, 3840);
        let clamped_h = height_pts.clamp(600, 2160);
        if !should_request_virtual_display_resize(
            self.last_requested_viewport,
            clamped_w,
            clamped_h,
            scale_factor,
        ) {
            return;
        }
        self.last_requested_viewport = Some((clamped_w, clamped_h, density_key));
        self.config.initial_viewport = Some((clamped_w, clamped_h, scale_factor));

        self._resize_debounce_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            cx.update(|cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, _| {
                        if let Some(ref session) = this.session {
                            session.resize_virtual_display(clamped_w, clamped_h, scale_factor);
                        }
                    });
                }
            });
        }));
    }

    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }

    pub fn set_input_preferences(
        &mut self,
        sync_clipboard: bool,
        windows_modifier_map: WindowsModifierMap,
        cx: &mut Context<Self>,
    ) {
        self.sync_clipboard = sync_clipboard;
        if self.windows_modifier_map != windows_modifier_map {
            self.release_all_modifiers();
            self.windows_modifier_map = windows_modifier_map;
        }
        cx.notify();
    }

    pub fn set_scaling(&mut self, scaling: ScalingMode, cx: &mut Context<Self>) {
        if self.scaling != scaling {
            self.scaling = scaling;
            cx.notify();
        }
    }

    pub fn toggle_scaling(&mut self, cx: &mut Context<Self>) {
        self.scaling = match self.scaling {
            ScalingMode::Fit => ScalingMode::Native,
            ScalingMode::Native => ScalingMode::Fit,
        };
        cx.emit(ScreenViewEvent::ScalingChanged(self.scaling));
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    pub fn toggle_keyboard_capture(&mut self, cx: &mut Context<Self>) {
        self.keyboard_capture = !self.keyboard_capture;
        if !self.keyboard_capture {
            self.release_all_modifiers();
        }
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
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
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    pub fn cycle_quality(&mut self, cx: &mut Context<Self>) {
        self.quality = self.quality.next();
        if let Some(ref session) = self.session {
            session.set_quality(self.quality);
        }
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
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
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    fn can_use_server_curtain(&self) -> bool {
        self.apple_889 && self.supports_curtain && !self.on_virtual_display && !self.observe_only
    }

    pub fn toggle_curtain(&mut self, cx: &mut Context<Self>) {
        self.curtain_message_focused = false;
        if self.server_curtain_active {
            if let Some(ref session) = self.session {
                session.set_curtain_mode(false, None);
            }
            self.server_curtain_active = false;
            self.curtain_active = false;
        } else if self.can_use_server_curtain() {
            if let Some(ref session) = self.session {
                let msg = self.curtain_message_field.text().trim().to_string();
                session.set_curtain_mode(true, (!msg.is_empty()).then_some(msg));
                self.server_curtain_active = true;
                self.curtain_active = false;
            }
        } else {
            self.curtain_active = !self.curtain_active;
            if self.curtain_active {
                self.release_all_modifiers();
            }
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
        self.clear_hp_media_state();
        #[cfg(target_os = "macos")]
        {
            self.edr_layer.detach();
            self.edr_active = false;
            self.metal_surface.clear();
        }
        #[cfg(not(target_os = "macos"))]
        for (_, tile) in self.gpu_tiles.drain() {
            let _ = window.drop_image(tile.image);
        }
        #[cfg(target_os = "macos")]
        let _ = window;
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
        crate::macos_hotkeys::deactivate_if_owner(self.macos_hotkey_owner_id);
        crate::windows_keyboard_hook::deactivate_if_owner(self.win_hook_owner_id);
        self.release_all_modifiers();
        self.clear_hp_media_state();
        self.special_keys_open = false;
        self.server_curtain_active = false;
        self.curtain_active = false;
        self.curtain_message_focused = false;
        self.received_first_frame = false;
        self.last_pulled_gen = u64::MAX;
        self.fb_width = 0;
        self.fb_height = 0;
        self.stats = SessionStats::default();
        #[cfg(target_os = "macos")]
        {
            self.metal_surface.clear();
            self.surface_dirty = true;
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.clear_gpu_tiles_pending = true;
        }
        if let Some(session) = self.session.take() {
            session.disconnect();
        }
        self._ssh_tunnel = None;
        self._event_task = None;
        self._reconnect_delay_task = None;
        self.pointer_coalescer.reset();
        self._pointer_flush_task = None;
        self.state = ConnectionState::Disconnected;
        cx.emit(ScreenViewEvent::ToolbarStateChanged);
        cx.notify();
    }

    /// Reconnect using the stored connection config.
    pub fn reconnect(&mut self, cx: &mut Context<Self>) {
        self.disconnect(cx);
        self.state = ConnectionState::Connecting(format!("Reconnecting to {}…", self.config.host));
        self.start_connection(cx);
        cx.notify();
    }

    fn reconnect_after_delay(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.disconnect(cx);
        self.state = ConnectionState::Connecting(format!("Reconnecting to {}…", self.config.host));
        self._reconnect_delay_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(delay).await;
            cx.update(|cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, cx| {
                        this._reconnect_delay_task = None;
                        this.start_connection(cx);
                        cx.notify();
                    });
                }
            });
        }));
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
        self.received_first_frame = false;
        let (session, mut event_rx) = RfbSession::connect(cfg);
        self.session = Some(session);

        let task = cx.spawn(async move |weak, cx| {
            let mut batch = Vec::with_capacity(16);
            while let Some(first) = event_rx.recv().await {
                batch.clear();
                batch.push(first);
                // Drain any queued events in a single GPUI update pass and coalesce redundant
                // FrameUpdated wakes so rapid 60+ fps bursts trigger at most one repaint per batch.
                let mut saw_frame = matches!(batch[0], RfbEvent::FrameUpdated);
                while let Ok(next) = event_rx.try_recv() {
                    if matches!(next, RfbEvent::FrameUpdated) {
                        if saw_frame {
                            continue;
                        }
                        saw_frame = true;
                    }
                    batch.push(next);
                }
                let keep_going = cx.update(|cx| {
                    let Some(entity) = weak.upgrade() else {
                        return false;
                    };
                    entity.update(cx, |this, cx| {
                        for ev in batch.drain(..) {
                            this.handle_rfb_event(ev, cx);
                        }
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
                supports_virtual_display,
                supports_file_copy,
                supports_keyboard_sync,
                supports_curtain,
                supports_drag_drop,
                supports_assist_cursor,
                supports_hid_report: _,
                host_rsa_fingerprint,
            } => {
                if !desktop_name.trim().is_empty() {
                    self.desktop_name = desktop_name.clone();
                    cx.emit(ScreenViewEvent::TitleChanged(desktop_name));
                }
                self.fb_width = width;
                self.fb_height = height;
                self.server_is_apple = server_is_apple;
                self.apple_889 = apple_889;
                self.encrypted = encrypted;
                self.host_rsa_fingerprint = host_rsa_fingerprint.clone();
                if let Some(fp) = host_rsa_fingerprint
                    && self.config.expected_rsa_fingerprint.is_none()
                {
                    self.config.expected_rsa_fingerprint = Some(fp.clone());
                    cx.emit(ScreenViewEvent::HostKeyObserved {
                        fingerprint: fp,
                        replace_existing: false,
                    });
                }
                self.supports_virtual_display = supports_virtual_display;
                self.supports_file_copy = supports_file_copy;
                self.supports_keyboard_sync = supports_keyboard_sync;
                self.supports_curtain = supports_curtain;
                self.supports_drag_drop = supports_drag_drop;
                self.supports_assist_cursor = supports_assist_cursor;
                self.assist_cursor_active = false;
                self.active_local_drag = None;
                self.pending_drop_uploads.clear();
                self.remote_drag_paths.clear();
                self.server_curtain_active = false;
                self.remote_keyboard_source = None;
                self.on_virtual_display =
                    apple_889 && self.config.virtual_display && supports_virtual_display;
                // Keep a clean status overlay while macOS creates the Retina virtual display
                // until the first real decoded frame arrives (eliminates empty black screen).
                self.state = if self.on_virtual_display {
                    ConnectionState::Connecting("Starting Retina Virtual Display…".to_string())
                } else {
                    ConnectionState::Connected
                };
                #[cfg(target_os = "macos")]
                {
                    self.surface_dirty = true;
                }
                self.push_diag_event(format!(
                    "Connected ({} · {}x{})",
                    if apple_889 { "RFB 003.889" } else { "RFB 003.008" },
                    width,
                    height
                ));
                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                cx.notify();
            }
            RfbEvent::KeyboardInputSourceChanged {
                input_source_id, ..
            } => {
                if !input_source_id.is_empty() {
                    let changed = self.remote_keyboard_source.as_deref() != Some(input_source_id.as_str());
                    let short = short_keyboard_source_label(&input_source_id);
                    self.remote_keyboard_source = Some(input_source_id);
                    if changed {
                        self.push_diag_event(format!("Keyboard layout: {short}"));
                    }
                    cx.notify();
                }
            }
            RfbEvent::DisplayModeChanged {
                on_virtual_display,
                density,
            } => {
                let changed = self.on_virtual_display != on_virtual_display
                    || (self.display_density - density).abs() > 0.05;
                self.on_virtual_display = on_virtual_display;
                self.display_density = density;
                if changed {
                    self.push_diag_event(format!(
                        "Display mode: {} (@{:.0}x)",
                        if on_virtual_display {
                            "Virtual"
                        } else {
                            "Physical"
                        },
                        density
                    ));
                }
                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                cx.notify();
            }
            RfbEvent::DesktopResized { width, height } => {
                self.fb_width = width;
                self.fb_height = height;
                #[cfg(target_os = "macos")]
                {
                    self.surface_dirty = true;
                }
                self.push_diag_event(format!("Desktop resized ({width}x{height})"));
                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                cx.notify();
            }
            RfbEvent::ScreensChanged(screens) => {
                self.screens = screens;
                if let Some(idx) = self.selected_display
                    && idx >= self.screens.len()
                {
                    self.selected_display = None;
                }
                self.notify_secondary_window(cx);
                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                cx.notify();
            }
            RfbEvent::FrameUpdated => {
                if !self.received_first_frame {
                    self.received_first_frame = true;
                    if matches!(self.state, ConnectionState::Connecting(_)) {
                        self.state = ConnectionState::Connected;
                        cx.emit(ScreenViewEvent::ToolbarStateChanged);
                    }
                }
                self.notify_secondary_window(cx);
                cx.notify();
            }
            RfbEvent::ClipboardText(text) => {
                if text.len() > 4 * 1024 * 1024 {
                    return;
                }
                let fp = ClipboardFingerprint::Text(fnv1a_64(text.as_bytes()));
                if self.sync_clipboard && self.last_synced_clipboard != Some(fp) {
                    self.last_synced_clipboard = Some(fp);
                    self.last_sent_png_fp = None;
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            RfbEvent::ClipboardImagePng(png) => {
                const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
                if png.len() < PNG_MAGIC.len()
                    || png.len() > 20 * 1024 * 1024
                    || &png[..8] != PNG_MAGIC
                {
                    return;
                }
                let png_hash = fnv1a_64(&png);
                let fp = ClipboardFingerprint::Image(png_hash);
                if self.sync_clipboard
                    && self.last_synced_clipboard != Some(fp)
                    && self.last_sent_png_fp != Some(png_hash)
                {
                    self.last_synced_clipboard = Some(fp);
                    self.last_sent_png_fp = Some(png_hash);
                    let img = Image::from_bytes(ImageFormat::Png, png);
                    cx.write_to_clipboard(ClipboardItem::new_image(&img));
                }
            }
            RfbEvent::Bell => {}
            RfbEvent::Stats(stats) => {
                self.stats = stats;
                cx.notify();
            }
            RfbEvent::MediaStreamActive {
                codec,
                hdr,
                video_streams,
            } => {
                self.hp_active = true;
                self.hp_codec = Some(codec);
                self.hp_hdr_active = hdr;
                self.hp_video_streams = video_streams.max(1);
                self.ensure_media_worker(cx);
                if let Some(ref worker) = self.media_worker {
                    worker.set_active_display(self.active_virtual_display);
                }
                self.push_diag_event(format!(
                    "SRTP active ({}{}, {} stream{})",
                    codec.label(),
                    if hdr { " HDR" } else { "" },
                    self.hp_video_streams,
                    if self.hp_video_streams == 1 { "" } else { "s" }
                ));
                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                cx.notify();
            }
            RfbEvent::MediaVideoFrame(frame) => {
                self.hp_active = true;
                self.hp_codec = Some(frame.codec);
                self.ensure_media_worker(cx);
                if let Some(ref worker) = self.media_worker {
                    worker.push_video(frame);
                }
            }
            RfbEvent::MediaAudioFrame(audio) => {
                if !self.audio_muted {
                    self.ensure_media_worker(cx);
                    if let Some(ref worker) = self.media_worker {
                        worker.push_audio(audio);
                    }
                }
            }
            RfbEvent::MediaStreamFallback(reason) => {
                tracing::warn!(%reason, "High Performance media stream fell back to RFB");
                self.push_diag_event(format!("HP fallback: {reason}"));
                self.config.high_performance = false;
                self.clear_hp_media_state();
                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                cx.notify();
            }
            RfbEvent::FileTransferProgress {
                transfer_id,
                direction,
                name,
                bytes_done,
                total_bytes,
                percent,
            } => {
                if let Some(rec) = self.file_transfers.iter_mut().find(|r| r.id == transfer_id) {
                    if !name.is_empty() {
                        rec.name = name;
                    }
                    rec.bytes_done = bytes_done;
                    rec.total_bytes = total_bytes;
                    rec.percent = percent;
                } else {
                    self.file_transfers.insert(
                        0,
                        FileTransferRecord {
                            id: transfer_id,
                            direction,
                            name,
                            remote_dest: None,
                            local_path: None,
                            bytes_done,
                            total_bytes,
                            percent,
                            finished: false,
                            error: None,
                            dismissed_toast: false,
                        },
                    );
                }
                cx.notify();
            }
            RfbEvent::FileTransferCompleted {
                transfer_id,
                direction,
                final_name,
                local_path,
                error,
            } => {
                let is_ok = error.is_none();
                if let Some(rec) = self.file_transfers.iter_mut().find(|r| r.id == transfer_id) {
                    if !final_name.is_empty() {
                        rec.name = final_name;
                    }
                    rec.local_path = local_path;
                    rec.finished = true;
                    if is_ok {
                        rec.percent = 100.0;
                        rec.bytes_done = rec.total_bytes;
                    }
                    rec.error = error;
                } else {
                    self.file_transfers.insert(
                        0,
                        FileTransferRecord {
                            id: transfer_id,
                            direction,
                            name: final_name,
                            remote_dest: None,
                            local_path,
                            bytes_done: 0,
                            total_bytes: 0,
                            percent: if is_ok { 100.0 } else { 0.0 },
                            finished: true,
                            error,
                            dismissed_toast: false,
                        },
                    );
                }
                if is_ok {
                    cx.spawn(async move |weak, cx| {
                        cx.background_executor().timer(Duration::from_secs(5)).await;
                        cx.update(|cx| {
                            if let Some(entity) = weak.upgrade() {
                                entity.update(cx, |this, cx| {
                                    if let Some(rec) =
                                        this.file_transfers.iter_mut().find(|r| r.id == transfer_id)
                                    {
                                        rec.dismissed_toast = true;
                                        cx.notify();
                                    }
                                });
                            }
                        });
                    })
                    .detach();
                }
                cx.notify();
            }
            RfbEvent::RemoteDropDestination {
                session_id,
                dest_path,
            } => {
                let paths = self.pending_drop_uploads.remove(&session_id).or_else(|| {
                    if self.pending_drop_uploads.len() == 1 {
                        let key = *self.pending_drop_uploads.keys().next()?;
                        self.pending_drop_uploads.remove(&key)
                    } else {
                        None
                    }
                });
                if let Some(local_paths) = paths {
                    for path in local_paths {
                        self.upload_local_path(path, dest_path.clone(), cx);
                    }
                }
            }
            RfbEvent::RemoteDragReceived(payload) => {
                if payload.file_paths.is_empty() {
                    self.remote_drag_paths.clear();
                } else {
                    self.remote_drag_paths = payload.file_paths;
                }
                cx.notify();
            }
            RfbEvent::HostKeyMismatch { expected, actual } => {
                self.state = ConnectionState::HostKeyMismatch { expected, actual };
                self.session = None;
                self.close_secondary_window(cx);
                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                cx.notify();
            }
            RfbEvent::Error(err) => {
                self.state = ConnectionState::Error(err);
                self.session = None;
                self.close_secondary_window(cx);
                cx.notify();
            }
            RfbEvent::Disconnected => {
                if !matches!(
                    self.state,
                    ConnectionState::Error(_) | ConnectionState::HostKeyMismatch { .. }
                ) {
                    self.state = ConnectionState::Disconnected;
                }
                self.session = None;
                self.close_secondary_window(cx);
                cx.notify();
            }
        }
    }

    fn sync_local_clipboard_to_remote(&mut self, cx: &mut App, force: bool) {
        let Some(ref session) = self.session else {
            return;
        };
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };

        let mut has_paths = false;
        let mut image_entry: Option<&Image> = None;
        for entry in item.entries() {
            match entry {
                ClipboardEntry::ExternalPaths(_) => has_paths = true,
                ClipboardEntry::Image(img) if image_entry.is_none() => image_entry = Some(img),
                _ => {}
            }
        }

        if !has_paths
            && let Some(img) = image_entry
            && self.apple_889
            && let Some(rfb_fmt) = gpui_image_format_to_rfb(img.format)
        {
            let raw_fp = fnv1a_64(img.bytes());
            let raw_key = ClipboardFingerprint::Image(raw_fp);
            if !force
                && (self.last_synced_clipboard == Some(raw_key)
                    || self.last_sent_png_fp == Some(raw_fp))
            {
                return;
            }
            if let Some(png) = blick_rfb::apple_proto::transcode_image_to_png(img.bytes(), rfb_fmt)
            {
                let png_fp = fnv1a_64(&png);
                if !force && self.last_sent_png_fp == Some(png_fp) {
                    self.last_synced_clipboard = Some(raw_key);
                    return;
                }
                self.last_synced_clipboard = Some(raw_key);
                self.last_sent_png_fp = Some(png_fp);
                session.send_clipboard_image_png(png);
                return;
            }
        }

        if let Some(text) = item.text() {
            let fp = ClipboardFingerprint::Text(fnv1a_64(text.as_bytes()));
            if force || self.last_synced_clipboard != Some(fp) {
                self.last_synced_clipboard = Some(fp);
                self.last_sent_png_fp = None;
                session.send_clipboard(text);
            }
        }
    }

    fn map_window_point_to_remote(&self, pos: Point<Pixels>) -> Option<(u16, u16)> {
        self.map_window_point_to_remote_opt(pos, true)
    }

    fn map_window_point_to_remote_opt(
        &self,
        pos: Point<Pixels>,
        allow_outside: bool,
    ) -> Option<(u16, u16)> {
        map_viewport_point_to_remote(
            pos,
            self.viewport_bounds,
            self.active_source_rect(),
            self.fb_width,
            self.fb_height,
            allow_outside,
        )
    }

    fn schedule_pointer_flush(&mut self, remaining: Duration, cx: &mut Context<Self>) {
        if self._pointer_flush_task.is_some() {
            return;
        }
        self._pointer_flush_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(remaining).await;
            cx.update(|cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, _cx| {
                        this._pointer_flush_task = None;
                        if let Some((rx, ry, buttons)) =
                            this.pointer_coalescer.on_flush(Instant::now(), this.mouse_buttons)
                            && let Some(ref session) = this.session
                        {
                            if this.observe_only {
                                if this.assist_cursor_active
                                    && this.apple_889
                                    && this.supports_assist_cursor
                                    && this.assist_cursor_enabled
                                {
                                    session.send_assist_cursor(true, rx, ry, 0);
                                }
                            } else {
                                session.send_pointer(rx, ry, buttons);
                            }
                        }
                    });
                }
            });
        }));
    }

    fn sync_system_key_capture(&self, window: &Window) {
        let should_capture = !self.observe_only
            && self.session.is_some()
            && self.state == ConnectionState::Connected
            && (self.keyboard_capture || window.is_fullscreen())
            && window.is_window_active()
            && self.focus_handle.is_focused(window);
        if cfg!(target_os = "macos") {
            if should_capture {
                crate::macos_hotkeys::activate(self.macos_hotkey_owner_id);
            } else {
                crate::macos_hotkeys::deactivate_if_owner(self.macos_hotkey_owner_id);
            }
        }
        if cfg!(target_os = "windows") {
            if should_capture {
                crate::windows_keyboard_hook::activate(
                    self.win_hook_owner_id,
                    self.win_hook_tx.clone(),
                );
            } else {
                crate::windows_keyboard_hook::deactivate_if_owner(self.win_hook_owner_id);
            }
        }
    }

    fn apply_windows_hook_super(&mut self, win_down: bool) {
        if self.observe_only || self.session.is_none() {
            return;
        }
        let mut local = self.last_local_modifiers;
        local.super_key = win_down;
        self.sync_local_modifiers(local);
    }

    /// Release all held remote keyboard modifiers, pressed keys, and mouse buttons.
    pub fn release_all_input(&mut self) {
        self.pointer_coalescer.cancel_pending();
        self._pointer_flush_task = None;
        self.release_all_modifiers();
        if self.assist_cursor_active {
            self.assist_cursor_active = false;
            if let Some(ref session) = self.session {
                let (rx, ry) = self
                    .hover_pos
                    .and_then(|p| self.map_window_point_to_remote(p))
                    .unwrap_or((0, 0));
                session.send_assist_cursor(false, rx, ry, 0);
            }
        }
        if self.mouse_buttons != 0 {
            self.mouse_buttons = 0;
            if let Some(pos) = self.hover_pos
                && let Some((rx, ry)) = self.map_window_point_to_remote(pos)
                && let Some(ref session) = self.session
            {
                session.send_pointer(rx, ry, 0);
            }
        }
    }

    fn flush_pressed_keys(&mut self) {
        if self.pressed_keys.is_empty() {
            return;
        }
        if let Some(ref session) = self.session {
            for (_, (ks, mac_kc)) in self.pressed_keys.drain() {
                session.send_key_with_keycode(ks, mac_kc, false);
            }
        } else {
            self.pressed_keys.clear();
        }
    }

    fn sync_local_modifiers(&mut self, local: ModifierState) {
        let prev_remote = self.remote_modifiers;
        self.last_local_modifiers = local;
        let mapped = local.map_for_remote_mac(
            cfg!(target_os = "windows"),
            self.windows_modifier_map == WindowsModifierMap::CtrlToCommand,
        );
        // macOS can withhold `keyup` for character keys while Command is held; releasing
        // Command flushes any stranded pressed keys before releasing Command itself so repeated
        // shortcuts (`Cmd+Q`, `Cmd+W`, `Cmd+Space`) never stick as auto-repeats.
        if prev_remote.super_key && !mapped.super_key {
            self.flush_pressed_keys();
        }
        if let Some(ref session) = self.session {
            for (ks, down) in ModifierState::diff_events(prev_remote, mapped) {
                session.send_key(ks, down);
            }
        }
        self.remote_modifiers = mapped;
    }

    fn sync_modifiers(&mut self, raw: gpui::Modifiers) {
        let mut control = raw.control;
        let mut alt = raw.alt;
        if self.windows_altgr_suppressed {
            if control && alt {
                control = false;
                alt = false;
            } else {
                self.windows_altgr_suppressed = false;
            }
        }
        let local = ModifierState {
            shift: raw.shift,
            control,
            alt,
            super_key: raw.platform || crate::windows_keyboard_hook::is_win_held(),
        };
        self.sync_local_modifiers(local);
    }

    fn release_all_modifiers(&mut self) {
        self.windows_altgr_suppressed = false;
        self.flush_pressed_keys();
        if let Some(ref session) = self.session {
            for (ks, down) in
                ModifierState::diff_events(self.remote_modifiers, ModifierState::default())
            {
                session.send_key(ks, down);
            }
        }
        self.last_local_modifiers = ModifierState::default();
        self.remote_modifiers = ModifierState::default();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prev_hover_pos = self.hover_pos;
        self.hover_pos = Some(event.position);
        if window.is_fullscreen() {
            let y = f32::from(event.position.y);
            let want_hud = if self.fullscreen_hud_visible {
                y < 54.0
            } else {
                y < 8.0
            };
            if want_hud != self.fullscreen_hud_visible {
                self.fullscreen_hud_visible = want_hud;
                cx.notify();
            }
        } else if self.fullscreen_hud_visible {
            self.fullscreen_hud_visible = false;
            cx.notify();
        }
        // Coalesce pointer-move packets to 125 Hz (8 ms) WITH a guaranteed trailing flush so
        // fast sweeps (e.g. across the macOS Dock) never drop the final resting hover position.
        // Only clamp outside `viewport_bounds` while actively dragging (`mouse_buttons != 0`) so
        // moving into black pillarboxes or up to the Windows Close button never triggers macOS
        // Hot Corners.
        let now = Instant::now();

        if self.observe_only {
            if self.assist_cursor_active
                && self.apple_889
                && self.supports_assist_cursor
                && self.assist_cursor_enabled
                && let Some((rx, ry)) = self.map_window_point_to_remote_opt(event.position, true)
            {
                match self.pointer_coalescer.on_move(now, rx, ry, 0) {
                    PointerAction::SendNow(sx, sy, _) => {
                        self._pointer_flush_task = None;
                        if let Some(ref session) = self.session {
                            session.send_assist_cursor(true, sx, sy, 0);
                        }
                    }
                    PointerAction::ScheduleFlush(rem) => self.schedule_pointer_flush(rem, cx),
                    PointerAction::Noop => {}
                }
            }
            return;
        }

        let allow_outside = self.mouse_buttons != 0;
        let (rx, ry) = match self.map_window_point_to_remote_opt(event.position, allow_outside) {
            Some(coords) => coords,
            None => match map_bottom_edge_dock_sweep(
                event.position,
                prev_hover_pos,
                self.viewport_bounds,
                self.active_source_rect(),
                self.fb_width,
                self.fb_height,
            ) {
                Some(BottomEdgeSweep::SnapNow(sx, sy)) => {
                    self._pointer_flush_task = None;
                    if let Some((fx, fy, buttons)) =
                        self.pointer_coalescer
                            .on_edge_snap(now, sx, sy, self.mouse_buttons)
                        && let Some(ref session) = self.session
                    {
                        session.send_pointer(fx, fy, buttons);
                    }
                    return;
                }
                Some(BottomEdgeSweep::SlideCoalesced(sx, sy)) => (sx, sy),
                None => {
                    // Pointer moved outside the remote Mac canvas (e.g. into black letterbox/pillarbox,
                    // toward the window titlebar/Close button, or into a bottom Hot Corner zone):
                    // drop any pending move so macOS does not slam into a screen corner.
                    self.pointer_coalescer.cancel_pending();
                    self._pointer_flush_task = None;
                    return;
                }
            },
        };

        match self.pointer_coalescer.on_move(now, rx, ry, self.mouse_buttons) {
            PointerAction::SendNow(sx, sy, buttons) => {
                self._pointer_flush_task = None;
                if let Some(ref session) = self.session {
                    session.send_pointer(sx, sy, buttons);
                }
            }
            PointerAction::ScheduleFlush(rem) => self.schedule_pointer_flush(rem, cx),
            PointerAction::Noop => {}
        }

        // If the user is dragging inside the remote Mac near the edge of the canvas and
        // we have not yet received an automatic 0x20 ServerSentDrag, query it once via 0x0e.
        if (self.mouse_buttons & 1) != 0
            && self.apple_889
            && self.supports_drag_drop
            && self.remote_drag_paths.is_empty()
            && !self.queried_remote_drag_this_press
            && let Some(ref session) = self.session
        {
            let b = self.viewport_bounds;
            let px_x = f32::from(event.position.x);
            let px_y = f32::from(event.position.y);
            let left = f32::from(b.origin.x);
            let top = f32::from(b.origin.y);
            let right = left + f32::from(b.size.width);
            let bottom = top + f32::from(b.size.height);
            let near_edge = (px_x - left) < 16.0
                || (right - px_x) < 16.0
                || (px_y - top) < 16.0
                || (bottom - px_y) < 16.0;
            if near_edge {
                self.queried_remote_drag_this_press = true;
                let _ = session.query_remote_drag();
            }
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        let Some((rx, ry)) = self.map_window_point_to_remote_opt(event.position, false) else {
            return;
        };
        self._pointer_flush_task = None;
        let now = Instant::now();
        if self.observe_only {
            if event.button == MouseButton::Left
                && self.apple_889
                && self.supports_assist_cursor
                && self.assist_cursor_enabled
                && let Some(ref session) = self.session
            {
                self.assist_cursor_active = true;
                let _ = self.pointer_coalescer.on_button(now, rx, ry, 0);
                session.send_assist_cursor(true, rx, ry, 0);
            }
            return;
        }
        let bit = mouse_button_bit(event.button);
        if bit == 1 {
            self.queried_remote_drag_this_press = false;
        }
        self.mouse_buttons |= bit;
        if let Some((sx, sy, buttons)) =
            self.pointer_coalescer.on_button(now, rx, ry, self.mouse_buttons)
            && let Some(ref session) = self.session
        {
            session.send_pointer(sx, sy, buttons);
        }
    }

    fn on_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self._pointer_flush_task = None;
        let now = Instant::now();
        if self.observe_only {
            if event.button == MouseButton::Left && self.assist_cursor_active {
                self.assist_cursor_active = false;
                self.pointer_coalescer.cancel_pending();
                if let Some(ref session) = self.session {
                    let (rx, ry) = self
                        .map_window_point_to_remote(event.position)
                        .unwrap_or((0, 0));
                    session.send_assist_cursor(false, rx, ry, 0);
                }
            }
            return;
        }
        let bit = mouse_button_bit(event.button);
        // Ignore stray MouseUp events whose MouseDown was consumed by an overlay modal or titlebar.
        if (self.mouse_buttons & bit) == 0 {
            return;
        }
        self.mouse_buttons &= !bit;
        if bit == 1 {
            self.queried_remote_drag_this_press = false;
        }
        if let Some((rx, ry)) = self.map_window_point_to_remote(event.position)
            && let Some((sx, sy, buttons)) =
                self.pointer_coalescer.on_button(now, rx, ry, self.mouse_buttons)
            && let Some(ref session) = self.session
        {
            session.send_pointer(sx, sy, buttons);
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
        let Some((rx, ry)) = self.map_window_point_to_remote_opt(event.position, false) else {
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
        let phase = if continuous {
            match event.touch_phase {
                TouchPhase::Started => scroll_phase::BEGAN,
                TouchPhase::Moved => scroll_phase::CHANGED,
                TouchPhase::Ended => scroll_phase::ENDED,
                TouchPhase::Cancelled => scroll_phase::CANCELLED,
            }
        } else {
            scroll_phase::NONE
        };
        if dx_pts != 0 || dy_pts != 0 || phase != scroll_phase::NONE {
            session.send_scroll_with_phase(dx_pts, dy_pts, rx, ry, continuous, phase, 0);
        }
    }

    fn on_pinch(
        &mut self,
        event: &PinchEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.observe_only || !self.apple_889 {
            return;
        }
        let Some((rx, ry)) = self.map_window_point_to_remote_opt(event.position, false) else {
            return;
        };
        let Some(ref session) = self.session else {
            return;
        };
        let phase = match event.phase {
            TouchPhase::Started => gesture_phase::BEGAN,
            TouchPhase::Moved => gesture_phase::CHANGED,
            TouchPhase::Ended => gesture_phase::ENDED,
            TouchPhase::Cancelled => gesture_phase::CANCELLED,
        };
        session.send_pinch(f64::from(event.delta), rx, ry, phase);
        cx.stop_propagation();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.special_keys_open && self.curtain_message_focused {
            match event.keystroke.key.as_str() {
                "escape" => {
                    self.curtain_message_focused = false;
                    cx.notify();
                }
                "enter" | "return" => {
                    self.curtain_message_focused = false;
                    if !self.server_curtain_active && self.can_use_server_curtain() {
                        self.special_keys_open = false;
                        self.toggle_curtain(cx);
                        cx.emit(ScreenViewEvent::ToolbarStateChanged);
                    } else {
                        cx.notify();
                    }
                }
                _ => {
                    if self.curtain_message_field.handle_key_down(event, cx) {
                        cx.notify();
                    }
                }
            }
            cx.stop_propagation();
            return;
        }
        if self.special_keys_open && event.keystroke.key.as_str() == "escape" {
            self.special_keys_open = false;
            self.curtain_message_focused = false;
            cx.emit(ScreenViewEvent::ToolbarStateChanged);
            cx.notify();
            cx.stop_propagation();
            return;
        }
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

        // In Full Screen, capture Mac shortcuts automatically (except Ctrl+Cmd+F to exit fullscreen).
        let is_exit_fs = cfg!(target_os = "macos") && mods.control && mods.platform && key == "f";
        let effective_capture = self.keyboard_capture || (window.is_fullscreen() && !is_exit_fs);

        // Unless Keyboard Capture is enabled, let local app shortcuts (Cmd+W, Cmd+T, Cmd+K, Cmd+Q, Cmd+0) bubble.
        if !effective_capture && is_local_app_shortcut(mods, key) {
            if let Some(ref session) = self.session {
                session.profiler().input(
                    "key_down",
                    format!(
                        "cmd={} ctrl={} alt={} shift={} key={}",
                        mods.platform, mods.control, mods.alt, mods.shift, key
                    ),
                    false,
                    false,
                );
            }
            return;
        }

        // Sync local clipboard right before forwarding a Paste chord (`Cmd+V` / Windows `Win+V`).
        let effective_platform = mods.platform || crate::windows_keyboard_hook::is_win_held();
        let is_paste = if cfg!(target_os = "windows")
            && self.windows_modifier_map == WindowsModifierMap::CtrlToCommand
        {
            mods.control && !mods.alt && key == "v"
        } else {
            effective_platform && key == "v"
        };
        if self.sync_clipboard && is_paste {
            self.sync_local_clipboard_to_remote(cx, false);
        }

        // On Windows international layouts (e.g. Swedish), AltGr reports `Ctrl+Alt` while producing
        // a printable character (`@`, `{`, `[`, `]`, `}`, `\`, `€`). Send the composed character
        // with `Ctrl` and `Alt` temporarily cleared so macOS inserts the exact glyph.
        let key_char = event.keystroke.key_char.as_deref();
        let is_printable_char = key_char.is_some_and(|kc| {
            let mut chars = kc.chars();
            matches!((chars.next(), chars.next()), (Some(c), None) if !c.is_control())
        });
        let is_windows_altgr_char = cfg!(target_os = "windows")
            && mods.control
            && mods.alt
            && !effective_platform
            && is_printable_char;

        let shortcut_chord = (effective_platform || mods.control) && !is_windows_altgr_char;
        if is_windows_altgr_char {
            self.windows_altgr_suppressed = true;
            self.sync_local_modifiers(ModifierState {
                shift: mods.shift,
                control: false,
                alt: false,
                super_key: false,
            });
        } else {
            self.windows_altgr_suppressed = false;
            self.sync_modifiers(mods);
        }

        let mapped = gpui_key_to_keysym_for_mode(key, key_char, shortcut_chord);
        let mac_kc = if is_windows_altgr_char {
            None
        } else {
            gpui_key_to_mac_keycode(key, shortcut_chord)
        };
        if let Some(ref session) = self.session {
            if let Some(ks) = mapped {
                // If this physical key was previously held under a different keysym/keycode
                // (e.g. Shift changed mid-hold), release the old pair before pressing the new one.
                if let Some((prev_ks, prev_kc)) = self.pressed_keys.insert(key.to_string(), (ks, mac_kc))
                    && (prev_ks != ks || prev_kc != mac_kc)
                {
                    session.send_key_with_keycode(prev_ks, prev_kc, false);
                }
                session.send_key_with_keycode(ks, mac_kc, true);
            }
            // Log shortcut chords (with Cmd/Ctrl/Alt) so we can verify exact routing without logging typed text.
            if effective_platform || mods.control || mods.alt {
                session.profiler().input(
                    "key_down",
                    format!(
                        "cmd={} ctrl={} alt={} shift={} altgr={} key={} ks={:?} kc={:?}",
                        effective_platform,
                        mods.control,
                        mods.alt,
                        mods.shift,
                        is_windows_altgr_char,
                        key,
                        mapped,
                        mac_kc
                    ),
                    effective_capture,
                    mapped.is_some(),
                );
            }
        }
        cx.stop_propagation();
    }

    fn on_key_up(&mut self, event: &KeyUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if self.observe_only || self.session.is_none() {
            return;
        }
        let mods = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        let tracked = self.pressed_keys.remove(key);
        let pair = tracked.or_else(|| {
            gpui_key_to_keysym_for_mode(key, event.keystroke.key_char.as_deref(), false)
                .map(|ks| (ks, gpui_key_to_mac_keycode(key, false)))
        });
        if let Some((ks, mac_kc)) = pair
            && let Some(ref session) = self.session
        {
            session.send_key_with_keycode(ks, mac_kc, false);
        }
        self.sync_modifiers(mods);
        cx.stop_propagation();
    }

    fn on_modifiers_changed(
        &mut self,
        event: &ModifiersChangedEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.observe_only || self.session.is_none() {
            return;
        }
        self.sync_modifiers(event.modifiers);
        if self.keyboard_capture || window.is_fullscreen() {
            cx.stop_propagation();
        }
    }

    fn render_fullscreen_hud(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let density_badge = if self.display_density >= 1.5 {
            "2× Retina"
        } else {
            "1×"
        };
        let mode_label = if self.on_virtual_display {
            format!("Match Win · {density_badge}")
        } else {
            "Physical".to_string()
        };
        div()
            .id("fullscreen-hud-pill")
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(10.0))
            .bg(theme.chrome_bg)
            .border_1()
            .border_color(theme.border)
            .flex()
            .items_center()
            .gap(px(6.0))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .w(px(7.0))
                    .h(px(7.0))
                    .rounded_full()
                    .bg(theme.status_connected),
            )
            .child(
                div()
                    .max_w(px(180.0))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .truncate()
                    .text_size(px(11.0))
                    .text_color(theme.text_primary)
                    .child(SharedString::from(self.desktop_name.clone())),
            )
            .when(self.supports_virtual_display && self.apple_889, |el| {
                el.child(toolbar_pill(
                    "fs-toggle-vd",
                    SharedString::from(mode_label),
                    self.on_virtual_display,
                    theme,
                    cx.listener(|this, _, _, cx| this.toggle_virtual_display(cx)),
                ))
            })
            .child(toolbar_pill(
                "fs-quality",
                self.quality.label(),
                false,
                theme,
                cx.listener(|this, _, _, cx| this.cycle_quality(cx)),
            ))
            .child(toolbar_pill(
                "fs-actions",
                "Actions",
                self.special_keys_open,
                theme,
                cx.listener(|this, _, _, cx| this.toggle_special_keys(cx)),
            ))
            .child(toolbar_pill(
                "fs-exit",
                "Exit Full Screen",
                false,
                theme,
                cx.listener(|_, _, window, _| window.toggle_fullscreen()),
            ))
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
            ConnectionState::HostKeyMismatch { expected, actual } => {
                let actual_for_trust = actual.clone();
                Some(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(theme.overlay_backdrop)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .w(px(480.0))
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
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(theme.status_error)
                                        .child("Remote Mac Host Key Changed"),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.text_secondary)
                                        .child(SharedString::from(format!(
                                            "The RSA host key presented by {} does not match the fingerprint pinned in your vault. Connection was aborted before sending credentials. This can happen after reinstalling macOS, or it could indicate an intercepted connection.",
                                            self.host_label()
                                        ))),
                                )
                                .child(
                                    div()
                                        .p(px(10.0))
                                        .rounded(px(8.0))
                                        .bg(theme.input_bg)
                                        .border_1()
                                        .border_color(theme.border_subtle)
                                        .flex()
                                        .flex_col()
                                        .gap(px(6.0))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(theme.text_muted)
                                                        .child("Pinned SHA-256 Fingerprint:"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(theme.text_primary)
                                                        .child(SharedString::from(expected.clone())),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(2.0))
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(theme.text_muted)
                                                        .child("Presented SHA-256 Fingerprint:"),
                                                )
                                                .child(
                                                    div()
                                                        .text_size(px(11.0))
                                                        .text_color(theme.status_error)
                                                        .child(SharedString::from(actual.clone())),
                                                ),
                                        ),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_end()
                                        .gap(px(8.0))
                                        .pt(px(2.0))
                                        .child(
                                            div()
                                                .id("hostkey-trust-btn")
                                                .px(px(12.0))
                                                .py(px(6.0))
                                                .rounded(px(6.0))
                                                .bg(theme.input_bg)
                                                .border_1()
                                                .border_color(theme.status_error)
                                                .text_color(theme.status_error)
                                                .text_size(px(12.0))
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.config.expected_rsa_fingerprint =
                                                        Some(actual_for_trust.clone());
                                                    cx.emit(ScreenViewEvent::HostKeyObserved {
                                                        fingerprint: actual_for_trust.clone(),
                                                        replace_existing: true,
                                                    });
                                                    this.reconnect(cx);
                                                }))
                                                .child("Trust New Key & Reconnect"),
                                        )
                                        .child(
                                            div()
                                                .id("hostkey-cancel-btn")
                                                .px(px(12.0))
                                                .py(px(6.0))
                                                .rounded(px(6.0))
                                                .bg(theme.accent)
                                                .text_color(theme.accent_fg)
                                                .text_size(px(12.0))
                                                .cursor_pointer()
                                                .on_click(cx.listener(|_, _, _, cx| {
                                                    cx.emit(ScreenViewEvent::CloseRequested);
                                                }))
                                                .child("Cancel & Close"),
                                        ),
                                ),
                        ),
                )
            }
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
                                    .w_full()
                                    .min_w_0()
                                    .p(px(10.0))
                                    .rounded(px(8.0))
                                    .bg(theme.danger_soft)
                                    .border_1()
                                    .border_color(theme.status_error)
                                    .text_size(px(12.0))
                                    .line_height(px(18.0))
                                    .text_color(theme.status_error)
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
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_system_key_capture(window);
        let entity = cx.entity().clone();
        let overlay = self.render_status_overlay(cx);
        let is_fullscreen = window.is_fullscreen();
        let capture_context_active = self.state == ConnectionState::Connected
            && !self.observe_only
            && !self.special_keys_open
            && (self.keyboard_capture || is_fullscreen);

        let drop_accent = self.theme.accent;
        let visible_toasts: Vec<FileTransferRecord> = self
            .file_transfers
            .iter()
            .filter(|r| !r.dismissed_toast)
            .take(3)
            .cloned()
            .collect();

        div()
            .id("screen-view-root")
            .size_full()
            .flex()
            .flex_col()
            .bg(self.theme.canvas_bg)
            .when(capture_context_active, |el| el.key_context("RemoteSession"))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_key_up(cx.listener(Self::on_key_up))
            .on_modifiers_changed(cx.listener(Self::on_modifiers_changed))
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
                    .on_pinch(cx.listener(Self::on_pinch))
                    .drag_over::<ExternalPaths>(move |style, _, _, _| {
                        style.border_2().border_color(drop_accent)
                    })
                    .on_drag_move::<ExternalPaths>(cx.listener(Self::on_external_drag_move))
                    .on_drop::<ExternalPaths>(cx.listener(Self::on_external_file_drop))
                    .child(ScreenCanvasElement { view: entity })
                    .when(!self.remote_drag_paths.is_empty() && self.supports_file_copy(), |el| {
                        let theme = &self.theme;
                        let count = self.remote_drag_paths.len();
                        let first_name = self
                            .remote_drag_paths
                            .first()
                            .and_then(|p| p.rsplit('/').next())
                            .filter(|s| !s.is_empty())
                            .unwrap_or("item")
                            .to_string();
                        let label = if count == 1 {
                            format!("Drop here to download “{first_name}” to Downloads")
                        } else {
                            format!(
                                "Drop here to download “{first_name}” +{} more to Downloads",
                                count - 1
                            )
                        };
                        el.child(
                            div()
                                .id("remote-drag-download-zone")
                                .occlude()
                                .absolute()
                                .bottom(px(18.0))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .id("remote-drag-download-pill")
                                        .px(px(16.0))
                                        .py(px(10.0))
                                        .rounded(px(999.0))
                                        .bg(theme.accent)
                                        .text_color(gpui::rgb(0xffffff))
                                        .text_size(px(12.5))
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .cursor_pointer()
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_mouse_up(
                                            MouseButton::Left,
                                            cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                if (this.mouse_buttons & 1) != 0 {
                                                    this.mouse_buttons &= !1;
                                                    if let Some(ref session) = this.session
                                                        && let Some(pos) = this.hover_pos
                                                        && let Some((rx, ry)) =
                                                            this.map_window_point_to_remote(pos)
                                                    {
                                                        session.send_pointer(
                                                            rx,
                                                            ry,
                                                            this.mouse_buttons,
                                                        );
                                                    }
                                                }
                                                this.download_remote_drag_paths(cx);
                                            }),
                                        )
                                        .child(label),
                                ),
                        )
                    })
                    .when(!visible_toasts.is_empty(), |el| {
                        let theme = &self.theme;
                        el.child(
                            div()
                                .id("file-transfer-toasts")
                                .occlude()
                                .absolute()
                                .bottom(px(14.0))
                                .right(px(14.0))
                                .w(px(300.0))
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .children(visible_toasts.into_iter().map(|rec| {
                                    let tid = rec.id;
                                    let status_line = if let Some(ref err) = rec.error {
                                        err.clone()
                                    } else if rec.finished {
                                        match rec.direction {
                                            FileTransferDirection::Upload => format!(
                                                "Sent to {}",
                                                rec.remote_dest.as_deref().unwrap_or("Mac")
                                            ),
                                            FileTransferDirection::Download => rec
                                                .local_path
                                                .as_ref()
                                                .map(|p| format!("Saved: {}", p.display()))
                                                .unwrap_or_else(|| "Downloaded".to_string()),
                                        }
                                    } else {
                                        let verb = match rec.direction {
                                            FileTransferDirection::Upload => "Sending",
                                            FileTransferDirection::Download => "Downloading",
                                        };
                                        format!("{verb} · {:.0}%", rec.percent)
                                    };
                                    let pct_frac = (rec.percent / 100.0).clamp(0.0, 1.0) as f32;
                                    div()
                                        .id(("ft-toast", tid))
                                        .p(px(10.0))
                                        .rounded(px(10.0))
                                        .bg(theme.card_bg)
                                        .border_1()
                                        .border_color(if rec.error.is_some() {
                                            theme.status_error
                                        } else {
                                            theme.border
                                        })
                                        .flex()
                                        .flex_col()
                                        .gap(px(5.0))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .justify_between()
                                                .gap(px(8.0))
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .overflow_hidden()
                                                        .whitespace_nowrap()
                                                        .truncate()
                                                        .text_size(px(12.0))
                                                        .text_color(theme.text_primary)
                                                        .child(SharedString::from(rec.name)),
                                                )
                                                .child(if !rec.finished {
                                                    div()
                                                        .id(("ft-toast-cancel", tid))
                                                        .px(px(6.0))
                                                        .py(px(1.0))
                                                        .rounded(px(4.0))
                                                        .bg(theme.tab_hover_bg)
                                                        .text_size(px(10.5))
                                                        .text_color(theme.text_secondary)
                                                        .cursor_pointer()
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.cancel_file_transfer(tid, cx);
                                                            },
                                                        ))
                                                        .child("Cancel")
                                                } else {
                                                    div()
                                                        .id(("ft-toast-dismiss", tid))
                                                        .w(px(18.0))
                                                        .h(px(18.0))
                                                        .rounded_full()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .text_color(theme.text_muted)
                                                        .cursor_pointer()
                                                        .hover(|s| {
                                                            s.bg(theme.card_hover_bg)
                                                                .text_color(theme.text_primary)
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                if let Some(r) = this
                                                                    .file_transfers
                                                                    .iter_mut()
                                                                    .find(|r| r.id == tid)
                                                                {
                                                                    r.dismissed_toast = true;
                                                                    cx.notify();
                                                                }
                                                            },
                                                        ))
                                                        .child(
                                                            gpui::svg()
                                                                .path(crate::icons::ICON_CLOSE)
                                                                .size(px(10.0))
                                                                .flex_shrink_0(),
                                                        )
                                                }),
                                        )
                                        .child(
                                            div()
                                                .overflow_hidden()
                                                .whitespace_nowrap()
                                                .truncate()
                                                .text_size(px(11.0))
                                                .text_color(if rec.error.is_some() {
                                                    theme.status_error
                                                } else if rec.finished {
                                                    theme.status_connected
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(SharedString::from(status_line)),
                                        )
                                        .when(!rec.finished, |bar| {
                                            bar.child(
                                                div()
                                                    .w_full()
                                                    .h(px(4.0))
                                                    .rounded_full()
                                                    .bg(theme.input_bg)
                                                    .overflow_hidden()
                                                    .child(
                                                        div()
                                                            .h_full()
                                                            .w(relative(pct_frac))
                                                            .bg(theme.accent),
                                                    ),
                                            )
                                        })
                                })),
                        )
                    })
                    .when(is_fullscreen && self.fullscreen_hud_visible, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top(px(8.0))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(self.render_fullscreen_hud(cx)),
                        )
                    })
                    .when(
                        self.special_keys_open && self.state == ConnectionState::Connected,
                        |el| el.child(self.render_controls_drawer(cx)),
                    )
                    .when(self.server_curtain_active, |el| {
                        let theme = &self.theme;
                        el.child(
                            div()
                                .id("server-curtain-banner")
                                .occlude()
                                .absolute()
                                .top(if is_fullscreen && self.fullscreen_hud_visible {
                                    px(48.0)
                                } else {
                                    px(10.0)
                                })
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .px(px(12.0))
                                        .py(px(5.0))
                                        .rounded(px(999.0))
                                        .bg(theme.chrome_bg)
                                        .border_1()
                                        .border_color(theme.accent)
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .child(
                                            div()
                                                .w(px(7.0))
                                                .h(px(7.0))
                                                .rounded_full()
                                                .bg(theme.accent),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(theme.text_primary)
                                                .child("Curtain Mode · Physical Mac screen locked"),
                                        )
                                        .child(toolbar_pill(
                                            "curtain-banner-unlock",
                                            "Unlock",
                                            true,
                                            theme,
                                            cx.listener(|this, _, _, cx| this.toggle_curtain(cx)),
                                        )),
                                ),
                        )
                    })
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

fn toolbar_pill<F>(
    id: &'static str,
    label: impl Into<SharedString>,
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
        .flex_shrink_0()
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
        .child(label.into())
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
        (mods.platform
            && matches!(
                key,
                "k" | "g" | "t" | "n" | "w" | "q" | "0" | "," | "\\" | "b" | "[" | "]" | "c" | "a" | "l" | "p" | "o"
            ))
            || (mods.control && !mods.platform && key == "tab")
    } else {
        (mods.control && !mods.alt && matches!(key, "k" | "," | "b" | "0" | "tab"))
            || (mods.control
                && mods.shift
                && !mods.alt
                && matches!(key, "g" | "t" | "c" | "a" | "l" | "n" | "w" | "p" | "o"))
            || (mods.alt && key == "f4")
            || key == "f11"
    }
}

/// Custom GPUI `Element` rendering the remote desktop framebuffer and cursor sprite.
/// - macOS: single zero-copy Metal `CVPixelBuffer` (`window.paint_surface`)
/// - Windows/other: incremental 256x256 dirty-tile `RenderImage` quads
struct ScreenCanvasElement {
    view: Entity<ScreenView>,
}

struct ScreenCanvasPrepaint {
    #[cfg(target_os = "macos")]
    viewport: Bounds<Pixels>,
    hitbox: Hitbox,
    cursor_style: CursorStyle,
    #[cfg(target_os = "macos")]
    surface: Option<CFRetained<CVPixelBuffer>>,
    #[cfg(not(target_os = "macos"))]
    tiles: Vec<(Bounds<Pixels>, Bounds<Pixels>, Arc<RenderImage>)>,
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
        self.view.update(cx, |view, cx| {
            // Auto-resize the remote Mac's virtual display (0x1d) to match exact canvas points & Retina scale.
            let avail_w = f32::from(bounds.size.width).max(1.0);
            let avail_h = f32::from(bounds.size.height).max(1.0);
            if view.apple_889
                && view.config.virtual_display
                && view.supports_virtual_display
                && view.state == ConnectionState::Connected
                && avail_w >= 200.0
                && avail_h >= 200.0
            {
                view.schedule_virtual_display_resize(
                    avail_w.floor() as u16,
                    avail_h.floor() as u16,
                    window.scale_factor(),
                    cx,
                );
            }

            // Pull updated framebuffer data ONLY after the first decoded frame arrives and
            // ONLY when the RFB generation counter actually advanced.
            #[cfg(target_os = "macos")]
            let can_use_edr = view.hp_active
                && view.hp_hdr_active
                && view.active_virtual_display == 0
                && view.state == ConnectionState::Connected
                && !view.workspace_overlay_active
                && !view.has_local_overlay_chrome(window)
                && window_supports_edr(window);

            #[cfg(target_os = "macos")]
            if let Some(ref worker) = view.media_worker {
                worker.set_prefer_edr(can_use_edr);
            }

            #[cfg(target_os = "macos")]
            let hp_surface_opt = if view.hp_active {
                view.media_worker
                    .as_ref()
                    .and_then(|w| w.latest_surface_with_gen(view.active_virtual_display))
            } else {
                None
            };

            #[cfg(target_os = "macos")]
            {
                if hp_surface_opt.is_some() {
                    if let Some(ref session) = view.session
                        && let Some(cur) = session.cursor()
                    {
                        update_remote_cursor(view, &cur);
                    }
                } else if view.received_first_frame
                    && let Some(ref session) = view.session
                {
                    let cur_gen = session.generation();
                    if cur_gen != view.last_pulled_gen || view.surface_dirty {
                        view.last_pulled_gen = cur_gen;
                        view.surface_dirty = false;
                        let (fw, fh) = session.dimensions();
                        if fw > 1 && fh > 1 {
                            view.fb_width = fw;
                            view.fb_height = fh;
                            let (sx, sy, sw, sh) = view.active_source_rect();
                            let (fb_w, fb_h, cursor_opt, nv12_us) = view
                                .metal_surface
                                .update_from_session(
                                    session,
                                    sx as u32,
                                    sy as u32,
                                    sw as u32,
                                    sh as u32,
                                );
                            session.profiler().frame_presented(
                                cur_gen,
                                nv12_us,
                                fb_w,
                                fb_h,
                                sw as u32,
                                sh as u32,
                            );
                            if let Some(cur) = cursor_opt {
                                update_remote_cursor(view, &cur);
                            }
                        }
                    }
                }
            }

            #[cfg(not(target_os = "macos"))]
            {
                if view.clear_gpu_tiles_pending {
                    view.clear_gpu_tiles_pending = false;
                    for (_, old) in view.gpu_tiles.drain() {
                        let _ = window.drop_image(old.image);
                    }
                }
                if view.received_first_frame
                    && let Some(ref session) = view.session
                {
                    let cur_gen = session.generation();
                    if cur_gen != view.last_pulled_gen {
                        let t_upload = Instant::now();
                        view.last_pulled_gen = cur_gen;
                        let delta = session.pull_delta();
                        if delta.resized {
                            for (_, old) in view.gpu_tiles.drain() {
                                let _ = window.drop_image(old.image);
                            }
                            view.fb_width = delta.fb_width;
                            view.fb_height = delta.fb_height;
                        }

                        let dirty_count = delta.dirty_tiles.len() as u32;
                        for tile in delta.dirty_tiles {
                            let padded_w = tile.width + tile.border * 2;
                            let padded_h = tile.height + tile.border * 2;
                            if let Some(buf) =
                                image::RgbaImage::from_raw(padded_w, padded_h, tile.bgra)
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
                                        border: tile.border,
                                        image: img,
                                    },
                                ) {
                                    let _ = window.drop_image(old.image);
                                }
                            }
                        }

                        if dirty_count > 0 || delta.resized {
                            let upload_us = t_upload.elapsed().as_micros() as u64;
                            session.profiler().frame_presented_with_tiles(
                                cur_gen,
                                upload_us,
                                dirty_count,
                                delta.fb_width,
                                delta.fb_height,
                                delta.fb_width,
                                delta.fb_height,
                            );
                        }
                        if let Some(cur) = delta.cursor {
                            update_remote_cursor(view, &cur);
                        }
                    }
                }
            }

            let (_src_x, _src_y, src_w, src_h) = view.active_source_rect();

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
                // Snap every tile's four edges to exact shared physical device pixels and map
                // each tile's 1-px neighbor gutter outside `tile_bounds` so D3D11 bilinear
                // filtering samples adjacent real pixels instead of transparent atlas padding.
                let sf = window.scale_factor().max(1.0);
                let visible_clip = viewport.intersect(&bounds);
                let mut tiles = Vec::with_capacity(view.gpu_tiles.len());
                for tile in view.gpu_tiles.values() {
                    let x0 = ((origin_x + ((tile.pixel_x as f32) - _src_x) * scale) * sf).round() / sf;
                    let y0 = ((origin_y + ((tile.pixel_y as f32) - _src_y) * scale) * sf).round() / sf;
                    let x1 = ((origin_x + (((tile.pixel_x + tile.width) as f32) - _src_x) * scale) * sf).round() / sf;
                    let y1 = ((origin_y + (((tile.pixel_y + tile.height) as f32) - _src_y) * scale) * sf).round() / sf;
                    let tw = (x1 - x0).max(0.0);
                    let th = (y1 - y0).max(0.0);
                    let tile_bounds = Bounds::new(point(px(x0), px(y0)), size(px(tw), px(th)));
                    let tile_clip = tile_bounds.intersect(&visible_clip);
                    if tile_clip.size.width <= px(0.0) || tile_clip.size.height <= px(0.0) {
                        continue;
                    }
                    let pad = (tile.border as f32) * scale;
                    let image_bounds = Bounds::new(
                        point(px(x0 - pad), px(y0 - pad)),
                        size(px(tw + 2.0 * pad), px(th + 2.0 * pad)),
                    );
                    tiles.push((tile_clip, image_bounds, Arc::clone(&tile.image)));
                }
                tiles
            };

            let hitbox = window.insert_hitbox(viewport, HitboxBehavior::Normal);

            // Present 10-bit `P010` (`x420`) HDR frames via the native `AVSampleBufferDisplayLayer`
            // when the local display supports EDR and no GPUI overlay covers the canvas. Never pass
            // a non-`420f` surface to GPUI's `window.paint_surface`.
            #[cfg(target_os = "macos")]
            let surface = match hp_surface_opt {
                Some((buf, frame_gen)) if can_use_edr && is_hdr_p010(&buf) => {
                    let presented =
                        view.edr_layer
                            .sync_and_present(window, viewport, true, Some((&buf, frame_gen)));
                    view.edr_active = presented;
                    if presented {
                        None
                    } else {
                        view.metal_surface.current()
                    }
                }
                Some((buf, _)) => {
                    view.edr_layer.hide();
                    view.edr_active = false;
                    if is_sdr_nv12_full_range(&buf) {
                        Some(buf)
                    } else {
                        view.metal_surface.current()
                    }
                }
                None => {
                    view.edr_layer.hide();
                    view.edr_active = false;
                    view.metal_surface.current()
                }
            };

            ScreenCanvasPrepaint {
                #[cfg(target_os = "macos")]
                viewport,
                hitbox,
                cursor_style: view.remote_cursor_style,
                #[cfg(target_os = "macos")]
                surface,
                #[cfg(not(target_os = "macos"))]
                tiles,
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
        window.set_cursor_style(prepaint.cursor_style, &prepaint.hitbox);

        #[cfg(target_os = "macos")]
        if let Some(ref surface) = prepaint.surface {
            window.paint_surface(prepaint.viewport, surface.clone());
        }

        #[cfg(not(target_os = "macos"))]
        for (tile_clip, image_bounds, img) in &prepaint.tiles {
            let _ = window.paint_image(
                *tile_clip,
                *image_bounds,
                Corners::default(),
                Arc::clone(img),
                0,
                false,
            );
        }
    }
}

/// Classify a remote Mac cursor bitmap into the matching native OS hardware `CursorStyle`
/// so the cursor updates instantaneously at 120–240Hz without software-cursor lag.
fn classify_remote_cursor(cur: &blick_rfb::RemoteCursor) -> CursorStyle {
    let w = cur.width as usize;
    let h = cur.height as usize;
    if w == 0 || h == 0 || cur.bgra.len() < w * h * 4 {
        return CursorStyle::Arrow;
    }
    let mut min_x = w;
    let mut max_x = 0usize;
    let mut min_y = h;
    let mut max_y = 0usize;
    let mut opaque = 0usize;
    for y in 0..h {
        let row = y * w * 4;
        for x in 0..w {
            if cur.bgra[row + x * 4 + 3] > 32 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
                opaque += 1;
            }
        }
    }
    if opaque < 8 || max_x < min_x || max_y < min_y {
        return CursorStyle::Arrow;
    }
    let bw = (max_x - min_x + 1) as f32;
    let bh = (max_y - min_y + 1) as f32;
    let hx = (cur.hotspot_x as f32 - min_x as f32) / bw;
    let hy = (cur.hotspot_y as f32 - min_y as f32) / bh;
    let aspect = bw / bh;

    // Top-left hotspot = standard pointer arrow.
    if hx < 0.28 && hy < 0.28 {
        return CursorStyle::Arrow;
    }
    // Centered hotspot covers I-Beam, Resize arrows, and Crosshair.
    if (0.32..=0.68).contains(&hx) && (0.32..=0.68).contains(&hy) {
        if aspect < 0.58 {
            return CursorStyle::IBeam;
        }
        if aspect > 1.35 {
            return CursorStyle::ResizeLeftRight;
        }
        if aspect < 0.78 {
            return CursorStyle::ResizeUpDown;
        }
        let mid_y = (cur.hotspot_y as usize).min(h - 1);
        let mid_x = (cur.hotspot_x as usize).min(w - 1);
        let h_span = (min_x..=max_x)
            .filter(|&x| cur.bgra[(mid_y * w + x) * 4 + 3] > 32)
            .count() as f32;
        let v_span = (min_y..=max_y)
            .filter(|&y| cur.bgra[(y * w + mid_x) * 4 + 3] > 32)
            .count() as f32;
        if h_span / bw > 0.72 && v_span / bh > 0.72 && (opaque as f32) / (bw * bh) < 0.35 {
            return CursorStyle::Crosshair;
        }
        return CursorStyle::OpenHand;
    }
    // Upper-center hotspot (index finger tip) = pointing hand.
    if (0.25..=0.60).contains(&hx) && hy < 0.32 {
        return CursorStyle::PointingHand;
    }
    CursorStyle::Arrow
}

fn update_remote_cursor(view: &mut ScreenView, cur: &blick_rfb::RemoteCursor) {
    if view.remote_cursor_gen == cur.generation {
        return;
    }
    view.remote_cursor_gen = cur.generation;
    view.remote_cursor_style = classify_remote_cursor(cur);
}

/// Map a window pixel point into remote framebuffer coordinates.
///
/// When `allow_outside` is `false` (hovering / clicking without an active drag), points outside
/// `viewport` (e.g. inside black letterbox/pillarbox margins or moving up toward the Windows
/// titlebar / Close button) return `None` so they never clamp into a macOS Hot Corner.
fn map_viewport_point_to_remote(
    pos: Point<Pixels>,
    viewport: Bounds<Pixels>,
    source_rect: (f32, f32, f32, f32),
    fb_width: u32,
    fb_height: u32,
    allow_outside: bool,
) -> Option<(u16, u16)> {
    if fb_width == 0 || fb_height == 0 {
        return None;
    }
    let vw = f32::from(viewport.size.width);
    let vh = f32::from(viewport.size.height);
    if vw <= 1.0 || vh <= 1.0 {
        return None;
    }
    if !allow_outside && !viewport.contains(&pos) {
        return None;
    }
    let rel_x = ((f32::from(pos.x) - f32::from(viewport.origin.x)) / vw).clamp(0.0, 1.0);
    let rel_y = ((f32::from(pos.y) - f32::from(viewport.origin.y)) / vh).clamp(0.0, 1.0);
    let (sx, sy, sw, sh) = source_rect;
    let rx = (sx + rel_x * (sw - 1.0).max(0.0))
        .clamp(0.0, fb_width.saturating_sub(1) as f32)
        .round() as u16;
    let ry = (sy + rel_y * (sh - 1.0).max(0.0))
        .clamp(0.0, fb_height.saturating_sub(1) as f32)
        .round() as u16;
    Some((rx, ry))
}

/// Outcome of checking whether a hover move past the bottom edge of the viewport is a Dock sweep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BottomEdgeSweep {
    /// Cursor just transitioned from inside the viewport across the bottom edge between the corners:
    /// flush the clamped bottom-row coordinate immediately so fast downward flicks open the Dock.
    SnapNow(u16, u16),
    /// Cursor is resting or sliding along the narrow bottom border strip just below the viewport
    /// (e.g. Windows 1-px window border): coalesce normally at the bottom pixel row.
    SlideCoalesced(u16, u16),
}

/// Detect a downward hover sweep exiting the bottom edge of `viewport` between the bottom corners
/// (reaching for macOS's auto-hiding Dock) while still protecting bottom-left and bottom-right
/// Hot Corners (`48 px` inset on each side).
fn map_bottom_edge_dock_sweep(
    pos: Point<Pixels>,
    prev_pos: Option<Point<Pixels>>,
    viewport: Bounds<Pixels>,
    source_rect: (f32, f32, f32, f32),
    fb_width: u32,
    fb_height: u32,
) -> Option<BottomEdgeSweep> {
    if fb_width == 0 || fb_height == 0 {
        return None;
    }
    let vw = f32::from(viewport.size.width);
    let vh = f32::from(viewport.size.height);
    if vw <= 1.0 || vh <= 1.0 {
        return None;
    }
    let left = f32::from(viewport.origin.x);
    let right = left + vw;
    let bottom = f32::from(viewport.origin.y) + vh;
    let px_x = f32::from(pos.x);
    let px_y = f32::from(pos.y);

    if px_y < bottom {
        return None;
    }
    let corner_guard = 48.0_f32.min(vw * 0.15);
    if px_x < left + corner_guard || px_x > right - corner_guard {
        return None;
    }

    let rel_x = ((px_x - left) / vw).clamp(0.0, 1.0);
    let (sx, sy, sw, sh) = source_rect;
    let rx = (sx + rel_x * (sw - 1.0).max(0.0))
        .clamp(0.0, fb_width.saturating_sub(1) as f32)
        .round() as u16;
    let ry = (sy + (sh - 1.0).max(0.0))
        .clamp(0.0, fb_height.saturating_sub(1) as f32)
        .round() as u16;

    if prev_pos.is_some_and(|p| viewport.contains(&p)) {
        Some(BottomEdgeSweep::SnapNow(rx, ry))
    } else if (px_y - bottom) <= 8.0 {
        Some(BottomEdgeSweep::SlideCoalesced(rx, ry))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outside_viewport_hover_does_not_clamp_into_macos_hot_corner() {
        // Super-ultrawide window (5120x1400) with centered 3840x1350 remote Mac canvas:
        // left/right pillarboxes sit outside x=[640..4480], titlebar sits above y=36.
        let vp = Bounds::new(point(px(640.0), px(36.0)), size(px(3840.0), px(1350.0)));
        let src = (0.0, 0.0, 3840.0, 1350.0);

        // Moving into the right pillarbox and up toward Windows Close (5100, 10) while hovering
        // MUST return None instead of clamping to macOS top-right Hot Corner (3839, 0).
        assert_eq!(
            map_viewport_point_to_remote(point(px(5100.0), px(10.0)), vp, src, 3840, 1350, false),
            None
        );
        assert_eq!(
            map_viewport_point_to_remote(point(px(4600.0), px(500.0)), vp, src, 3840, 1350, false),
            None
        );

        // Hovering inside the canvas maps accurately.
        assert_eq!(
            map_viewport_point_to_remote(point(px(2560.0), px(711.0)), vp, src, 3840, 1350, false),
            Some((1920, 675))
        );

        // Active drag (`allow_outside = true`) still clamps cleanly to the remote edge.
        assert_eq!(
            map_viewport_point_to_remote(point(px(5100.0), px(10.0)), vp, src, 3840, 1350, true),
            Some((3839, 0))
        );
    }

    #[test]
    fn pointer_coalescer_flushes_final_resting_dock_hover_position() {
        let t0 = Instant::now();
        let mut pc = PointerCoalescer::new(Duration::from_millis(8), t0);

        // t=0ms: cursor sweeps over Fork (x=1500) -> sent immediately.
        assert_eq!(
            pc.on_move(t0, 1500, 1320, 0),
            PointerAction::SendNow(1500, 1320, 0)
        );
        // t=2ms, t=4ms: cursor moves onto Sublime Text (x=1660) and STOPS within 8ms window.
        assert_eq!(
            pc.on_move(t0 + Duration::from_millis(2), 1580, 1320, 0),
            PointerAction::ScheduleFlush(Duration::from_millis(6))
        );
        assert_eq!(
            pc.on_move(t0 + Duration::from_millis(4), 1660, 1320, 0),
            PointerAction::ScheduleFlush(Duration::from_millis(4))
        );

        // Trailing flush at t=8ms MUST deliver the exact final resting position (Sublime Text).
        assert_eq!(
            pc.on_flush(t0 + Duration::from_millis(8), 0),
            Some((1660, 1320, 0))
        );
        // Second flush without movement is a no-op.
        assert_eq!(pc.on_flush(t0 + Duration::from_millis(16), 0), None);
        // Duplicate coordinate after interval is deduplicated.
        assert_eq!(
            pc.on_move(t0 + Duration::from_millis(20), 1660, 1320, 0),
            PointerAction::Noop
        );
    }

    #[test]
    fn pointer_coalescer_cancels_pending_move_on_viewport_exit_and_click() {
        let t0 = Instant::now();
        let mut pc = PointerCoalescer::new(Duration::from_millis(8), t0);

        assert_eq!(
            pc.on_move(t0, 3800, 100, 0),
            PointerAction::SendNow(3800, 100, 0)
        );
        // Pending move near edge, then cursor exits viewport into black pillarbox -> cancelled!
        assert!(matches!(
            pc.on_move(t0 + Duration::from_millis(2), 3835, 10, 0),
            PointerAction::ScheduleFlush(_)
        ));
        pc.cancel_pending();
        assert_eq!(pc.on_flush(t0 + Duration::from_millis(8), 0), None);

        // Click cancels any pending hover and sends immediately at exact click coordinates.
        assert!(matches!(
            pc.on_move(t0 + Duration::from_millis(10), 1000, 500, 0),
            PointerAction::SendNow(1000, 500, 0)
        ));
        assert!(matches!(
            pc.on_move(t0 + Duration::from_millis(12), 1010, 500, 0),
            PointerAction::ScheduleFlush(_)
        ));
        assert_eq!(
            pc.on_button(t0 + Duration::from_millis(13), 1012, 502, 1),
            Some((1012, 502, 1))
        );
        assert_eq!(pc.on_flush(t0 + Duration::from_millis(20), 1), None);
    }

    #[test]
    fn stage_viewport_points_subtracts_chrome_and_manual_borders_exactly() {
        // Windows windowed frame with sidebar open (rail=76, titlebar=40, stage borders=1+1,
        // manual outer border=2+2): 1251 - 43 = 1208, matching live Windows canvas bounds.
        assert_eq!(
            compute_stage_viewport_points(2011.0, 1251.0, 40.0, 76.0, true, true, true),
            (1932, 1208)
        );
        // Fractional viewport height floors instead of rounding up so Native never clips 1 px.
        assert_eq!(
            compute_stage_viewport_points(2011.8, 1251.9, 40.0, 76.0, true, true, true),
            (1932, 1208)
        );
        // macOS / maximized Windows has no manual outer border (only titlebar+1 and rail+1).
        assert_eq!(
            compute_stage_viewport_points(2000.0, 1200.0, 40.0, 76.0, true, true, false),
            (1923, 1159)
        );
        // Fullscreen hides titlebar, rail, and manual border completely.
        assert_eq!(
            compute_stage_viewport_points(2560.0, 1440.0, 40.0, 76.0, false, false, false),
            (2560, 1440)
        );
    }

    #[test]
    fn virtual_display_resize_shrinks_small_overflow_without_looping() {
        // 3 px overflow (1974x1210 requested vs 1971x1207 actual canvas): MUST trigger a shrink
        // even though |diff| < 8 so the bottom Dock-trigger pixel row is never clipped in Native.
        assert!(should_request_virtual_display_resize(
            Some((1974, 1210, 1)),
            1971,
            1207,
            1.0
        ));
        // Once updated to (1971, 1207), re-checking the same or even-equivalent (1970, 1206)
        // bounds is a no-op (zero resize loop).
        assert!(!should_request_virtual_display_resize(
            Some((1971, 1207, 1)),
            1971,
            1207,
            1.0
        ));
        assert!(!should_request_virtual_display_resize(
            Some((1971, 1207, 1)),
            1970,
            1206,
            1.0
        ));
        // Small non-overflowing growth (e.g. +4 px) still respects the 8-point hysteresis.
        assert!(!should_request_virtual_display_resize(
            Some((1932, 1208, 1)),
            1936,
            1210,
            1.0
        ));
        // Large growth (>= 8 px) resizes normally.
        assert!(should_request_virtual_display_resize(
            Some((1932, 1208, 1)),
            1940,
            1208,
            1.0
        ));
    }

    #[test]
    fn bottom_edge_dock_sweep_snaps_between_corners_and_protects_hot_corners() {
        let vp = Bounds::new(point(px(77.0), px(41.0)), size(px(1932.0), px(1208.0)));
        let src = (0.0, 0.0, 1932.0, 1208.0);
        let inside = Some(point(px(1000.0), px(1235.0)));

        // Fast downward sweep from inside viewport past bottom edge -> SnapNow at y = 1207.
        assert_eq!(
            map_bottom_edge_dock_sweep(
                point(px(1000.0), px(1265.0)),
                inside,
                vp,
                src,
                1932,
                1208
            ),
            Some(BottomEdgeSweep::SnapNow(923, 1207))
        );

        // Resting/sliding on the 1 px Windows frame border just below viewport -> SlideCoalesced.
        let on_border = Some(point(px(1000.0), px(1250.0)));
        assert_eq!(
            map_bottom_edge_dock_sweep(
                point(px(1100.0), px(1250.0)),
                on_border,
                vp,
                src,
                1932,
                1208
            ),
            Some(BottomEdgeSweep::SlideCoalesced(1022, 1207))
        );

        // Moving deep below the viewport after already exiting -> ignored.
        assert_eq!(
            map_bottom_edge_dock_sweep(
                point(px(1100.0), px(1280.0)),
                on_border,
                vp,
                src,
                1932,
                1208
            ),
            None
        );

        // Bottom-left and bottom-right corner zones stay protected against Hot Corners.
        assert_eq!(
            map_bottom_edge_dock_sweep(point(px(90.0), px(1255.0)), inside, vp, src, 1932, 1208),
            None
        );
        assert_eq!(
            map_bottom_edge_dock_sweep(
                point(px(1995.0), px(1255.0)),
                inside,
                vp,
                src,
                1932,
                1208
            ),
            None
        );

        // Top exit (titlebar / Close button) -> ignored.
        assert_eq!(
            map_bottom_edge_dock_sweep(point(px(1000.0), px(10.0)), inside, vp, src, 1932, 1208),
            None
        );
    }
}
