//! Dedicated background media worker thread for High Performance hardware video decoding
//! (VideoToolbox on macOS, Media Foundation H.264 MFT on Windows) and AAC-ELD audio playback
//! (CoreAudio AudioQueue on macOS, pure-Rust AAC-ELD + WASAPI on Windows).
//!
//! Supports dual virtual display streams (`display_index: 0 | 1`) with independent decoders so
//! switching displays is instantaneous without waiting for a new keyframe.

#![allow(unsafe_code)]

#[cfg(target_os = "windows")]
use std::collections::VecDeque;
use std::sync::mpsc as std_mpsc;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::time::Instant;

#[cfg(target_os = "windows")]
use blick_rfb::{FrameDelta, Framebuffer, FramebufferHandle};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use blick_rfb::SessionProfiler;
use blick_rfb::{EncodedAudioFrame, EncodedVideoFrame, MediaCodec, TILE_SIZE};
use blick_vault::VideoCodecPreference;
#[cfg(target_os = "macos")]
use objc2_core_foundation::CFRetained;
#[cfg(target_os = "macos")]
use objc2_core_video::CVPixelBuffer;
use tokio::sync::mpsc as tokio_mpsc;

#[cfg(target_os = "macos")]
use crate::macos_audio::MacAudioPlayer;
#[cfg(target_os = "macos")]
use crate::macos_video_decoder::MacVideoDecoder;
#[cfg(target_os = "windows")]
use crate::windows_audio::WindowsAudioPlayer;
#[cfg(target_os = "windows")]
use crate::windows_video_decoder::{WindowsDecodeOutcome, WindowsVideoDecoder};

/// Thread-safe wrapper for passing a retained CoreVideo `CVPixelBuffer` (`IOSurface`)
/// from the VideoToolbox decode thread to the Metal presentation thread.
#[cfg(target_os = "macos")]
struct SendPixelBuffer(CFRetained<CVPixelBuffer>);

#[cfg(target_os = "macos")]
unsafe impl Send for SendPixelBuffer {}

/// Lightweight events sent from the background media worker back to [`crate::screen_view::ScreenView`].
#[derive(Debug, Clone)]
pub enum MediaWorkerEvent {
    FrameReady {
        display_index: u8,
        width: u32,
        height: u32,
    },
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    DecoderUnavailable(String),
}

