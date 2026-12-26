//! Pure-Rust RFB 3.8 / 3.889 client engine with Apple Remote Desktop (ARD) authentication,
//! multi-encoding framebuffer decoders, dirty-tile tracking, and macOS/Windows input translation.

#![forbid(unsafe_code)]

pub mod apple_adaptive;
pub mod apple_media;
pub mod apple_proto;
pub mod auth;
pub mod client;
pub mod decoder;
pub mod file_copy;
pub mod framebuffer;
pub mod keysym;
pub mod profiler;
pub mod record;
pub mod rsa_auth;
pub mod srp;

use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use parking_lot::Mutex;
use thiserror::Error;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use zeroize::Zeroize;

pub use apple_media::{EncodedAudioFrame, EncodedVideoFrame, MediaCodec};
pub use apple_proto::{
    ClipboardContent, ClipboardImageFormat, KeyboardInputSource, RemoteDragPayload,
    VirtualDisplaySpec,
};
pub use file_copy::FileTransferDirection;
pub use framebuffer::{
    DirtyRect, DirtyTile, FrameDelta, Framebuffer, RemoteCursor, RemoteScreen, TILE_SIZE,
};
pub use keysym::{
    ModifierState, char_to_keysym, gpui_key_to_keysym, gpui_key_to_keysym_for_mode,
    gpui_key_to_mac_keycode, keysym_to_mac_keycode, mac_keycode, x11,
};
pub use profiler::SessionProfiler;
pub use rsa_auth::{normalize_rsa_fingerprint, short_rsa_fingerprint};

/// Quality / compression profile negotiated with the remote Mac.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QualityProfile {
    #[default]
    Auto,
    LanCrisp,
    VpnBalanced,
    LowBandwidth,
}

impl QualityProfile {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::LanCrisp => "LAN Crisp",
            Self::VpnBalanced => "VPN Balanced",
            Self::LowBandwidth => "Low Bandwidth",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Auto => Self::LanCrisp,
            Self::LanCrisp => Self::VpnBalanced,
            Self::VpnBalanced => Self::LowBandwidth,
            Self::LowBandwidth => Self::Auto,
        }
    }
}

/// Errors produced by the RFB / ARD client engine.
#[derive(Debug, Error)]
pub enum RfbError {
    #[error("connection timed out while connecting to {0}")]
    Timeout(String),
    #[error("network I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("authentication failed: {0}")]
    AuthFailed(String),
    #[error("RSA host key mismatch for {host} (expected {expected}, got {actual})")]
    HostKeyMismatch {
        host: String,
        expected: String,
        actual: String,
    },
    #[error("RFB protocol error: {0}")]
    Protocol(String),
    #[error("unsupported RFB encoding {0}")]
    UnsupportedEncoding(i32),
    #[error("cryptographic error: {0}")]
    Crypto(String),
}

/// Parameters required to open an RFB / ARD session.
#[derive(Clone)]
pub struct ConnectionConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub quality: QualityProfile,
    pub observe_only: bool,
    pub allow_no_auth: bool,
    /// When true and supported by the remote Mac (`0x1d`), create a native virtual display
    /// sized to match this window's exact logical points & Retina density.
    pub virtual_display: bool,
    /// Optional initial canvas viewport `(width_points, height_points, scale_factor)`.
    pub initial_viewport: Option<(u16, u16, f32)>,
    /// When true on Apple `003.889` with a virtual display, negotiate High Performance
    /// 60 fps hardware video + audio over encrypted UDP SRTP (`1010` / `0x1c`).
    pub high_performance: bool,
    /// Preferred video codec for High Performance mode (`Hevc` on macOS, `H264` on Windows).
    pub preferred_media_codec: MediaCodec,
    /// When true with a virtual display, request 10-bit HDR mode (`DISPLAY_MODE_FLAG_HDR`)
    /// in `SetDisplayConfiguration` (`0x1d`).
    pub hdr: bool,
    /// Number of virtual displays to request via `0x1d` (`1` or `2`).
    pub virtual_display_count: u8,
    /// When true, request Ask-for-Permission guest access (`DHAskUser` Type `31`/`32`) instead of
    /// password authentication. No macOS password is required.
    pub ask_for_permission: bool,
    /// Optional requester display name sent in `DHAskUser` (`31`/`32`); falls back to `username`.
    pub requester_name: Option<String>,
    /// Optional pinned SHA-256 fingerprint of the remote Mac's Security Type `33` RSA host key
    /// (colon-hex). When set, connection aborts before sending credentials if the key mismatches.
    pub expected_rsa_fingerprint: Option<String>,
}