enum MediaWork {
    Video(EncodedVideoFrame),
    Audio(EncodedAudioFrame),
    SetMuted(bool),
    SetActiveDisplay(#[cfg_attr(not(target_os = "windows"), allow(dead_code))] u8),
    #[cfg(target_os = "macos")]
    SetPreferEdr(bool),
    Reset,
    Shutdown,
}

#[cfg(target_os = "macos")]
type MacSurfaceSlot = Option<(SendPixelBuffer, u64)>;

/// Handle to the per-session off-main-thread hardware video/audio decode worker.
pub struct MediaDecodeWorker {
    tx: std_mpsc::Sender<MediaWork>,
    #[cfg(target_os = "macos")]
    latest_surfaces: Arc<Mutex<[MacSurfaceSlot; 2]>>,
    #[cfg(target_os = "macos")]
    prefer_edr: AtomicBool,
    #[cfg(target_os = "windows")]
    secondary_fb: Arc<Mutex<Framebuffer>>,
    #[cfg(target_os = "windows")]
    secondary_gen: Arc<AtomicU64>,
    #[cfg(target_os = "windows")]
    secondary_window_open: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MediaDecodeWorker {
    /// Spawn a background decode worker thread.
    ///
    /// On Windows, decoded NV12 frames are diffed per 256×256 tile lock-free and converted
    /// via AVX2 directly into `primary_fb` (and `secondary_fb` when Display #2 window is open).
    #[cfg(target_os = "macos")]
    pub fn spawn(
        initial_muted: bool,
        notify_tx: tokio_mpsc::UnboundedSender<MediaWorkerEvent>,
        profiler: Arc<SessionProfiler>,
    ) -> Self {
        let (tx, rx) = std_mpsc::channel::<MediaWork>();
        let latest_surfaces: Arc<Mutex<[MacSurfaceSlot; 2]>> =
            Arc::new(Mutex::new([None, None]));
        let slots_bg = Arc::clone(&latest_surfaces);

        let join = std::thread::Builder::new()
            .name("blick-media-dec".to_string())
            .spawn(move || {
                let mut decoders = [MacVideoDecoder::new(), MacVideoDecoder::new()];
                let mut audio: Option<MacAudioPlayer> = None;
                let mut muted = initial_muted;
                let frame_gen = AtomicU64::new(1);

                while let Ok(work) = rx.recv() {
                    match work {
                        MediaWork::Video(frame) => {
                            let idx = usize::from(frame.display_index.min(1));
                            let wire_bytes: u64 =
                                frame.nalus.iter().map(|n| n.len() as u64).sum();
                            let t_dec = Instant::now();
                            if let Some(pixel_buf) = decoders[idx].decode(&frame) {
                                let dec_us = t_dec.elapsed().as_micros() as u64;
                                let g = frame_gen.fetch_add(1, Ordering::Relaxed);
                                if let Ok(mut guard) = slots_bg.lock() {
                                    guard[idx] = Some((SendPixelBuffer(pixel_buf), g));
                                }
                                profiler.media_frame_decoded(
                                    frame.codec.label(),
                                    idx as u8,
                                    frame.width,
                                    frame.height,
                                    dec_us,
                                    0,
                                    0,
                                    0,
                                    wire_bytes,
                                    frame.is_keyframe,
                                );
                                let _ = notify_tx.send(MediaWorkerEvent::FrameReady {
                                    display_index: idx as u8,
                                    width: frame.width,
                                    height: frame.height,
                                });
                            }
                        }
                        MediaWork::Audio(pkt) => {
                            profiler.media_audio_packet(pkt.payload.len() as u64);
                            if !muted {
                                if audio.is_none() {
                                    audio = MacAudioPlayer::new(false);
                                }
                                if let Some(ref mut player) = audio {
                                    player.push_packet(&pkt.payload);
                                }
                            }
                        }
                        MediaWork::SetMuted(m) => {
                            muted = m;
                            if let Some(ref mut player) = audio {
                                player.set_muted(muted);
                            }
                        }
                        MediaWork::SetActiveDisplay(_) => {}
                        MediaWork::SetPreferEdr(prefer) => {
                            // Keep Display #2 (`decoders[1]`) in SDR `420f` so pop-out
                            // VirtualDisplayWindow can always paint via GPUI `paint_surface`.
                            decoders[0].set_prefer_native_edr(prefer);
                        }
                        MediaWork::Reset => {
                            decoders[0].reset();
                            decoders[1].reset();
                            audio = None;
                            if let Ok(mut guard) = slots_bg.lock() {
                                guard[0] = None;
                                guard[1] = None;
                            }
                        }
                        MediaWork::Shutdown => break,
                    }
                }
            })
            .ok();

        Self {
            tx,
            latest_surfaces,
            prefer_edr: AtomicBool::new(false),
            join,
        }
    }

    #[cfg(target_os = "windows")]
    pub fn spawn(
        initial_muted: bool,
        notify_tx: tokio_mpsc::UnboundedSender<MediaWorkerEvent>,
        primary_fb: FramebufferHandle,
        profiler: Arc<SessionProfiler>,
    ) -> Self {
        let (tx, rx) = std_mpsc::channel::<MediaWork>();
        let secondary_gen = Arc::new(AtomicU64::new(0));
        let secondary_fb = Arc::new(Mutex::new(Framebuffer::with_shared_gen(
            1,
            1,
            Arc::clone(&secondary_gen),
        )));
        let secondary_window_open = Arc::new(AtomicBool::new(false));
        let sec_fb_bg = Arc::clone(&secondary_fb);
        let sec_open_bg = Arc::clone(&secondary_window_open);

        let join = std::thread::Builder::new()
            .name("blick-media-dec".to_string())
            .spawn(move || {
                let mut decoders: [Option<WindowsVideoDecoder>; 2] = [None, None];
                // Per-display NV12 cache (7.8 MB vs 20.7 MB BGRA) drives lock-free tile diffing
                // and instant repaint when switching Display 1 <-> Display 2.
                let mut disp_nv12: [Nv12TileDiffCache; 2] =
                    [Nv12TileDiffCache::new(), Nv12TileDiffCache::new()];
                let mut primary_synced_disp: Option<u8> = None;
                let mut secondary_synced = false;
                let mut audio: Option<WindowsAudioPlayer> = None;
                let mut audio_init_failed = false;
                let mut muted = initial_muted;
                let mut active_display: u8 = 0;
                let mut failed = false;
                let mut pending: VecDeque<MediaWork> = VecDeque::with_capacity(16);

                loop {
                    if pending.is_empty() {
                        match rx.recv() {
                            Ok(w) => pending.push_back(w),
                            Err(_) => break,
                        }
                    }
                    // Drain any already-queued items so we can coalesce superseded video frames.
                    while let Ok(w) = rx.try_recv() {
                        pending.push_back(w);
                    }
                    let Some(work) = pending.pop_front() else {
                        continue;
                    };

                    match work {
                        MediaWork::Video(frame) => {
                            if failed {
                                continue;
                            }
                            let idx = usize::from(frame.display_index.min(1));
                            let need_recreate = decoders[idx]
                                .as_ref()
                                .is_none_or(|d| d.codec() != frame.codec);
                            if need_recreate {
                                match WindowsVideoDecoder::new(
                                    frame.codec,
                                    frame.width,
                                    frame.height,
                                ) {
                                    Ok(dec) => decoders[idx] = Some(dec),
                                    Err(err) => {
                                        failed = true;
                                        let _ = notify_tx
                                            .send(MediaWorkerEvent::DecoderUnavailable(err));
                                        continue;
                                    }
                                }
                            }
                            let Some(ref mut dec) = decoders[idx] else {
                                continue;
                            };

                            // If a newer video frame for this same display is already queued,
                            // feed this frame through MFT only (to keep H.264/HEVC DPB valid)
                            // and skip NV12 diff + BGRA write + Framebuffer lock on the stale frame!
                            let superseded = pending.iter().any(|w| {
                                matches!(
                                    w,
                                    MediaWork::Video(f) if usize::from(f.display_index.min(1)) == idx
                                )
                            });
                            if superseded {
                                let _ = dec.decode_dpb_only(&frame);
                                continue;
                            }

                            let wire_bytes: u64 =
                                frame.nalus.iter().map(|n| n.len() as u64).sum();
                            let is_primary = idx as u8 == active_display;
                            let want_secondary =
                                idx == 1 && sec_open_bg.load(Ordering::Relaxed);
                            let force_primary_full =
                                is_primary && primary_synced_disp != Some(idx as u8);
                            let force_sec_full = want_secondary && !secondary_synced;
                            let mut tile_write_us = 0u64;
                            let mut dirty_count = 0u32;

                            let outcome = dec.decode_with_nv12(
                                &frame,
                                &mut disp_nv12[idx],
                                |cache, diff| {
                                    let t_write = Instant::now();
                                    let mut emitted = false;
                                    dirty_count = if diff.full_frame || force_primary_full {
                                        let tx = cache.width.div_ceil(TILE_SIZE as usize);
                                        let ty = cache.height.div_ceil(TILE_SIZE as usize);
                                        (tx * ty) as u32
                                    } else {
                                        diff.dirty_tiles.len() as u32
                                    };
                                    if is_primary {
                                        if force_primary_full {
                                            cache.write_full_to_handle(&primary_fb);
                                            primary_synced_disp = Some(idx as u8);
                                            emitted = true;
                                        } else if diff.any_changed() {
                                            cache.apply_diff_to_handle(&primary_fb, diff);
                                            emitted = true;
                                        }
                                    }
                                    if want_secondary
                                        && let Ok(mut fb) = sec_fb_bg.lock()
                                    {
                                        if force_sec_full {
                                            cache.write_full_to_fb(&mut fb);
                                            secondary_synced = true;
                                            emitted = true;
                                        } else if diff.any_changed() {
                                            cache.apply_diff_to_fb(&mut fb, diff);
                                            emitted = true;
                                        }
                                    }
                                    tile_write_us = t_write.elapsed().as_micros() as u64;
                                    emitted
                                },
                            );

                            if let WindowsDecodeOutcome::Frame {
                                width: w,
                                height: h,
                                mft_us,
                                nv12_us,
                                is_keyframe,
                            } = outcome
                            {
                                profiler.media_frame_decoded(
                                    frame.codec.label(),
                                    idx as u8,
                                    w,
                                    h,
                                    mft_us,
                                    nv12_us.saturating_sub(tile_write_us),
                                    tile_write_us,
                                    dirty_count,
                                    wire_bytes,
                                    is_keyframe,
                                );
                                if is_primary || want_secondary {
                                    let _ = notify_tx.send(MediaWorkerEvent::FrameReady {
                                        display_index: idx as u8,
                                        width: w,
                                        height: h,
                                    });
                                }
                            }
                        }
                        MediaWork::Audio(pkt) => {
                            profiler.media_audio_packet(pkt.payload.len() as u64);
                            if !muted && !audio_init_failed {
                                if audio.is_none() {
                                    audio = WindowsAudioPlayer::new(false);
                                    if audio.is_none() {
                                        audio_init_failed = true;
                                    }
                                }
                                if let Some(ref mut player) = audio {
                                    player.push_packet(&pkt.payload);
                                }
                            }
                        }
                        MediaWork::SetMuted(m) => {
                            muted = m;
                            if let Some(ref mut player) = audio {
                                player.set_muted(muted);
                            }
                        }
                        MediaWork::SetActiveDisplay(d) => {
                            let next = d.min(1);
                            if next != active_display {
                                active_display = next;
                                primary_synced_disp = None;
                                let cache = &disp_nv12[usize::from(next)];
                                if cache.has_frame() {
                                    cache.write_full_to_handle(&primary_fb);
                                    primary_synced_disp = Some(next);
                                    let _ = notify_tx.send(MediaWorkerEvent::FrameReady {
                                        display_index: next,
                                        width: cache.width as u32,
                                        height: cache.height as u32,
                                    });
                                }
                            }
                        }
                        MediaWork::Reset => {
                            decoders[0] = None;
                            decoders[1] = None;
                            disp_nv12[0].invalidate();
                            disp_nv12[1].invalidate();
                            primary_synced_disp = None;
                            secondary_synced = false;
                            audio = None;
                            audio_init_failed = false;
                            failed = false;
                            if let Ok(mut fb) = sec_fb_bg.lock() {
                                fb.resize(1, 1);
                            }
                        }
                        MediaWork::Shutdown => break,
                    }
                }
            })
            .ok();

        Self {
            tx,
            secondary_fb,
            secondary_gen,
            secondary_window_open,
            join,
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    pub fn spawn(
        _initial_muted: bool,
        _notify_tx: tokio_mpsc::UnboundedSender<MediaWorkerEvent>,
    ) -> Self {
        let (tx, _rx) = std_mpsc::channel::<MediaWork>();
        Self { tx, join: None }
    }

    pub fn push_video(&self, frame: EncodedVideoFrame) {
        let _ = self.tx.send(MediaWork::Video(frame));
    }

    pub fn push_audio(&self, frame: EncodedAudioFrame) {
        let _ = self.tx.send(MediaWork::Audio(frame));
    }

    pub fn set_muted(&self, muted: bool) {
        let _ = self.tx.send(MediaWork::SetMuted(muted));
    }

    pub fn set_active_display(&self, display_index: u8) {
        let _ = self.tx.send(MediaWork::SetActiveDisplay(display_index.min(1)));
    }

    pub fn reset(&self) {
        #[cfg(target_os = "macos")]
        if let Ok(mut guard) = self.latest_surfaces.lock() {
            guard[0] = None;
            guard[1] = None;
        }
        let _ = self.tx.send(MediaWork::Reset);
    }

    /// Notify the worker whether a dedicated Virtual Display #2 window is currently open.
    pub fn set_secondary_window_open(&self, _open: bool) {
        #[cfg(target_os = "windows")]
        {
            self.secondary_window_open.store(_open, Ordering::Relaxed);
            if _open && let Ok(mut fb) = self.secondary_fb.lock() {
                fb.mark_all_dirty();
            }
        }
    }

    /// Current generation counter of Virtual Display #2's diffed tile framebuffer on Windows.
    #[cfg(target_os = "windows")]
    pub fn secondary_generation(&self) -> u64 {
        self.secondary_gen.load(Ordering::Acquire)
    }

    /// Pull incremental 256×256 dirty tiles for Virtual Display #2 on Windows.
    #[cfg(target_os = "windows")]
    pub fn pull_secondary_delta(&self) -> Option<FrameDelta> {
        self.secondary_fb.lock().ok().map(|mut fb| fb.pull_delta())
    }

    /// Enable or disable native 10-bit `P010` (`x420`) output for macOS EDR presentation.
    #[cfg(target_os = "macos")]
    pub fn set_prefer_edr(&self, prefer: bool) {
        if self.prefer_edr.swap(prefer, Ordering::Relaxed) != prefer {
            let _ = self.tx.send(MediaWork::SetPreferEdr(prefer));
        }
    }

    /// Return the latest hardware-decoded `CVPixelBuffer` for `display_index` (`0` or `1`)
    /// for zero-copy Metal presentation.
    #[cfg(target_os = "macos")]
    pub fn latest_surface(&self, display_index: u8) -> Option<CFRetained<CVPixelBuffer>> {
        self.latest_surface_with_gen(display_index).map(|(b, _)| b)
    }

    /// Return the latest hardware-decoded `CVPixelBuffer` and its monotonic frame generation
    /// for `display_index` (`0` or `1`).
    #[cfg(target_os = "macos")]
    pub fn latest_surface_with_gen(
        &self,
        display_index: u8,
    ) -> Option<(CFRetained<CVPixelBuffer>, u64)> {
        let idx = usize::from(display_index.min(1));
        self.latest_surfaces
            .lock()
            .ok()
            .and_then(|g| g[idx].as_ref().map(|(s, frame_gen)| (s.0.clone(), *frame_gen)))
    }
}

impl Drop for MediaDecodeWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(MediaWork::Shutdown);
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

/// Returns true if this host has a working HEVC (H.265) decoder (VideoToolbox on macOS,
/// or an installed synchronous Media Foundation HEVC decoder MFT on Windows).
pub fn host_supports_hevc_decode() -> bool {
    #[cfg(target_os = "macos")]
    {
        true
    }
    #[cfg(target_os = "windows")]
    {
        static HEVC_AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *HEVC_AVAILABLE.get_or_init(crate::windows_video_decoder::probe_hevc_mft_available)
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// Resolve the negotiated High Performance [`MediaCodec`] from the user's preference and
/// local HEVC decoder availability.
pub fn resolve_preferred_codec(pref: VideoCodecPreference, hevc_available: bool) -> MediaCodec {
    match pref {
        VideoCodecPreference::Auto | VideoCodecPreference::Hevc => {
            if hevc_available {
                MediaCodec::Hevc
            } else {
                MediaCodec::H264
            }
        }
        VideoCodecPreference::H264 => MediaCodec::H264,
    }
}

/// Assemble an Annex-B byte stream (`0x00 0x00 0x00 0x01` start codes) with canonical
/// parameter-set ordering (`VPS -> SPS -> PPS -> slices` for HEVC, `SPS -> PPS -> slices` for H.264).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn build_annex_b_access_unit(codec: MediaCodec, nalus: &[Vec<u8>], out: &mut Vec<u8>) {
    out.clear();
    let priority = |nal: &[u8]| -> u8 {
        match codec {
            MediaCodec::Hevc => match (nal[0] >> 1) & 0x3f {
                32 => 0, // VPS
                33 => 1, // SPS
                34 => 2, // PPS
                _ => 3,
            },
            MediaCodec::H264 => match nal[0] & 0x1f {
                7 => 0, // SPS
                8 => 1, // PPS
                _ => 3,
            },
        }
    };
    for tier in 0u8..=3 {
        for nal in nalus {
            if nal.is_empty() {
                continue;
            }
            if priority(nal) == tier {
                out.extend_from_slice(&[0, 0, 0, 1]);
                out.extend_from_slice(nal);
            }
        }
    }
}

/// Color matrix & nominal range parameters for NV12 -> BGRA8888 conversion.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Nv12ColorSpace {
    /// `true` for full-range (`0..255`, Apple VideoToolbox `420f` / VUI `video_full_range_flag=1`),
    /// `false` for studio/limited range (`Y: 16..235`, `Cb/Cr: 16..240`).
    pub full_range: bool,
    /// `true` for BT.601 matrix, `false` for BT.709 matrix.
    pub bt601: bool,
}

impl Default for Nv12ColorSpace {
    fn default() -> Self {
        Self {
            full_range: true,
            bt601: false,
        }
    }
}

const EDGE_TOP: u8 = 1 << 0;
const EDGE_BOTTOM: u8 = 1 << 1;
const EDGE_LEFT: u8 = 1 << 2;
const EDGE_RIGHT: u8 = 1 << 3;

/// Compact diff result produced by [`Nv12TileDiffCache::diff_nv12`] without locking [`Framebuffer`].
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Default)]
pub struct Nv12TileDiff {
    pub full_frame: bool,
    /// `(tile_x, tile_y, changed_edge_mask)` for every 256×256 tile whose NV12 pixels changed.
    pub dirty_tiles: Vec<(usize, usize, u8)>,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl Nv12TileDiff {
    #[inline]
    pub fn any_changed(&self) -> bool {
        self.full_frame || !self.dirty_tiles.is_empty()
    }
}

/// Lock-free per-display NV12 frame cache that detects changed 256×256 tiles on the compact
/// 12-bpp NV12 planes (7.8 MB for 2880×1800 vs 20.7 MB BGRA) and converts ONLY dirty tiles
/// via AVX2 directly into [`Framebuffer::pixels`], eliminating the intermediate BGRA scratch
/// buffer and full-screen BGRA diff pass.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub struct Nv12TileDiffCache {
    pub width: usize,
    pub height: usize,
    color: Nv12ColorSpace,
    y: Vec<u8>,
    uv: Vec<u8>,
    scratch_diff: Nv12TileDiff,
    row_changed: Vec<bool>,
    row_edges: Vec<u8>,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl Nv12TileDiffCache {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            color: Nv12ColorSpace::default(),
            y: Vec::new(),
            uv: Vec::new(),
            scratch_diff: Nv12TileDiff::default(),
            row_changed: Vec::new(),
            row_edges: Vec::new(),
        }
    }

    pub fn has_frame(&self) -> bool {
        self.width >= 2 && self.height >= 2 && !self.y.is_empty()
    }

    pub fn invalidate(&mut self) {
        self.width = 0;
        self.height = 0;
    }

    pub fn last_diff(&self) -> &Nv12TileDiff {
        &self.scratch_diff
    }

    /// Compare incoming NV12 planes against the cached previous frame per 256×256 tile,
    /// updating the cache for changed tiles and returning the list of dirty tile coordinates.
    #[allow(clippy::too_many_arguments)]
    pub fn diff_nv12(
        &mut self,
        y_plane: &[u8],
        y_stride: usize,
        uv_plane: &[u8],
        uv_stride: usize,
        width: usize,
        height: usize,
        color: Nv12ColorSpace,
    ) -> &Nv12TileDiff {
        let even_w = width & !1;
        let even_h = height & !1;
        self.scratch_diff.dirty_tiles.clear();
        self.scratch_diff.full_frame = false;

        if even_w < 2 || even_h < 2 {
            return &self.scratch_diff;
        }

        let need_full = self.width != even_w || self.height != even_h || self.color != color;
        if need_full {
            self.width = even_w;
            self.height = even_h;
            self.color = color;
            self.y.resize(even_w * even_h, 0);
            self.uv.resize(even_w * (even_h / 2), 0);
            if y_stride == even_w {
                self.y.copy_from_slice(&y_plane[..even_w * even_h]);
            } else {
                for row in 0..even_h {
                    self.y[row * even_w..(row + 1) * even_w]
                        .copy_from_slice(&y_plane[row * y_stride..row * y_stride + even_w]);
                }
            }
            if uv_stride == even_w {
                self.uv.copy_from_slice(&uv_plane[..even_w * (even_h / 2)]);
            } else {
                for row in 0..(even_h / 2) {
                    self.uv[row * even_w..(row + 1) * even_w]
                        .copy_from_slice(&uv_plane[row * uv_stride..row * uv_stride + even_w]);
                }
            }
            self.scratch_diff.full_frame = true;
            return &self.scratch_diff;
        }

        let tile_sz = TILE_SIZE as usize;
        let tiles_x = even_w.div_ceil(tile_sz);
        let tiles_y = even_h.div_ceil(tile_sz);
        let tight_strides = y_stride == even_w && uv_stride == even_w;
        self.row_changed.resize(tiles_x, false);
        self.row_edges.resize(tiles_x, 0);

        for ty in 0..tiles_y {
            let py0 = ty * tile_sz;
            let th = (even_h - py0).min(tile_sz);
            let uv_py0 = py0 >> 1;
            let uv_th = th >> 1;

            // Fast contiguous band check: skip all tiles in this 256-px strip in one SIMD memcmp.
            if tight_strides
                && y_plane[py0 * even_w..(py0 + th) * even_w]
                    == self.y[py0 * even_w..(py0 + th) * even_w]
                && uv_plane[uv_py0 * even_w..(uv_py0 + uv_th) * even_w]
                    == self.uv[uv_py0 * even_w..(uv_py0 + uv_th) * even_w]
            {
                continue;
            }

            self.row_changed[..tiles_x].fill(false);
            self.row_edges[..tiles_x].fill(0);

            // Single-pass sequential row-major Y scan: skip unchanged rows in one SIMD memcmp
            // during sparse updates, and bypass the full-row pre-check when the previous row was
            // heavily modified (avoiding double-reading full-motion frames).
            let mut prev_row_heavy = false;
            let heavy_threshold = (tiles_x / 2).max(1);
            for r in 0..th {
                let sy = py0 + r;
                let src_full = &y_plane[sy * y_stride..sy * y_stride + even_w];
                let dst_full = &mut self.y[sy * even_w..(sy + 1) * even_w];
                if !prev_row_heavy && dst_full == src_full {
                    continue;
                }
                let mut row_hits = 0usize;
                for tx in 0..tiles_x {
                    let px0 = tx * tile_sz;
                    let tw = (even_w - px0).min(tile_sz);
                    let src_seg = &src_full[px0..px0 + tw];
                    let dst_seg = &mut dst_full[px0..px0 + tw];
                    if dst_seg != src_seg {
                        row_hits += 1;
                        self.row_changed[tx] = true;
                        let mut e = self.row_edges[tx];
                        if r == 0 {
                            e |= EDGE_TOP;
                        }
                        if r + 1 == th {
                            e |= EDGE_BOTTOM;
                        }
                        if dst_seg[0] != src_seg[0] {
                            e |= EDGE_LEFT;
                        }
                        if dst_seg[tw - 1] != src_seg[tw - 1] {
                            e |= EDGE_RIGHT;
                        }
                        self.row_edges[tx] = e;
                        dst_seg.copy_from_slice(src_seg);
                    }
                }
                prev_row_heavy = row_hits >= heavy_threshold;
            }

            // Single-pass sequential row-major UV scan.
            let mut prev_uv_heavy = false;
            for ur in 0..uv_th {
                let suy = uv_py0 + ur;
                let src_full = &uv_plane[suy * uv_stride..suy * uv_stride + even_w];
                let dst_full = &mut self.uv[suy * even_w..(suy + 1) * even_w];
                if !prev_uv_heavy && dst_full == src_full {
                    continue;
                }
                let mut row_hits = 0usize;
                for tx in 0..tiles_x {
                    let px0 = tx * tile_sz;
                    let tw = (even_w - px0).min(tile_sz);
                    let src_seg = &src_full[px0..px0 + tw];
                    let dst_seg = &mut dst_full[px0..px0 + tw];
                    if dst_seg != src_seg {
                        row_hits += 1;
                        self.row_changed[tx] = true;
                        let mut e = self.row_edges[tx];
                        if ur == 0 {
                            e |= EDGE_TOP;
                        }
                        if ur + 1 == uv_th {
                            e |= EDGE_BOTTOM;
                        }
                        if dst_seg[0..2] != src_seg[0..2] {
                            e |= EDGE_LEFT;
                        }
                        if dst_seg[tw - 2..tw] != src_seg[tw - 2..tw] {
                            e |= EDGE_RIGHT;
                        }
                        self.row_edges[tx] = e;
                        dst_seg.copy_from_slice(src_seg);
                    }
                }
                prev_uv_heavy = row_hits >= heavy_threshold;
            }

            for tx in 0..tiles_x {
                if self.row_changed[tx] {
                    self.scratch_diff
                        .dirty_tiles
                        .push((tx, ty, self.row_edges[tx]));
                }
            }
        }

        &self.scratch_diff
    }