impl ConnectionConfig {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    ) -> Self {
        let preferred_media_codec = if cfg!(target_os = "macos") {
            MediaCodec::Hevc
        } else {
            MediaCodec::H264
        };
        Self {
            host: host.into(),
            port,
            username,
            password,
            quality: QualityProfile::Auto,
            observe_only: false,
            allow_no_auth: false,
            virtual_display: false,
            initial_viewport: None,
            high_performance: false,
            preferred_media_codec,
            hdr: false,
            virtual_display_count: 1,
            ask_for_permission: false,
            requester_name: None,
            expected_rsa_fingerprint: None,
        }
    }
}

impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("has_username", &self.username.is_some())
            .field("has_password", &self.password.is_some())
            .field("quality", &self.quality)
            .field("observe_only", &self.observe_only)
            .finish()
    }
}

impl Drop for ConnectionConfig {
    fn drop(&mut self) {
        if let Some(ref mut u) = self.username {
            u.zeroize();
        }
        if let Some(ref mut p) = self.password {
            p.zeroize();
        }
        if let Some(ref mut r) = self.requester_name {
            r.zeroize();
        }
    }
}

/// Commands sent from the UI thread to the background RFB I/O task.
#[derive(Debug, Clone)]
pub enum RfbCommand {
    Pointer {
        x: u16,
        y: u16,
        buttons: u8,
    },
    Scroll {
        dx_points: i32,
        dy_points: i32,
        x: u16,
        y: u16,
        continuous: bool,
        scroll_phase: u32,
        momentum_phase: u32,
    },
    Pinch {
        magnification: f64,
        x: u16,
        y: u16,
        phase: u64,
    },
    Key {
        keysym: u32,
        down: bool,
        mac_keycode: Option<u16>,
    },
    SetKeyboardInputSource(String),
    /// Engage or release server-side Apple `0x0c` Curtain Mode (blanks physical Mac displays).
    SetCurtainMode {
        enabled: bool,
        message: Option<String>,
    },
    Clipboard(String),
    ClipboardImagePng(Vec<u8>),
    RequestFullRefresh,
    SetQuality(QualityProfile),
    SetObserveOnly(bool),
    SelectDisplay(Option<u32>),
    /// Resize the active Apple `003.889` virtual display to match local window points & scale.
    ResizeVirtualDisplay {
        width_points: u16,
        height_points: u16,
        scale_factor: f32,
    },
    /// Enable or disable High Performance 60 fps SRTP video + audio streaming (`1010`).
    SetHighPerformance(bool),
    /// Enable or disable 10-bit HDR on virtual displays (`0x1d` mode flag bit 0).
    SetHdr(bool),
    /// Change the number of virtual displays (`1` or `2`) requested via `0x1d`.
    SetVirtualDisplayCount(u8),
    /// Upload a local file or directory over native Apple `0x22` File Copy into `remote_dest_dir`.
    UploadPath {
        transfer_id: u32,
        local_path: PathBuf,
        remote_dest_dir: String,
    },
    /// Download a remote file or directory over native Apple `0x22` File Copy into `local_dest_dir`.
    DownloadPath {
        transfer_id: u32,
        remote_path: String,
        local_dest_dir: PathBuf,
    },
    /// Cancel an active native Apple `0x22` file transfer.
    CancelFileTransfer(u32),
    /// Start a window-aware Apple `0x20` (`DropEvent`) drag session on the remote Mac with
    /// local `file:///...` URLs; the remote Mac replies via `0x1e` with the target drop folder.
    StartRemoteDrag {
        drag_id: u32,
        file_urls: Vec<String>,
    },
    /// Cancel an active Apple `0x20` (`DropEvent`) drag session on the remote Mac.
    CancelRemoteDrag(u32),
    /// Query the remote Mac's active drag pasteboard (`0x0e` `DragEvent` -> `0x20` `ServerSentDrag`).
    QueryRemoteDrag(u32),
    /// Show or hide the Observe-mode Assist Cursor highlight (`0x16` `AssistCursor`).
    AssistCursor {
        enabled: bool,
        x: u16,
        y: u16,
        flags: u32,
    },
    /// Send a raw HID report (`0x26` `HIDReport`) for a target display on `RFB 003.889`.
    HidReport {
        display_id: u32,
        report: Vec<u8>,
    },
    Disconnect,
}

/// Periodic performance counters emitted by an active RFB session.
#[derive(Debug, Clone, Copy)]
pub struct SessionStats {
    pub fps: u32,
    pub rects_per_sec: u32,
    pub frame_ms: u32,
    pub encoding: &'static str,
}

impl Default for SessionStats {
    fn default() -> Self {
        Self {
            fps: 0,
            rects_per_sec: 0,
            frame_ms: 0,
            encoding: "Init",
        }
    }
}

/// Events pushed from the background RFB I/O task to the UI.
#[derive(Debug, Clone)]
pub enum RfbEvent {
    Status(String),
    Connected {
        desktop_name: String,
        width: u32,
        height: u32,
        server_is_apple: bool,
        apple_889: bool,
        encrypted: bool,
        supports_virtual_display: bool,
        supports_file_copy: bool,
        supports_keyboard_sync: bool,
        supports_curtain: bool,
        supports_drag_drop: bool,
        supports_assist_cursor: bool,
        supports_hid_report: bool,
        /// SHA-256 colon-hex fingerprint of the remote Mac's Security Type `33` RSA host key,
        /// when authenticated via RSA-Protected SRP.
        host_rsa_fingerprint: Option<String>,
    },
    /// Remote Mac presented a Security Type `33` RSA host key that does not match the pinned
    /// fingerprint in `ConnectionConfig::expected_rsa_fingerprint`. Connection aborted before
    /// sending any credentials.
    HostKeyMismatch {
        expected: String,
        actual: String,
    },
    KeyboardInputSourceChanged {
        input_source_id: String,
        flags: u32,
    },
    DisplayModeChanged {
        on_virtual_display: bool,
        density: f32,
    },
    DesktopResized {
        width: u32,
        height: u32,
    },
    ScreensChanged(Vec<RemoteScreen>),
    FrameUpdated,
    ClipboardText(String),
    ClipboardImagePng(Vec<u8>),
    Bell,
    Stats(SessionStats),
    MediaStreamActive {
        codec: MediaCodec,
        hdr: bool,
        video_streams: u8,
    },
    MediaVideoFrame(EncodedVideoFrame),
    MediaAudioFrame(EncodedAudioFrame),
    MediaStreamFallback(String),
    FileTransferProgress {
        transfer_id: u32,
        direction: FileTransferDirection,
        name: String,
        bytes_done: u64,
        total_bytes: u64,
        percent: f64,
    },
    FileTransferCompleted {
        transfer_id: u32,
        direction: FileTransferDirection,
        final_name: String,
        local_path: Option<PathBuf>,
        error: Option<String>,
    },
    /// Inbound Apple `0x20` (`ServerSentDrag`): remote Mac started dragging items (or ended
    /// the drag when `file_paths` is empty).
    RemoteDragReceived(RemoteDragPayload),
    /// Inbound Apple `0x1e` (`FILE_DROP_DESTINATION`): remote Mac accepted a window-aware drop
    /// and wants the viewer to upload the dragged files into `dest_path` over `0x22` File Copy.
    RemoteDropDestination {
        session_id: u32,
        dest_path: String,
    },
    Error(String),
    Disconnected,
}

/// Cloneable handle for updating a session's [`Framebuffer`] directly from background
/// hardware video decode threads without exposing internal mutex types.
#[derive(Clone)]
pub struct FramebufferHandle {
    fb: Arc<Mutex<Framebuffer>>,
}

impl FramebufferHandle {
    /// Ensure the framebuffer is `(width, height)` and invoke `f` to write dirty BGRA tiles in place.
    pub fn update_bgra_tiles(
        &self,
        width: u32,
        height: u32,
        f: impl FnOnce(&mut [u8], u32, u32, &mut [bool], u32, u32, bool) -> bool,
    ) -> bool {
        self.fb.lock().update_bgra_tiles(width, height, f)
    }
}