    #[allow(clippy::too_many_arguments)]
    fn write_tiles_into_slice(
        &self,
        pixels: &mut [u8],
        fb_w: u32,
        fb_h: u32,
        dirty_tiles: &mut [bool],
        tiles_x: u32,
        tiles_y: u32,
        fb_resized: bool,
        diff: Option<&Nv12TileDiff>,
    ) -> bool {
        let w = self.width;
        let h = self.height;
        if w < 2 || h < 2 || fb_w as usize != w || fb_h as usize != h {
            return false;
        }
        let dst_stride = w * 4;
        let full = fb_resized || diff.is_none_or(|d| d.full_frame);
        if full {
            nv12_to_bgra_subrect(
                &self.y,
                w,
                &self.uv,
                w,
                0,
                0,
                w,
                h,
                self.color,
                pixels,
                dst_stride,
            );
            dirty_tiles.fill(true);
            return true;
        }

        let Some(diff) = diff else {
            return false;
        };
        if diff.dirty_tiles.is_empty() {
            return false;
        }
        let tile_sz = TILE_SIZE as usize;
        let tx_count = tiles_x as usize;
        let ty_count = tiles_y as usize;
        for &(tx, ty, edges) in &diff.dirty_tiles {
            let px0 = tx * tile_sz;
            let py0 = ty * tile_sz;
            let tw = (w - px0).min(tile_sz);
            let th = (h - py0).min(tile_sz);
            nv12_to_bgra_subrect(
                &self.y,
                w,
                &self.uv,
                w,
                px0,
                py0,
                tw,
                th,
                self.color,
                pixels,
                dst_stride,
            );
            dirty_tiles[ty * tx_count + tx] = true;
            if (edges & EDGE_TOP) != 0 && ty > 0 {
                dirty_tiles[(ty - 1) * tx_count + tx] = true;
            }
            if (edges & EDGE_BOTTOM) != 0 && ty + 1 < ty_count {
                dirty_tiles[(ty + 1) * tx_count + tx] = true;
            }
            if (edges & EDGE_LEFT) != 0 && tx > 0 {
                dirty_tiles[ty * tx_count + (tx - 1)] = true;
            }
            if (edges & EDGE_RIGHT) != 0 && tx + 1 < tx_count {
                dirty_tiles[ty * tx_count + (tx + 1)] = true;
            }
        }
        true
    }

    #[cfg(target_os = "windows")]
    pub fn apply_diff_to_handle(&self, handle: &FramebufferHandle, diff: &Nv12TileDiff) -> bool {
        if !self.has_frame() || !diff.any_changed() {
            return false;
        }
        handle.update_bgra_tiles(
            self.width as u32,
            self.height as u32,
            |pixels, fw, fh, dirty, tx, ty, resized| {
                self.write_tiles_into_slice(pixels, fw, fh, dirty, tx, ty, resized, Some(diff))
            },
        )
    }

    #[cfg(target_os = "windows")]
    pub fn write_full_to_handle(&self, handle: &FramebufferHandle) -> bool {
        if !self.has_frame() {
            return false;
        }
        handle.update_bgra_tiles(
            self.width as u32,
            self.height as u32,
            |pixels, fw, fh, dirty, tx, ty, resized| {
                self.write_tiles_into_slice(pixels, fw, fh, dirty, tx, ty, resized, None)
            },
        )
    }

    pub fn apply_diff_to_fb(
        &self,
        fb: &mut blick_rfb::Framebuffer,
        diff: &Nv12TileDiff,
    ) -> bool {
        if !self.has_frame() || !diff.any_changed() {
            return false;
        }
        fb.update_bgra_tiles(
            self.width as u32,
            self.height as u32,
            |pixels, fw, fh, dirty, tx, ty, resized| {
                self.write_tiles_into_slice(pixels, fw, fh, dirty, tx, ty, resized, Some(diff))
            },
        )
    }

    pub fn write_full_to_fb(&self, fb: &mut blick_rfb::Framebuffer) -> bool {
        if !self.has_frame() {
            return false;
        }
        fb.update_bgra_tiles(
            self.width as u32,
            self.height as u32,
            |pixels, fw, fh, dirty, tx, ty, resized| {
                self.write_tiles_into_slice(pixels, fw, fh, dirty, tx, ty, resized, None)
            },
        )
    }
}

#[inline]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn nv12_color_coeffs(color: Nv12ColorSpace) -> (i32, i32, i32, i32, i32, i32) {
    // Fixed-point 8-bit fractional coefficients:
    //   R = (y_term + r_cr * cr + 128) >> 8
    //   G = (y_term + g_cb * cb + g_cr * cr + 128) >> 8
    //   B = (y_term + b_cb * cb + 128) >> 8
    match (color.full_range, color.bt601) {
        // Full-range BT.709: R=Y+1.5748*Cr, G=Y-0.1873*Cb-0.4681*Cr, B=Y+1.8556*Cb
        (true, false) => (0, 256, 403, -48, -120, 475),
        // Full-range BT.601: R=Y+1.4020*Cr, G=Y-0.3441*Cb-0.7141*Cr, B=Y+1.7720*Cb
        (true, true) => (0, 256, 359, -88, -183, 454),
        // Limited-range BT.709: C=(Y-16)*1.1644
        (false, false) => (16, 298, 459, -55, -136, 541),
        // Limited-range BT.601: C=(Y-16)*1.1644
        (false, true) => (16, 298, 409, -100, -208, 516),
    }
}

/// Convert NV12 (`Y` + interleaved `CbCr`) planes to tightly packed BGRA8888 pixels.
///
/// Supports both full-range (`0..255`) and limited-range (`16..235`) in BT.709 and BT.601,
/// uses runtime-dispatched AVX2 SIMD on x86_64 (bit-for-bit identical to scalar), and converts
/// only `width × height` visible pixels (cropping any macroblock-padded rows below `height`).
#[allow(dead_code, clippy::too_many_arguments)]
pub fn nv12_to_bgra(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
    color: Nv12ColorSpace,
    out: &mut Vec<u8>,
) {
    out.resize(width * height * 4, 255);
    nv12_to_bgra_subrect(
        y_plane,
        y_stride,
        uv_plane,
        uv_stride,
        0,
        0,
        width,
        height,
        color,
        out,
        width * 4,
    );
}