/// Handle to a running background RFB session.
pub struct RfbSession {
    fb: Arc<Mutex<Framebuffer>>,
    fb_gen: Arc<AtomicU64>,
    cmd_tx: mpsc::UnboundedSender<RfbCommand>,
    profiler: Arc<SessionProfiler>,
    next_transfer_id: AtomicU32,
    next_drag_id: AtomicU32,
}

impl RfbSession {
    /// Spawn a new RFB / ARD session on the shared background Tokio runtime.
    pub fn connect(config: ConnectionConfig) -> (Self, mpsc::UnboundedReceiver<RfbEvent>) {
        let fb_gen = Arc::new(AtomicU64::new(0));
        let fb = Arc::new(Mutex::new(Framebuffer::with_shared_gen(
            1,
            1,
            Arc::clone(&fb_gen),
        )));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let profiler = Arc::new(SessionProfiler::start(&format!(
            "{}:{}",
            config.host, config.port
        )));

        let fb_bg = Arc::clone(&fb);
        let prof_bg = Arc::clone(&profiler);
        shared_runtime().spawn(async move {
            client::run_session(config, fb_bg, cmd_rx, event_tx, prof_bg).await;
        });

        (
            Self {
                fb,
                fb_gen,
                cmd_tx,
                profiler,
                next_transfer_id: AtomicU32::new(1),
                next_drag_id: AtomicU32::new(1),
            },
            event_rx,
        )
    }

    /// Access the session's flight-recorder profiler (for UI presentation & input instrumentation).
    pub fn profiler(&self) -> &Arc<SessionProfiler> {
        &self.profiler
    }

    /// Lock-free generation counter bumped whenever the framebuffer or cursor changes.
    pub fn generation(&self) -> u64 {
        self.fb_gen.load(Ordering::Acquire)
    }

    /// Pull all dirty tiles and cursor updates since the previous call.
    pub fn pull_delta(&self) -> FrameDelta {
        self.fb.lock().pull_delta()
    }

    /// Drain dirty horizontal bands for double-buffer `slot_idx` (`0` or `1`) and invoke `f`
    /// with the locked raw BGRA pixel slice, framebuffer dimensions, clamped crop origin `(sx, sy)`,
    /// and coalesced even-aligned dirty rectangles in crop coordinates.
    ///
    /// Returns `(fb_width, fb_height, cursor, result)`.
    #[allow(clippy::too_many_arguments)]
    pub fn with_dirty_crop_bgra<R>(
        &self,
        slot_idx: usize,
        force_full: bool,
        src_x: u32,
        src_y: u32,
        dst_w: u32,
        dst_h: u32,
        f: impl FnOnce(&[u8], usize, usize, usize, &[DirtyRect]) -> R,
    ) -> (u32, u32, Option<RemoteCursor>, R) {
        let mut guard = self.fb.lock();
        let mut rects = Vec::with_capacity(8);
        let (sx, sy, _w, _h) = guard.take_dirty_crop_rects(
            slot_idx, force_full, src_x, src_y, dst_w, dst_h, &mut rects,
        );
        let fw = guard.width();
        let fh = guard.height();
        let res = f(guard.pixels(), fw as usize, sx, sy, &rects);
        (fw, fh, guard.cursor(), res)
    }

    /// Incrementally convert ONLY the dirty sub-rectangle for double-buffered surface slot
    /// `slot_idx` (`0` or `1`) into caller-provided BT.601 full-range NV12 planes.
    ///
    /// Returns `(fb_width, fb_height, cursor, converted_pixels)`.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_dirty_crop_to_nv12(
        &self,
        slot_idx: usize,
        force_full: bool,
        src_x: u32,
        src_y: u32,
        dst_w: u32,
        dst_h: u32,
        y_plane: &mut [u8],
        y_stride: usize,
        uv_plane: &mut [u8],
        uv_stride: usize,
    ) -> (u32, u32, Option<RemoteCursor>, u64) {
        let mut guard = self.fb.lock();
        let pixels = guard.copy_dirty_crop_to_nv12(
            slot_idx, force_full, src_x, src_y, dst_w, dst_h, y_plane, y_stride, uv_plane,
            uv_stride,
        );
        (guard.width(), guard.height(), guard.cursor(), pixels)
    }

    /// Copy a crop of the current framebuffer into caller-provided BT.601 full-range NV12 planes.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_crop_to_nv12(
        &self,
        src_x: u32,
        src_y: u32,
        dst_w: u32,
        dst_h: u32,
        y_plane: &mut [u8],
        y_stride: usize,
        uv_plane: &mut [u8],
        uv_stride: usize,
    ) -> (u32, u32, Option<RemoteCursor>) {
        let guard = self.fb.lock();
        guard.copy_crop_to_nv12(src_x, src_y, dst_w, dst_h, y_plane, y_stride, uv_plane, uv_stride);
        (guard.width(), guard.height(), guard.cursor())
    }

    /// Snapshot the current remote cursor sprite (if any).
    pub fn cursor(&self) -> Option<RemoteCursor> {
        self.fb.lock().cursor()
    }

    /// Extract a downscaled BGRA8888 thumbnail for lightweight Observe grid previews.
    pub fn thumbnail_bgra(&self, max_w: u32, max_h: u32) -> Option<(u32, u32, Vec<u8>, u64)> {
        self.fb.lock().thumbnail_bgra(max_w, max_h)
    }

    /// Replace the framebuffer with a decoded full-frame BGRA image, marking only changed
    /// 256x256 tiles dirty for minimal GPU uploads.
    pub fn replace_bgra_diff(&self, width: u32, height: u32, bgra: &[u8]) {
        self.fb.lock().replace_bgra_diff(width, height, bgra);
    }

    /// Directly update changed BGRA tiles inside the framebuffer in place.
    pub fn update_bgra_tiles(
        &self,
        width: u32,
        height: u32,
        f: impl FnOnce(&mut [u8], u32, u32, &mut [bool], u32, u32, bool) -> bool,
    ) -> bool {
        self.fb.lock().update_bgra_tiles(width, height, f)
    }

    /// Return a cloneable [`FramebufferHandle`] for zero-copy background tile writers.
    pub fn framebuffer_handle(&self) -> FramebufferHandle {
        FramebufferHandle {
            fb: Arc::clone(&self.fb),
        }
    }

    /// Return a `Send + 'static` closure that writes full-frame BGRA images directly into this
    /// session's framebuffer from a background hardware video decoder thread.
    pub fn bgra_diff_writer(&self) -> impl Fn(u32, u32, &[u8]) + Send + 'static {
        let fb = Arc::clone(&self.fb);
        move |w, h, bgra| {
            fb.lock().replace_bgra_diff(w, h, bgra);
        }
    }

    /// Force all tiles to be re-uploaded on the next pull (e.g. after re-mounting a view).
    pub fn mark_all_dirty(&self) {
        self.fb.lock().mark_all_dirty();
    }

    /// Current framebuffer dimensions `(width, height)`.
    pub fn dimensions(&self) -> (u32, u32) {
        let guard = self.fb.lock();
        (guard.width(), guard.height())
    }

    /// Remote screens reported by `ExtendedDesktopSize`.
    pub fn screens(&self) -> Vec<RemoteScreen> {
        self.fb.lock().screens().to_vec()
    }

    /// Send a pointer move or button change event.
    pub fn send_pointer(&self, x: u16, y: u16, buttons: u8) {
        let _ = self.cmd_tx.send(RfbCommand::Pointer { x, y, buttons });
    }

    /// Send a smooth scroll event (uses Apple `0x17` scroll-wheel on `003.889`, wheel bits on `003.008`).
    pub fn send_scroll(&self, dx_points: i32, dy_points: i32, x: u16, y: u16, continuous: bool) {
        self.send_scroll_with_phase(dx_points, dy_points, x, y, continuous, 0, 0);
    }

    /// Send a smooth scroll event with CoreGraphics trackpad scroll & momentum phases (`0x17`, kind 11).
    #[allow(clippy::too_many_arguments)]
    pub fn send_scroll_with_phase(
        &self,
        dx_points: i32,
        dy_points: i32,
        x: u16,
        y: u16,
        continuous: bool,
        scroll_phase: u32,
        momentum_phase: u32,
    ) {
        let _ = self.cmd_tx.send(RfbCommand::Scroll {
            dx_points,
            dy_points,
            x,
            y,
            continuous,
            scroll_phase,
            momentum_phase,
        });
    }

    /// Send a trackpad pinch-to-zoom / magnify gesture (`0x17`, version 2, kind 3).
    pub fn send_pinch(&self, magnification: f64, x: u16, y: u16, phase: u64) {
        let _ = self.cmd_tx.send(RfbCommand::Pinch {
            magnification,
            x,
            y,
            phase,
        });
    }

    /// Ask an Apple `003.889` Mac to switch physical display (`None` = combined all displays).
    pub fn select_display(&self, display_id: Option<u32>) {
        let _ = self.cmd_tx.send(RfbCommand::SelectDisplay(display_id));
    }

    /// Resize the remote Mac's virtual display to match the local canvas points & Retina scale.
    pub fn resize_virtual_display(&self, width_points: u16, height_points: u16, scale_factor: f32) {
        let _ = self.cmd_tx.send(RfbCommand::ResizeVirtualDisplay {
            width_points,
            height_points,
            scale_factor,
        });
    }

    /// Send a single RFB key press/release event, automatically supplying a macOS hardware
    /// `CGKeyCode` for layout-invariant modifier, navigation, editing, and function keys.
    pub fn send_key(&self, keysym: u32, down: bool) {
        self.send_key_with_keycode(keysym, keysym_to_mac_keycode(keysym), down);
    }

    /// Send a key press/release with an explicit optional macOS Carbon `CGKeyCode` for
    /// Apple `0x17` (`kind = 12`) hardware key delivery.
    pub fn send_key_with_keycode(&self, keysym: u32, mac_keycode: Option<u16>, down: bool) {
        let _ = self.cmd_tx.send(RfbCommand::Key {
            keysym,
            down,
            mac_keycode,
        });
    }

    /// Switch the remote Mac's active TIS keyboard input source (`0x1a`, e.g. `"com.apple.keylayout.Swedish-Pro"`).
    pub fn set_keyboard_input_source(&self, input_source_id: impl Into<String>) {
        let _ = self
            .cmd_tx
            .send(RfbCommand::SetKeyboardInputSource(input_source_id.into()));
    }

    /// Engage or release server-side macOS Curtain Mode (`0x0c`), blanking the remote Mac's
    /// physical display(s) with an optional lock-screen message while keeping the session live.
    pub fn set_curtain_mode(&self, enabled: bool, message: Option<String>) {
        let _ = self.cmd_tx.send(RfbCommand::SetCurtainMode {
            enabled,
            message,
        });
    }

    /// Send a full chord (e.g. `Cmd+Option+Esc` or `Ctrl+Cmd+Q`) atomically.
    pub fn send_key_chord(&self, keysyms: &[u32]) {
        for &ks in keysyms {
            self.send_key(ks, true);
        }
        for &ks in keysyms.iter().rev() {
            self.send_key(ks, false);
        }
    }

    /// Send UTF-8/Latin-1 clipboard text to the remote Mac.
    pub fn send_clipboard(&self, text: String) {
        let _ = self.cmd_tx.send(RfbCommand::Clipboard(text));
    }

    /// Send a PNG image to the remote Mac over Apple `0x1f` `PasteboardData`.
    pub fn send_clipboard_image_png(&self, png: Vec<u8>) {
        let _ = self.cmd_tx.send(RfbCommand::ClipboardImagePng(png));
    }

    /// Request a full non-incremental framebuffer refresh.
    pub fn request_full_refresh(&self) {
        let _ = self.cmd_tx.send(RfbCommand::RequestFullRefresh);
    }

    /// Change the active encoding/quality profile dynamically.
    pub fn set_quality(&self, quality: QualityProfile) {
        let _ = self.cmd_tx.send(RfbCommand::SetQuality(quality));
    }

    /// Toggle read-only Observe mode vs interactive Control mode.
    pub fn set_observe_only(&self, observe_only: bool) {
        let _ = self.cmd_tx.send(RfbCommand::SetObserveOnly(observe_only));
    }

    /// Enable or disable High Performance 60 fps hardware video + audio streaming (`1010`).
    pub fn set_high_performance(&self, enabled: bool) {
        let _ = self.cmd_tx.send(RfbCommand::SetHighPerformance(enabled));
    }

    /// Enable or disable 10-bit HDR mode on Apple `003.889` virtual displays (`0x1d`).
    pub fn set_hdr(&self, enabled: bool) {
        let _ = self.cmd_tx.send(RfbCommand::SetHdr(enabled));
    }

    /// Set the number of Apple `003.889` virtual displays (`1` or `2`, enabling `video2_port`).
    pub fn set_virtual_display_count(&self, count: u8) {
        let _ = self
            .cmd_tx
            .send(RfbCommand::SetVirtualDisplayCount(count.clamp(1, 2)));
    }

    /// Start uploading a local file or directory over native Apple `0x22` File Copy into
    /// `remote_dest_dir` (e.g. `"~/Desktop"` or `"~/Downloads"`). Returns the `transfer_id`.
    pub fn upload_path(&self, local_path: PathBuf, remote_dest_dir: impl Into<String>) -> u32 {
        let transfer_id = self.next_transfer_id.fetch_add(1, Ordering::Relaxed).max(1);
        let _ = self.cmd_tx.send(RfbCommand::UploadPath {
            transfer_id,
            local_path,
            remote_dest_dir: remote_dest_dir.into(),
        });
        transfer_id
    }

    /// Start downloading a remote file or directory over native Apple `0x22` File Copy into
    /// `local_dest_dir`. Returns the `transfer_id`.
    pub fn download_path(&self, remote_path: impl Into<String>, local_dest_dir: PathBuf) -> u32 {
        let transfer_id = self.next_transfer_id.fetch_add(1, Ordering::Relaxed).max(1);
        let _ = self.cmd_tx.send(RfbCommand::DownloadPath {
            transfer_id,
            remote_path: remote_path.into(),
            local_dest_dir,
        });
        transfer_id
    }

    /// Cancel an active native Apple `0x22` file transfer.
    pub fn cancel_file_transfer(&self, transfer_id: u32) {
        let _ = self.cmd_tx.send(RfbCommand::CancelFileTransfer(transfer_id));
    }

    /// Start a window-aware Apple `0x20` (`DropEvent`) drag session on the remote Mac for
    /// local file paths (converted to RFC 8089 `file://` URLs). Returns the `drag_id`.
    pub fn start_remote_drag(&self, local_paths: &[PathBuf]) -> u32 {
        let drag_id = self.next_drag_id.fetch_add(1, Ordering::Relaxed).max(1);
        let file_urls: Vec<String> = local_paths
            .iter()
            .map(|p| apple_proto::path_to_file_url(p))
            .collect();
        let _ = self.cmd_tx.send(RfbCommand::StartRemoteDrag {
            drag_id,
            file_urls,
        });
        drag_id
    }

    /// Cancel an active Apple `0x20` (`DropEvent`) drag session on the remote Mac.
    pub fn cancel_remote_drag(&self, drag_id: u32) {
        let _ = self.cmd_tx.send(RfbCommand::CancelRemoteDrag(drag_id));
    }

    /// Query the remote Mac's active drag pasteboard (`0x0e` `DragEvent`).
    pub fn query_remote_drag(&self) -> u32 {
        let drag_id = self.next_drag_id.fetch_add(1, Ordering::Relaxed).max(1);
        let _ = self.cmd_tx.send(RfbCommand::QueryRemoteDrag(drag_id));
        drag_id
    }

    /// Show or hide the Observe-mode Assist Cursor highlight (`0x16` `AssistCursor`) at `(x, y)`.
    pub fn send_assist_cursor(&self, enabled: bool, x: u16, y: u16, flags: u32) {
        let _ = self
            .cmd_tx
            .send(RfbCommand::AssistCursor { enabled, x, y, flags });
    }

    /// Send a raw HID report (`0x26` `HIDReport`) targeting `display_id` on `RFB 003.889`.
    pub fn send_hid_report(&self, display_id: u32, report: Vec<u8>) {
        let _ = self
            .cmd_tx
            .send(RfbCommand::HidReport { display_id, report });
    }

    /// Gracefully close the RFB connection.
    pub fn disconnect(&self) {
        let _ = self.cmd_tx.send(RfbCommand::Disconnect);
    }
}

impl Drop for RfbSession {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(RfbCommand::Disconnect);
    }
}

fn shared_runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("blick-rfb")
            .build()
            .expect("failed to initialize blick-rfb Tokio runtime")
    })
}