/// Convert an even-aligned sub-rectangle `(x0, y0, rect_w, rect_h)` of NV12 planes directly
/// into a strided BGRA8888 framebuffer slice (`dst_stride` bytes per row).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_bgra_subrect(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    x0: usize,
    y0: usize,
    rect_w: usize,
    rect_h: usize,
    color: Nv12ColorSpace,
    dst: &mut [u8],
    dst_stride: usize,
) {
    #[cfg(target_arch = "x86_64")]
    if is_x86_feature_detected!("avx2") {
        unsafe {
            if color.full_range {
                nv12_to_bgra_subrect_avx2_full_range(
                    y_plane, y_stride, uv_plane, uv_stride, x0, y0, rect_w, rect_h, color, dst,
                    dst_stride,
                );
            } else {
                nv12_to_bgra_subrect_avx2(
                    y_plane, y_stride, uv_plane, uv_stride, x0, y0, rect_w, rect_h, color, dst,
                    dst_stride,
                );
            }
        }
        return;
    }
    nv12_to_bgra_subrect_scalar(
        y_plane, y_stride, uv_plane, uv_stride, x0, y0, rect_w, rect_h, color, dst, dst_stride,
    );
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn nv12_to_bgra_subrect_scalar(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    x0: usize,
    y0: usize,
    rect_w: usize,
    rect_h: usize,
    color: Nv12ColorSpace,
    dst: &mut [u8],
    dst_stride: usize,
) {
    let even_w = rect_w & !1;
    let even_h = rect_h & !1;
    let (y_off, y_mul, r_cr, g_cb, g_cr, b_cb) = nv12_color_coeffs(color);

    let mut r = 0usize;
    while r < even_h {
        let sy = y0 + r;
        let y_row0 = &y_plane[sy * y_stride + x0..sy * y_stride + x0 + even_w];
        let y_row1 = &y_plane[(sy + 1) * y_stride + x0..(sy + 1) * y_stride + x0 + even_w];
        let uv_row = &uv_plane[(sy >> 1) * uv_stride + x0..(sy >> 1) * uv_stride + x0 + even_w];
        let (row0_full, row1_full) =
            dst[sy * dst_stride..(sy + 2) * dst_stride].split_at_mut(dst_stride);
        let dst0 = &mut row0_full[x0 * 4..(x0 + even_w) * 4];
        let dst1 = &mut row1_full[x0 * 4..(x0 + even_w) * 4];

        let mut col = 0usize;
        while col < even_w {
            let cb = i32::from(uv_row[col]) - 128;
            let cr = i32::from(uv_row[col + 1]) - 128;

            let r_c = r_cr * cr + 128;
            let g_c = g_cb * cb + g_cr * cr + 128;
            let b_c = b_cb * cb + 128;

            let o0 = col * 4;
            let o1 = o0 + 4;

            let c00 = (i32::from(y_row0[col]) - y_off).max(0) * y_mul;
            dst0[o0] = ((c00 + b_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 1] = ((c00 + g_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 2] = ((c00 + r_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 3] = 255;

            let c01 = (i32::from(y_row0[col + 1]) - y_off).max(0) * y_mul;
            dst0[o1] = ((c01 + b_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 1] = ((c01 + g_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 2] = ((c01 + r_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 3] = 255;

            let c10 = (i32::from(y_row1[col]) - y_off).max(0) * y_mul;
            dst1[o0] = ((c10 + b_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 1] = ((c10 + g_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 2] = ((c10 + r_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 3] = 255;

            let c11 = (i32::from(y_row1[col + 1]) - y_off).max(0) * y_mul;
            dst1[o1] = ((c11 + b_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 1] = ((c11 + g_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 2] = ((c11 + r_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 3] = 255;

            col += 2;
        }
        r += 2;
    }
}

/// 16-pixels-per-row (32 pixels per 2-row loop) AVX2 fast path for full-range NV12
/// (both BT.709 and BT.601 — used by all Apple macOS Screen Sharing streams).
///
/// Exploits the exact integer identity `((Y * 256 + delta) >> 8) == Y + (delta >> 8)` to
/// compute 8 chroma offsets once per 16×2 block, add in 16-wide `i16`, and saturate to `u8`
/// via `vpackuswb` (bit-for-bit identical to the scalar reference).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn nv12_to_bgra_subrect_avx2_full_range(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    x0: usize,
    y0: usize,
    rect_w: usize,
    rect_h: usize,
    color: Nv12ColorSpace,
    dst: &mut [u8],
    dst_stride: usize,
) {
    use std::arch::x86_64::*;

    let even_w = rect_w & !1;
    let even_h = rect_h & !1;
    let simd_w = even_w & !15;
    let (_, _, r_cr, g_cb, g_cr, b_cb) = nv12_color_coeffs(color);

    let v_128 = _mm256_set1_epi32(128);
    let v_ff = _mm256_set1_epi8(-1);
    let v_r_cr = _mm256_set1_epi32(r_cr);
    let v_g_cb = _mm256_set1_epi32(g_cb);
    let v_g_cr = _mm256_set1_epi32(g_cr);
    let v_b_cb = _mm256_set1_epi32(b_cb);
    let cb_deint = _mm_setr_epi8(0, 2, 4, 6, 8, 10, 12, 14, -1, -1, -1, -1, -1, -1, -1, -1);
    let cr_deint = _mm_setr_epi8(1, 3, 5, 7, 9, 11, 13, 15, -1, -1, -1, -1, -1, -1, -1, -1);

    let mut r = 0usize;
    while r < even_h {
        let sy = y0 + r;
        let y_row0 = &y_plane[sy * y_stride + x0..sy * y_stride + x0 + even_w];
        let y_row1 = &y_plane[(sy + 1) * y_stride + x0..(sy + 1) * y_stride + x0 + even_w];
        let uv_row = &uv_plane[(sy >> 1) * uv_stride + x0..(sy >> 1) * uv_stride + x0 + even_w];
        let (row0_full, row1_full) =
            dst[sy * dst_stride..(sy + 2) * dst_stride].split_at_mut(dst_stride);
        let dst0 = &mut row0_full[x0 * 4..(x0 + even_w) * 4];
        let dst1 = &mut row1_full[x0 * 4..(x0 + even_w) * 4];

        let y0_ptr = y_row0.as_ptr();
        let y1_ptr = y_row1.as_ptr();
        let uv_ptr = uv_row.as_ptr();
        let dst0_ptr = dst0.as_mut_ptr();
        let dst1_ptr = dst1.as_mut_ptr();

        let mut col = 0usize;
        while col < simd_w {
            unsafe {
                // Load 8 Cb/Cr pairs (16 bytes) and compute 8 exact chroma deltas in i32.
                let uv16 = _mm_loadu_si128(uv_ptr.add(col).cast());
                let cb = _mm256_sub_epi32(
                    _mm256_cvtepu8_epi32(_mm_shuffle_epi8(uv16, cb_deint)),
                    v_128,
                );
                let cr = _mm256_sub_epi32(
                    _mm256_cvtepu8_epi32(_mm_shuffle_epi8(uv16, cr_deint)),
                    v_128,
                );

                let dr32 = _mm256_srai_epi32(_mm256_add_epi32(_mm256_mullo_epi32(cr, v_r_cr), v_128), 8);
                let dg32 = _mm256_srai_epi32(
                    _mm256_add_epi32(
                        _mm256_add_epi32(_mm256_mullo_epi32(cb, v_g_cb), _mm256_mullo_epi32(cr, v_g_cr)),
                        v_128,
                    ),
                    8,
                );
                let db32 = _mm256_srai_epi32(_mm256_add_epi32(_mm256_mullo_epi32(cb, v_b_cb), v_128), 8);

                // Duplicate each of the 8 chroma deltas into 2 adjacent i16 lanes -> 16 pixels.
                let dr_p = _mm256_packs_epi32(dr32, dr32);
                let dr16 = _mm256_unpacklo_epi16(dr_p, dr_p);
                let dg_p = _mm256_packs_epi32(dg32, dg32);
                let dg16 = _mm256_unpacklo_epi16(dg_p, dg_p);
                let db_p = _mm256_packs_epi32(db32, db32);
                let db16 = _mm256_unpacklo_epi16(db_p, db_p);

                // Row 0: 16 pixels (64 BGRA bytes)
                let y0_16 = _mm256_cvtepu8_epi16(_mm_loadu_si128(y0_ptr.add(col).cast()));
                let b0 = _mm256_add_epi16(y0_16, db16);
                let g0 = _mm256_add_epi16(y0_16, dg16);
                let r0 = _mm256_add_epi16(y0_16, dr16);
                let b0_8 = _mm256_packus_epi16(b0, b0);
                let g0_8 = _mm256_packus_epi16(g0, g0);
                let r0_8 = _mm256_packus_epi16(r0, r0);
                let bg0 = _mm256_unpacklo_epi8(b0_8, g0_8);
                let ra0 = _mm256_unpacklo_epi8(r0_8, v_ff);
                let lo0 = _mm256_unpacklo_epi16(bg0, ra0);
                let hi0 = _mm256_unpackhi_epi16(bg0, ra0);
                _mm256_storeu_si256(
                    dst0_ptr.add(col * 4).cast(),
                    _mm256_permute2x128_si256::<0x20>(lo0, hi0),
                );
                _mm256_storeu_si256(
                    dst0_ptr.add(col * 4 + 32).cast(),
                    _mm256_permute2x128_si256::<0x31>(lo0, hi0),
                );

                // Row 1: 16 pixels (64 BGRA bytes) reusing the exact same chroma deltas
                let y1_16 = _mm256_cvtepu8_epi16(_mm_loadu_si128(y1_ptr.add(col).cast()));
                let b1 = _mm256_add_epi16(y1_16, db16);
                let g1 = _mm256_add_epi16(y1_16, dg16);
                let r1 = _mm256_add_epi16(y1_16, dr16);
                let b1_8 = _mm256_packus_epi16(b1, b1);
                let g1_8 = _mm256_packus_epi16(g1, g1);
                let r1_8 = _mm256_packus_epi16(r1, r1);
                let bg1 = _mm256_unpacklo_epi8(b1_8, g1_8);
                let ra1 = _mm256_unpacklo_epi8(r1_8, v_ff);
                let lo1 = _mm256_unpacklo_epi16(bg1, ra1);
                let hi1 = _mm256_unpackhi_epi16(bg1, ra1);
                _mm256_storeu_si256(
                    dst1_ptr.add(col * 4).cast(),
                    _mm256_permute2x128_si256::<0x20>(lo1, hi1),
                );
                _mm256_storeu_si256(
                    dst1_ptr.add(col * 4 + 32).cast(),
                    _mm256_permute2x128_si256::<0x31>(lo1, hi1),
                );
            }
            col += 16;
        }

        // Scalar tail for remaining <16 columns
        while col < even_w {
            let cb = i32::from(uv_row[col]) - 128;
            let cr = i32::from(uv_row[col + 1]) - 128;

            let r_c = (r_cr * cr + 128) >> 8;
            let g_c = (g_cb * cb + g_cr * cr + 128) >> 8;
            let b_c = (b_cb * cb + 128) >> 8;

            let o0 = col * 4;
            let o1 = o0 + 4;

            let y00 = i32::from(y_row0[col]);
            dst0[o0] = (y00 + b_c).clamp(0, 255) as u8;
            dst0[o0 + 1] = (y00 + g_c).clamp(0, 255) as u8;
            dst0[o0 + 2] = (y00 + r_c).clamp(0, 255) as u8;
            dst0[o0 + 3] = 255;

            let y01 = i32::from(y_row0[col + 1]);
            dst0[o1] = (y01 + b_c).clamp(0, 255) as u8;
            dst0[o1 + 1] = (y01 + g_c).clamp(0, 255) as u8;
            dst0[o1 + 2] = (y01 + r_c).clamp(0, 255) as u8;
            dst0[o1 + 3] = 255;

            let y10 = i32::from(y_row1[col]);
            dst1[o0] = (y10 + b_c).clamp(0, 255) as u8;
            dst1[o0 + 1] = (y10 + g_c).clamp(0, 255) as u8;
            dst1[o0 + 2] = (y10 + r_c).clamp(0, 255) as u8;
            dst1[o0 + 3] = 255;

            let y11 = i32::from(y_row1[col + 1]);
            dst1[o1] = (y11 + b_c).clamp(0, 255) as u8;
            dst1[o1 + 1] = (y11 + g_c).clamp(0, 255) as u8;
            dst1[o1 + 2] = (y11 + r_c).clamp(0, 255) as u8;
            dst1[o1 + 3] = 255;

            col += 2;
        }
        r += 2;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn nv12_to_bgra_subrect_avx2(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    x0: usize,
    y0: usize,
    rect_w: usize,
    rect_h: usize,
    color: Nv12ColorSpace,
    dst: &mut [u8],
    dst_stride: usize,
) {
    use std::arch::x86_64::*;

    let even_w = rect_w & !1;
    let even_h = rect_h & !1;
    let simd_w = even_w & !7;
    let (y_off, y_mul, r_cr, g_cb, g_cr, b_cb) = nv12_color_coeffs(color);

    let v_zero = _mm256_setzero_si256();
    let v_128 = _mm256_set1_epi32(128);
    let v_255 = _mm256_set1_epi32(255);
    let v_alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let v_y_off = _mm256_set1_epi32(y_off);
    let v_y_mul = _mm256_set1_epi32(y_mul);
    let v_r_cr = _mm256_set1_epi32(r_cr);
    let v_g_cb = _mm256_set1_epi32(g_cb);
    let v_g_cr = _mm256_set1_epi32(g_cr);
    let v_b_cb = _mm256_set1_epi32(b_cb);
    // Duplicate each Cb/Cr pair across 2 adjacent luma columns: [0,0,2,2,4,4,6,6] & [1,1,3,3,5,5,7,7]
    let cb_shuf = _mm_setr_epi8(0, 0, 2, 2, 4, 4, 6, 6, -1, -1, -1, -1, -1, -1, -1, -1);
    let cr_shuf = _mm_setr_epi8(1, 1, 3, 3, 5, 5, 7, 7, -1, -1, -1, -1, -1, -1, -1, -1);

    let mut r = 0usize;
    while r < even_h {
        let sy = y0 + r;
        let y_row0 = &y_plane[sy * y_stride + x0..sy * y_stride + x0 + even_w];
        let y_row1 = &y_plane[(sy + 1) * y_stride + x0..(sy + 1) * y_stride + x0 + even_w];
        let uv_row = &uv_plane[(sy >> 1) * uv_stride + x0..(sy >> 1) * uv_stride + x0 + even_w];
        let (row0_full, row1_full) =
            dst[sy * dst_stride..(sy + 2) * dst_stride].split_at_mut(dst_stride);
        let dst0 = &mut row0_full[x0 * 4..(x0 + even_w) * 4];
        let dst1 = &mut row1_full[x0 * 4..(x0 + even_w) * 4];

        let y0_ptr = y_row0.as_ptr();
        let y1_ptr = y_row1.as_ptr();
        let uv_ptr = uv_row.as_ptr();
        let dst0_ptr = dst0.as_mut_ptr();
        let dst1_ptr = dst1.as_mut_ptr();

        let mut col = 0usize;
        while col < simd_w {
            unsafe {
                let uv8 = _mm_loadl_epi64(uv_ptr.add(col).cast());
                let cb = _mm256_sub_epi32(_mm256_cvtepu8_epi32(_mm_shuffle_epi8(uv8, cb_shuf)), v_128);
                let cr = _mm256_sub_epi32(_mm256_cvtepu8_epi32(_mm_shuffle_epi8(uv8, cr_shuf)), v_128);

                let r_c = _mm256_add_epi32(_mm256_mullo_epi32(cr, v_r_cr), v_128);
                let g_c = _mm256_add_epi32(
                    _mm256_add_epi32(_mm256_mullo_epi32(cb, v_g_cb), _mm256_mullo_epi32(cr, v_g_cr)),
                    v_128,
                );
                let b_c = _mm256_add_epi32(_mm256_mullo_epi32(cb, v_b_cb), v_128);

                // Row 0 (8 pixels)
                let y0_raw = _mm256_cvtepu8_epi32(_mm_loadl_epi64(y0_ptr.add(col).cast()));
                let c0 = _mm256_mullo_epi32(_mm256_max_epi32(_mm256_sub_epi32(y0_raw, v_y_off), v_zero), v_y_mul);
                let b0 = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(c0, b_c), 8), v_zero), v_255);
                let g0 = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(c0, g_c), 8), v_zero), v_255);
                let r0 = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(c0, r_c), 8), v_zero), v_255);
                let bgra0 = _mm256_or_si256(
                    _mm256_or_si256(b0, _mm256_slli_epi32(g0, 8)),
                    _mm256_or_si256(_mm256_slli_epi32(r0, 16), v_alpha),
                );
                _mm256_storeu_si256(dst0_ptr.add(col * 4).cast(), bgra0);

                // Row 1 (8 pixels)
                let y1_raw = _mm256_cvtepu8_epi32(_mm_loadl_epi64(y1_ptr.add(col).cast()));
                let c1 = _mm256_mullo_epi32(_mm256_max_epi32(_mm256_sub_epi32(y1_raw, v_y_off), v_zero), v_y_mul);
                let b1 = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(c1, b_c), 8), v_zero), v_255);
                let g1 = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(c1, g_c), 8), v_zero), v_255);
                let r1 = _mm256_min_epi32(_mm256_max_epi32(_mm256_srai_epi32(_mm256_add_epi32(c1, r_c), 8), v_zero), v_255);
                let bgra1 = _mm256_or_si256(
                    _mm256_or_si256(b1, _mm256_slli_epi32(g1, 8)),
                    _mm256_or_si256(_mm256_slli_epi32(r1, 16), v_alpha),
                );
                _mm256_storeu_si256(dst1_ptr.add(col * 4).cast(), bgra1);
            }
            col += 8;
        }

        // Scalar tail for remaining <8 columns
        while col < even_w {
            let cb = i32::from(uv_row[col]) - 128;
            let cr = i32::from(uv_row[col + 1]) - 128;

            let r_c = r_cr * cr + 128;
            let g_c = g_cb * cb + g_cr * cr + 128;
            let b_c = b_cb * cb + 128;

            let o0 = col * 4;
            let o1 = o0 + 4;

            let c00 = (i32::from(y_row0[col]) - y_off).max(0) * y_mul;
            dst0[o0] = ((c00 + b_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 1] = ((c00 + g_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 2] = ((c00 + r_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 3] = 255;

            let c01 = (i32::from(y_row0[col + 1]) - y_off).max(0) * y_mul;
            dst0[o1] = ((c01 + b_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 1] = ((c01 + g_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 2] = ((c01 + r_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 3] = 255;

            let c10 = (i32::from(y_row1[col]) - y_off).max(0) * y_mul;
            dst1[o0] = ((c10 + b_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 1] = ((c10 + g_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 2] = ((c10 + r_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 3] = 255;

            let c11 = (i32::from(y_row1[col + 1]) - y_off).max(0) * y_mul;
            dst1[o1] = ((c11 + b_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 1] = ((c11 + g_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 2] = ((c11 + r_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 3] = 255;

            col += 2;
        }
        r += 2;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_codec_falls_back_to_h264_when_hevc_missing() {
        assert_eq!(
            resolve_preferred_codec(VideoCodecPreference::Auto, true),
            MediaCodec::Hevc
        );
        assert_eq!(
            resolve_preferred_codec(VideoCodecPreference::Auto, false),
            MediaCodec::H264
        );
        assert_eq!(
            resolve_preferred_codec(VideoCodecPreference::Hevc, false),
            MediaCodec::H264
        );
        assert_eq!(
            resolve_preferred_codec(VideoCodecPreference::H264, true),
            MediaCodec::H264
        );
    }

    #[test]
    fn annex_b_orders_hevc_vps_sps_pps_and_h264_sps_pps_first() {
        // HEVC NAL types: IDR=19 (0x26), PPS=34 (0x44), VPS=32 (0x40), SPS=33 (0x42)
        let hevc_nalus = vec![
            vec![0x26, 0x01, 0xaa],
            vec![0x44, 0x01, 0xcc],
            vec![0x40, 0x01, 0x11],
            vec![0x42, 0x01, 0x22],
        ];
        let mut out = Vec::new();
        build_annex_b_access_unit(MediaCodec::Hevc, &hevc_nalus, &mut out);
        assert_eq!(
            out,
            vec![
                0, 0, 0, 1, 0x40, 0x01, 0x11, // VPS
                0, 0, 0, 1, 0x42, 0x01, 0x22, // SPS
                0, 0, 0, 1, 0x44, 0x01, 0xcc, // PPS
                0, 0, 0, 1, 0x26, 0x01, 0xaa, // IDR
            ]
        );

        // H.264 NAL types: IDR=5 (0x65), PPS=8 (0x68), SPS=7 (0x67)
        let h264_nalus = vec![vec![0x65, 0xbb], vec![0x68, 0xee], vec![0x67, 0xdd]];
        build_annex_b_access_unit(MediaCodec::H264, &h264_nalus, &mut out);
        assert_eq!(
            out,
            vec![
                0, 0, 0, 1, 0x67, 0xdd, // SPS
                0, 0, 0, 1, 0x68, 0xee, // PPS
                0, 0, 0, 1, 0x65, 0xbb, // IDR
            ]
        );
    }

    #[test]
    fn full_range_nv12_preserves_light_grays_and_dark_shadows_without_clipping() {
        // 4x2 frame: neutral chroma (Cb=128, Cr=128), luma values [0, 16, 244, 255].
        // Finder's alternating row stripe is ~#F4F4F4 (Y=244); limited-range clipped it to 255!
        let y_plane = [0u8, 16, 244, 255, 0, 16, 244, 255];
        let uv_plane = [128u8, 128, 128, 128];
        let mut out = Vec::new();

        nv12_to_bgra(
            &y_plane,
            4,
            &uv_plane,
            4,
            4,
            2,
            Nv12ColorSpace {
                full_range: true,
                bt601: false,
            },
            &mut out,
        );
        // Pixel 0 (Y=0): pure black; Pixel 1 (Y=16): dark gray 16 (not crushed to 0!)
        // Pixel 2 (Y=244): light gray 244 (not clipped to 255!); Pixel 3 (Y=255): pure white
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[16, 16, 16, 255]);
        assert_eq!(&out[8..12], &[244, 244, 244, 255]);
        assert_eq!(&out[12..16], &[255, 255, 255, 255]);

        // Verify limited-range still maps Y=16 -> 0 and Y=235 -> 255.
        let y_lim = [16u8, 235, 16, 235, 16, 235, 16, 235];
        nv12_to_bgra(
            &y_lim,
            4,
            &uv_plane,
            4,
            4,
            2,
            Nv12ColorSpace {
                full_range: false,
                bt601: false,
            },
            &mut out,
        );
        assert_eq!(&out[0..4], &[0, 0, 0, 255]);
        assert_eq!(&out[4..8], &[255, 255, 255, 255]);
    }

    #[test]
    fn nv12_simd_matches_scalar_bit_for_bit_across_all_color_spaces_and_tail_widths() {
        // 74x6 exercises multiple 16-px & 8-px AVX2 chunks plus a 10-px scalar tail and stride > width.
        let width = 74usize;
        let height = 6usize;
        let stride = 80usize;
        let mut y_plane = vec![0u8; stride * height];
        let mut uv_plane = vec![0u8; stride * (height / 2)];
        for (i, b) in y_plane.iter_mut().enumerate() {
            *b = ((i * 37 + 13) & 0xff) as u8;
        }
        for (i, b) in uv_plane.iter_mut().enumerate() {
            *b = ((i * 53 + 71) & 0xff) as u8;
        }
        // Inject extreme 0/255 saturation corners to test underflow/overflow clamping.
        y_plane[0] = 0;
        y_plane[1] = 255;
        uv_plane[0] = 0;
        uv_plane[1] = 255;
        y_plane[16] = 255;
        y_plane[17] = 0;
        uv_plane[16] = 255;
        uv_plane[17] = 0;

        for full_range in [false, true] {
            for bt601 in [false, true] {
                let cs = Nv12ColorSpace { full_range, bt601 };
                let mut simd_out = Vec::new();
                nv12_to_bgra(&y_plane, stride, &uv_plane, stride, width, height, cs, &mut simd_out);

                let mut scalar_out = vec![255u8; width * height * 4];
                nv12_to_bgra_subrect_scalar(
                    &y_plane,
                    stride,
                    &uv_plane,
                    stride,
                    0,
                    0,
                    width,
                    height,
                    cs,
                    &mut scalar_out,
                    width * 4,
                );
                assert_eq!(simd_out, scalar_out, "mismatch for {cs:?}");
            }
        }
    }

    #[test]
    fn nv12_tile_diff_updates_only_changed_tiles_and_matches_full_conversion() {
        // 512x512 = 2x2 grid of 256x256 tiles.
        let w = 512usize;
        let h = 512usize;
        let cs = Nv12ColorSpace::default();
        let mut y = vec![64u8; w * h];
        let mut uv = vec![128u8; w * (h / 2)];
        let mut cache = Nv12TileDiffCache::new();
        let mut fb = blick_rfb::Framebuffer::new(1, 1);

        // 1. Initial full frame marks all 4 tiles dirty.
        cache.diff_nv12(&y, w, &uv, w, w, h, cs);
        assert!(cache.last_diff().full_frame);
        assert!(cache.apply_diff_to_fb(&mut fb, cache.last_diff()));
        let delta0 = fb.pull_delta();
        assert_eq!(delta0.dirty_tiles.len(), 4);

        // 2. Identical frame reports zero changes and does not bump generation.
        let gen_before = fb.generation();
        cache.diff_nv12(&y, w, &uv, w, w, h, cs);
        assert!(!cache.last_diff().any_changed());
        assert!(!cache.apply_diff_to_fb(&mut fb, cache.last_diff()));
        assert_eq!(fb.generation(), gen_before);

        // 3. Modify interior pixel in tile (1, 1) at (300, 300) -> ONLY tile (1, 1) dirty.
        y[300 * w + 300] = 240;
        cache.diff_nv12(&y, w, &uv, w, w, h, cs);
        assert_eq!(cache.last_diff().dirty_tiles.len(), 1);
        assert_eq!(cache.last_diff().dirty_tiles[0].0, 1);
        assert_eq!(cache.last_diff().dirty_tiles[0].1, 1);
        assert_eq!(cache.last_diff().dirty_tiles[0].2, 0);
        assert!(cache.apply_diff_to_fb(&mut fb, cache.last_diff()));
        let delta2 = fb.pull_delta();
        assert_eq!(delta2.dirty_tiles.len(), 1);
        assert_eq!((delta2.dirty_tiles[0].tile_x, delta2.dirty_tiles[0].tile_y), (1, 1));

        // 4. Modify left border of tile (1, 0) at (256, 10) -> dirties (1, 0) AND neighbor (0, 0).
        y[10 * w + 256] = 200;
        uv[(10 / 2) * w + 256] = 160;
        cache.diff_nv12(&y, w, &uv, w, w, h, cs);
        assert_eq!(cache.last_diff().dirty_tiles.len(), 1);
        assert_ne!(cache.last_diff().dirty_tiles[0].2 & EDGE_LEFT, 0);
        assert!(cache.apply_diff_to_fb(&mut fb, cache.last_diff()));
        let delta3 = fb.pull_delta();
        assert_eq!(delta3.dirty_tiles.len(), 2);

        // 5. Pixel-for-pixel equality with full-frame reference conversion.
        let mut ref_bgra = Vec::new();
        nv12_to_bgra(&y, w, &uv, w, w, h, cs, &mut ref_bgra);
        assert_eq!(fb.pixels(), ref_bgra.as_slice());
    }
}
