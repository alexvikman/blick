//! Low-overhead flight-recorder profiler for RFB connection milestones, wire/decode timings,
//! High Performance SRTP video/audio pipelines, GPU presentation latency, and input diagnostics.
//!
//! Writes structured JSONL events asynchronously on a dedicated background thread (never blocking
//! TCP/UDP I/O or the GPUI render thread) to `<config_dir>/Blick/profiles/latest.jsonl` alongside
//! a human-readable percentile summary at `<config_dir>/Blick/profiles/latest-summary.txt`.
//! Never logs credentials, usernames, passwords, or clipboard text.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use serde::Serialize;

/// Process-wide opt-in flag set via `--profile` CLI argument or `BLICK_PROFILE=1` env var.
static GLOBAL_PROFILING: AtomicBool = AtomicBool::new(false);

/// Enable or disable automatic session profiling for newly created sessions.
pub fn set_global_profiling_enabled(enabled: bool) {
    GLOBAL_PROFILING.store(enabled, Ordering::Relaxed);
}

/// Returns true when profiling is enabled via CLI flag (`--profile`) or `BLICK_PROFILE=1`.
pub fn is_global_profiling_enabled() -> bool {
    if GLOBAL_PROFILING.load(Ordering::Relaxed) {
        return true;
    }
    std::env::var("BLICK_PROFILE")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on" | "yes"))
}

/// Maximum events recorded per session (~6–8 MB JSONL cap).
const MAX_EVENTS_PER_SESSION: usize = 60_000;
/// Maximum historical lifecycle/layout events retained in RAM so mid-session `Record Profile`
/// always includes connection startup milestones and virtual display transitions.
const MAX_LIFECYCLE_HISTORY: usize = 64;
/// Sentinel indicating no decoded frame timestamp has been recorded yet.
const NO_DECODE_TS: u64 = u64::MAX;

/// Lightweight lock-free snapshot of recent decode/present timings for the Diagnostics drawer.
#[derive(Debug, Clone, Copy, Default)]
pub struct LiveTelemetrySnapshot {
    pub decode_us: u64,
    pub nv12_diff_us: u64,
    pub tile_write_us: u64,
    pub present_us: u64,
    pub dirty_tiles: u32,
    pub lag_ms: u64,
    pub has_lag: bool,
}

/// Structured profiling event emitted across `blick-rfb` and `blick-app`.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "ev", rename_all = "snake_case")]
pub enum ProfileEvent {
    Milestone {
        t_ms: u64,
        stage: &'static str,
        detail: String,
    },
    DisplayLayout {
        t_ms: u64,
        fb_w: u32,
        fb_h: u32,
        is_virtual: bool,
        density: f32,
        screens: usize,
    },
    VdResizeSent {
        t_ms: u64,
        req_w: u16,
        req_h: u16,
        pix_w: u16,
        pix_h: u16,
        dynamic: bool,
    },
    FrameDecoded {
        t_ms: u64,
        fbu_id: u64,
        inter_frame_ms: u64,
        fbu_us: u64,
        read_us: u64,
        decode_us: u64,
        blit_us: u64,
        wire_bytes: u64,
        rects: u32,
        pixels: u64,
        encoding: &'static str,
        detail: &'static str,
    },
    MediaFrameDecoded {
        t_ms: u64,
        codec: &'static str,
        display_index: u8,
        width: u32,
        height: u32,
        inter_frame_ms: u64,
        decode_us: u64,
        nv12_diff_us: u64,
        tile_write_us: u64,
        dirty_tiles: u32,
        wire_bytes: u64,
        is_keyframe: bool,
    },
    FramePresented {
        t_ms: u64,
        generation: u64,
        lag_ms: Option<u64>,
        present_us: u64,
        dirty_tiles: u32,
        fb_w: u32,
        fb_h: u32,
        surface_w: u32,
        surface_h: u32,
    },
    Input {
        t_ms: u64,
        kind: &'static str,
        detail: String,
        captured: bool,
        sent: bool,
    },
    Error {
        t_ms: u64,
        message: String,
    },
}

enum ProfilerMsg {
    SeedHistory(Vec<ProfileEvent>),
    Event(ProfileEvent),
    AudioStats { packets: u64, bytes: u64 },
    FlushSummary,
}

/// Thread-safe handle to a session's opt-in background flight-recorder profiler.
///
/// Off by default (spawns no thread and touches no files) unless enabled via `--profile`,
/// `BLICK_PROFILE=1`, or [`Self::start_recording`] from the UI. Retains a tiny bounded ring of
/// connection milestones in RAM so starting recording mid-session still produces a complete summary.
pub struct SessionProfiler {
    host_label: String,
    started_at: Instant,
    enabled: AtomicBool,
    tx: Mutex<Option<SyncSender<ProfilerMsg>>>,
    lifecycle_history: Mutex<Vec<ProfileEvent>>,
    last_decoded_t_ms: AtomicU64,
    last_media_decoded_t_ms: AtomicU64,
    first_frame_painted: AtomicBool,
    // Lock-free live telemetry updated on every frame (even when disk recording is off).
    live_decode_us: AtomicU64,
    live_nv12_diff_us: AtomicU64,
    live_tile_write_us: AtomicU64,
    live_present_us: AtomicU64,
    live_dirty_tiles: AtomicU32,
    live_lag_ms: AtomicU64,
    // Audio counters flushed periodically during recording so 100 Hz audio doesn't flood JSONL.
    pending_audio_pkts: AtomicU64,
    pending_audio_bytes: AtomicU64,
    jsonl_path: PathBuf,
    summary_path: PathBuf,
}

impl SessionProfiler {
    /// Directory where session profile logs and summaries are saved.
    pub fn profiles_dir() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("Blick")
            .join("profiles")
    }

    /// Create a session profiler. Only starts the background writer thread immediately if
    /// `--profile` or `BLICK_PROFILE=1` is active; otherwise stays completely dormant until
    /// [`Self::start_recording`] is called.
    pub fn start(host_label: &str) -> Self {
        let dir = Self::profiles_dir();
        let jsonl_path = dir.join("latest.jsonl");
        let summary_path = dir.join("latest-summary.txt");
        let profiler = Self {
            host_label: host_label.to_string(),
            started_at: Instant::now(),
            enabled: AtomicBool::new(false),
            tx: Mutex::new(None),
            lifecycle_history: Mutex::new(Vec::with_capacity(16)),
            last_decoded_t_ms: AtomicU64::new(NO_DECODE_TS),
            last_media_decoded_t_ms: AtomicU64::new(NO_DECODE_TS),
            first_frame_painted: AtomicBool::new(false),
            live_decode_us: AtomicU64::new(0),
            live_nv12_diff_us: AtomicU64::new(0),
            live_tile_write_us: AtomicU64::new(0),
            live_present_us: AtomicU64::new(0),
            live_dirty_tiles: AtomicU32::new(0),
            live_lag_ms: AtomicU64::new(NO_DECODE_TS),
            pending_audio_pkts: AtomicU64::new(0),
            pending_audio_bytes: AtomicU64::new(0),
            jsonl_path,
            summary_path,
        };
        if is_global_profiling_enabled() {
            profiler.start_recording();
        }
        profiler
    }

    /// Start recording this session to `latest.jsonl` + `latest-summary.txt`.
    pub fn start_recording(&self) {
        let mut guard = self.tx.lock();
        if guard.is_none() {
            let (tx, rx) = mpsc::sync_channel::<ProfilerMsg>(4096);
            let host = self.host_label.clone();
            let j_path = self.jsonl_path.clone();
            let s_path = self.summary_path.clone();
            let record_start_ms = self.elapsed_ms();
            let _ = std::thread::Builder::new()
                .name("blick-profiler".to_string())
                .spawn(move || run_writer_thread(host, j_path, s_path, record_start_ms, rx));
            // Replay retained startup milestones / layout events so mid-session recordings have full context.
            let history = self.lifecycle_history.lock().clone();
            if !history.is_empty() {
                let _ = tx.try_send(ProfilerMsg::SeedHistory(history));
            }
            self.pending_audio_pkts.store(0, Ordering::Relaxed);
            self.pending_audio_bytes.store(0, Ordering::Relaxed);
            *guard = Some(tx);
        }
        self.enabled.store(true, Ordering::Release);
    }

    /// Stop recording, flush `latest-summary.txt`, and shut down the background writer thread.
    pub fn stop_recording(&self) {
        self.flush_pending_audio();
        self.enabled.store(false, Ordering::Release);
        let mut guard = self.tx.lock();
        if let Some(tx) = guard.take() {
            let _ = tx.try_send(ProfilerMsg::FlushSummary);
            drop(tx);
        }
    }

    /// Lock-free snapshot of recent live decode & present timings for the Diagnostics drawer.
    pub fn live_telemetry(&self) -> LiveTelemetrySnapshot {
        let lag = self.live_lag_ms.load(Ordering::Relaxed);
        LiveTelemetrySnapshot {
            decode_us: self.live_decode_us.load(Ordering::Relaxed),
            nv12_diff_us: self.live_nv12_diff_us.load(Ordering::Relaxed),
            tile_write_us: self.live_tile_write_us.load(Ordering::Relaxed),
            present_us: self.live_present_us.load(Ordering::Relaxed),
            dirty_tiles: self.live_dirty_tiles.load(Ordering::Relaxed),
            lag_ms: if lag == NO_DECODE_TS { 0 } else { lag },
            has_lag: lag != NO_DECODE_TS,
        }
    }

    /// Path to the latest JSONL trace file.
    pub fn jsonl_path(&self) -> &Path {
        &self.jsonl_path
    }

    /// Path to the latest human-readable summary file.
    pub fn summary_path(&self) -> &Path {
        &self.summary_path
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, enabled: bool) {
        if enabled {
            self.start_recording();
        } else {
            self.stop_recording();
        }
    }

    #[inline]
    pub fn elapsed_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn push_lifecycle_history(&self, ev: ProfileEvent) {
        let mut hist = self.lifecycle_history.lock();
        if hist.len() >= MAX_LIFECYCLE_HISTORY {
            hist.remove(0);
        }
        hist.push(ev);
    }

    /// Record a named connection/session lifecycle milestone.
    pub fn milestone(&self, stage: &'static str, detail: impl Into<String>) {
        let ev = ProfileEvent::Milestone {
            t_ms: self.elapsed_ms(),
            stage,
            detail: detail.into(),
        };
        self.push_lifecycle_history(ev.clone());
        self.emit(ev);
    }

    /// Record an `AppleDisplayLayout` (`0x451`) change.
    pub fn display_layout(
        &self,
        fb_w: u32,
        fb_h: u32,
        is_virtual: bool,
        density: f32,
        screens: usize,
    ) {
        let ev = ProfileEvent::DisplayLayout {
            t_ms: self.elapsed_ms(),
            fb_w,
            fb_h,
            is_virtual,
            density,
            screens,
        };
        self.push_lifecycle_history(ev.clone());
        self.emit(ev);
    }

    /// Record an outbound `SetDisplayConfiguration` (`0x1d`) virtual display request.
    pub fn vd_resize_sent(&self, req_w: u16, req_h: u16, pix_w: u16, pix_h: u16, dynamic: bool) {
        let ev = ProfileEvent::VdResizeSent {
            t_ms: self.elapsed_ms(),
            req_w,
            req_h,
            pix_w,
            pix_h,
            dynamic,
        };
        self.push_lifecycle_history(ev.clone());
        self.emit(ev);
    }

    /// Record a decoded RFB framebuffer update and stamp `last_decoded_t_ms` for presentation lag tracking.
    #[allow(clippy::too_many_arguments)]
    pub fn frame_decoded(
        &self,
        fbu_id: u64,
        inter_frame_ms: u64,
        fbu_us: u64,
        read_us: u64,
        decode_us: u64,
        blit_us: u64,
        wire_bytes: u64,
        rects: u32,
        pixels: u64,
        encoding: &'static str,
        detail: &'static str,
    ) {
        let t_ms = self.elapsed_ms();
        self.last_decoded_t_ms.store(t_ms, Ordering::Release);
        self.live_decode_us.store(decode_us, Ordering::Relaxed);
        self.emit(ProfileEvent::FrameDecoded {
            t_ms,
            fbu_id,
            inter_frame_ms,
            fbu_us,
            read_us,
            decode_us,
            blit_us,
            wire_bytes,
            rects,
            pixels,
            encoding,
            detail,
        });
    }

    /// Record a decoded High Performance SRTP video frame (Media Foundation / VideoToolbox)
    /// and update live telemetry + `last_decoded_t_ms` so decode->paint lag is exact in HP mode.
    #[allow(clippy::too_many_arguments)]
    pub fn media_frame_decoded(
        &self,
        codec: &'static str,
        display_index: u8,
        width: u32,
        height: u32,
        decode_us: u64,
        nv12_diff_us: u64,
        tile_write_us: u64,
        dirty_tiles: u32,
        wire_bytes: u64,
        is_keyframe: bool,
    ) {
        let t_ms = self.elapsed_ms();
        let prev = self.last_media_decoded_t_ms.swap(t_ms, Ordering::AcqRel);
        let inter_frame_ms = if prev == NO_DECODE_TS {
            0
        } else {
            t_ms.saturating_sub(prev)
        };
        if display_index == 0 {
            self.last_decoded_t_ms.store(t_ms, Ordering::Release);
            self.live_decode_us.store(decode_us, Ordering::Relaxed);
            self.live_nv12_diff_us.store(nv12_diff_us, Ordering::Relaxed);
            self.live_tile_write_us.store(tile_write_us, Ordering::Relaxed);
            self.live_dirty_tiles.store(dirty_tiles, Ordering::Relaxed);
        }
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        self.flush_pending_audio();
        self.emit(ProfileEvent::MediaFrameDecoded {
            t_ms,
            codec,
            display_index,
            width,
            height,
            inter_frame_ms,
            decode_us,
            nv12_diff_us,
            tile_write_us,
            dirty_tiles,
            wire_bytes,
            is_keyframe,
        });
    }

    /// Record a received/decoded High Performance AAC-ELD audio packet without flooding JSONL.
    #[inline]
    pub fn media_audio_packet(&self, payload_bytes: u64) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        let pkts = self.pending_audio_pkts.fetch_add(1, Ordering::Relaxed) + 1;
        self.pending_audio_bytes
            .fetch_add(payload_bytes, Ordering::Relaxed);
        if pkts.is_multiple_of(100) {
            self.flush_pending_audio();
        }
    }

    fn flush_pending_audio(&self) {
        let packets = self.pending_audio_pkts.swap(0, Ordering::AcqRel);
        if packets == 0 {
            return;
        }
        let bytes = self.pending_audio_bytes.swap(0, Ordering::AcqRel);
        if let Some(ref tx) = *self.tx.lock() {
            let _ = tx.try_send(ProfilerMsg::AudioStats { packets, bytes });
        }
    }

    /// Record a GPUI / Metal / D3D11 presentation with exact upload/copy time and decode->paint lag.
    #[allow(clippy::too_many_arguments)]
    pub fn frame_presented(
        &self,
        generation: u64,
        present_us: u64,
        fb_w: u32,
        fb_h: u32,
        surface_w: u32,
        surface_h: u32,
    ) {
        self.frame_presented_with_tiles(
            generation, present_us, 0, fb_w, fb_h, surface_w, surface_h,
        );
    }

    /// Record a GPUI presentation including dirty tile count (used by Windows D3D11 tile renderer).
    #[allow(clippy::too_many_arguments)]
    pub fn frame_presented_with_tiles(
        &self,
        generation: u64,
        present_us: u64,
        dirty_tiles: u32,
        fb_w: u32,
        fb_h: u32,
        surface_w: u32,
        surface_h: u32,
    ) {
        let t_ms = self.elapsed_ms();
        self.live_present_us.store(present_us, Ordering::Relaxed);
        if dirty_tiles > 0 {
            self.live_dirty_tiles.store(dirty_tiles, Ordering::Relaxed);
        }
        let decoded_ms = self.last_decoded_t_ms.load(Ordering::Acquire);
        let lag_ms = if decoded_ms == NO_DECODE_TS {
            None
        } else {
            let lag = t_ms.saturating_sub(decoded_ms);
            self.live_lag_ms.store(lag, Ordering::Relaxed);
            Some(lag)
        };
        if !self.first_frame_painted.swap(true, Ordering::AcqRel) {
            self.milestone(
                "first_frame_painted",
                format!("{fb_w}x{fb_h} -> surface {surface_w}x{surface_h} (present {present_us}us)"),
            );
        }
        self.emit(ProfileEvent::FramePresented {
            t_ms,
            generation,
            lag_ms,
            present_us,
            dirty_tiles,
            fb_w,
            fb_h,
            surface_w,
            surface_h,
        });
    }

    /// Record a keyboard/input routing decision (never logs raw passwords).
    pub fn input(&self, kind: &'static str, detail: impl Into<String>, captured: bool, sent: bool) {
        self.emit(ProfileEvent::Input {
            t_ms: self.elapsed_ms(),
            kind,
            detail: detail.into(),
            captured,
            sent,
        });
    }

    /// Record a session error.
    pub fn error(&self, message: impl Into<String>) {
        self.emit(ProfileEvent::Error {
            t_ms: self.elapsed_ms(),
            message: message.into(),
        });
    }

    /// Ask the background writer to flush the summary file right now.
    pub fn flush_summary(&self) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        self.flush_pending_audio();
        if let Some(ref tx) = *self.tx.lock() {
            let _ = tx.try_send(ProfilerMsg::FlushSummary);
        }
    }

    fn emit(&self, ev: ProfileEvent) {
        // Fast lock-free exit when profiling is disabled (single atomic load).
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        if let Some(ref tx) = *self.tx.lock() {
            let _ = tx.try_send(ProfilerMsg::Event(ev));
        }
    }
}

impl Drop for SessionProfiler {
    fn drop(&mut self) {
        self.flush_pending_audio();
        if let Some(tx) = self.tx.get_mut().take() {
            let _ = tx.try_send(ProfilerMsg::FlushSummary);
        }
    }
}

struct Aggregator {
    record_start_ms: u64,
    milestones: Vec<(u64, &'static str, String)>,
    layouts: Vec<(u64, u32, u32, bool, f32, usize)>,
    vd_resizes: Vec<(u64, u16, u16, u16, u16, bool)>,
    // Standard RFB FBU metrics
    fbu_us: Vec<u64>,
    read_us: Vec<u64>,
    decode_us: Vec<u64>,
    blit_us: Vec<u64>,
    inter_frame_ms: Vec<u64>,
    wire_bytes_total: u64,
    wire_bytes_per_frame: Vec<u64>,
    pixels_total: u64,
    encoding_counts: BTreeMap<String, u64>,
    // High Performance SRTP video/audio metrics
    hp_codec: Option<&'static str>,
    hp_last_dims: Option<(u32, u32)>,
    hp_keyframes: u64,
    hp_decode_us: Vec<u64>,
    hp_nv12_diff_us: Vec<u64>,
    hp_tile_write_us: Vec<u64>,
    hp_total_us: Vec<u64>,
    hp_dirty_tiles: Vec<u64>,
    hp_inter_frame_ms: Vec<u64>,
    hp_wire_bytes_total: u64,
    hp_wire_bytes_per_frame: Vec<u64>,
    hp_audio_packets: u64,
    hp_audio_bytes: u64,
    // Presentation metrics
    present_us: Vec<u64>,
    present_tiles: Vec<u64>,
    present_lag_ms: Vec<u64>,
    // Input & errors
    inputs_total: u64,
    inputs_captured: u64,
    inputs_sent: u64,
    recent_inputs: Vec<String>,
    errors: Vec<(u64, String)>,
    last_t_ms: u64,
}

impl Aggregator {
    fn new(record_start_ms: u64) -> Self {
        Self {
            record_start_ms,
            milestones: Vec::new(),
            layouts: Vec::new(),
            vd_resizes: Vec::new(),
            fbu_us: Vec::new(),
            read_us: Vec::new(),
            decode_us: Vec::new(),
            blit_us: Vec::new(),
            inter_frame_ms: Vec::new(),
            wire_bytes_total: 0,
            wire_bytes_per_frame: Vec::new(),
            pixels_total: 0,
            encoding_counts: BTreeMap::new(),
            hp_codec: None,
            hp_last_dims: None,
            hp_keyframes: 0,
            hp_decode_us: Vec::new(),
            hp_nv12_diff_us: Vec::new(),
            hp_tile_write_us: Vec::new(),
            hp_total_us: Vec::new(),
            hp_dirty_tiles: Vec::new(),
            hp_inter_frame_ms: Vec::new(),
            hp_wire_bytes_total: 0,
            hp_wire_bytes_per_frame: Vec::new(),
            hp_audio_packets: 0,
            hp_audio_bytes: 0,
            present_us: Vec::new(),
            present_tiles: Vec::new(),
            present_lag_ms: Vec::new(),
            inputs_total: 0,
            inputs_captured: 0,
            inputs_sent: 0,
            recent_inputs: Vec::new(),
            errors: Vec::new(),
            last_t_ms: record_start_ms,
        }
    }

    fn record(&mut self, ev: &ProfileEvent) {
        match ev {
            ProfileEvent::Milestone {
                t_ms,
                stage,
                detail,
            } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.milestones.push((*t_ms, stage, detail.clone()));
            }
            ProfileEvent::DisplayLayout {
                t_ms,
                fb_w,
                fb_h,
                is_virtual,
                density,
                screens,
            } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.layouts
                    .push((*t_ms, *fb_w, *fb_h, *is_virtual, *density, *screens));
            }
            ProfileEvent::VdResizeSent {
                t_ms,
                req_w,
                req_h,
                pix_w,
                pix_h,
                dynamic,
            } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.vd_resizes
                    .push((*t_ms, *req_w, *req_h, *pix_w, *pix_h, *dynamic));
            }
            ProfileEvent::FrameDecoded {
                t_ms,
                inter_frame_ms,
                fbu_us,
                read_us,
                decode_us,
                blit_us,
                wire_bytes,
                pixels,
                encoding,
                detail,
                ..
            } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.fbu_us.push(*fbu_us);
                self.read_us.push(*read_us);
                self.decode_us.push(*decode_us);
                self.blit_us.push(*blit_us);
                if *inter_frame_ms > 0 {
                    self.inter_frame_ms.push(*inter_frame_ms);
                }
                self.wire_bytes_total = self.wire_bytes_total.saturating_add(*wire_bytes);
                self.wire_bytes_per_frame.push(*wire_bytes);
                self.pixels_total = self.pixels_total.saturating_add(*pixels);
                let key = if detail.is_empty() {
                    (*encoding).to_string()
                } else {
                    format!("{encoding}/{detail}")
                };
                *self.encoding_counts.entry(key).or_insert(0) += 1;
            }
            ProfileEvent::MediaFrameDecoded {
                t_ms,
                codec,
                width,
                height,
                inter_frame_ms,
                decode_us,
                nv12_diff_us,
                tile_write_us,
                dirty_tiles,
                wire_bytes,
                is_keyframe,
                ..
            } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.hp_codec = Some(*codec);
                self.hp_last_dims = Some((*width, *height));
                if *is_keyframe {
                    self.hp_keyframes += 1;
                }
                self.hp_decode_us.push(*decode_us);
                self.hp_nv12_diff_us.push(*nv12_diff_us);
                self.hp_tile_write_us.push(*tile_write_us);
                self.hp_total_us
                    .push(decode_us.saturating_add(*nv12_diff_us).saturating_add(*tile_write_us));
                self.hp_dirty_tiles.push(u64::from(*dirty_tiles));
                if *inter_frame_ms > 0 {
                    self.hp_inter_frame_ms.push(*inter_frame_ms);
                }
                self.hp_wire_bytes_total = self.hp_wire_bytes_total.saturating_add(*wire_bytes);
                self.hp_wire_bytes_per_frame.push(*wire_bytes);
                let key = format!("HP {codec}");
                *self.encoding_counts.entry(key).or_insert(0) += 1;
            }
            ProfileEvent::FramePresented {
                t_ms,
                lag_ms,
                present_us,
                dirty_tiles,
                ..
            } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.present_us.push(*present_us);
                if *dirty_tiles > 0 {
                    self.present_tiles.push(u64::from(*dirty_tiles));
                }
                if let Some(lag) = lag_ms {
                    self.present_lag_ms.push(*lag);
                }
            }
            ProfileEvent::Input {
                t_ms,
                kind,
                detail,
                captured,
                sent,
            } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.inputs_total += 1;
                if *captured {
                    self.inputs_captured += 1;
                }
                if *sent {
                    self.inputs_sent += 1;
                }
                if self.recent_inputs.len() < 40 {
                    self.recent_inputs.push(format!(
                        "{t_ms}ms {kind} [{detail}] captured={captured} sent={sent}"
                    ));
                }
            }
            ProfileEvent::Error { t_ms, message } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.errors.push((*t_ms, message.clone()));
            }
        }
    }

    fn render_summary(&self, host: &str) -> String {
        use std::fmt::Write as _;
        let mut s = String::new();
        let session_secs = (self.last_t_ms as f64 / 1000.0).max(0.001);
        let rec_ms = self.last_t_ms.saturating_sub(self.record_start_ms);
        let rec_secs = (rec_ms as f64 / 1000.0).max(0.001);
        let total_decoded = self.fbu_us.len() + self.hp_decode_us.len();
        let total_wire = self.wire_bytes_total.saturating_add(self.hp_wire_bytes_total);
        let mb_total = total_wire as f64 / (1024.0 * 1024.0);
        let avg_fps = total_decoded as f64 / rec_secs;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let present_label = if cfg!(target_os = "macos") {
            "Metal NV12 copy (us) "
        } else if cfg!(target_os = "windows") {
            "D3D11 tile upload(us)"
        } else {
            "GPU tile upload (us) "
        };

        let _ = writeln!(s, "=== Blick Session Profile Summary ===");
        let _ = writeln!(
            s,
            "Host: {host} | OS: {}/{}",
            std::env::consts::OS,
            std::env::consts::ARCH
        );
        let _ = writeln!(s, "Timestamp (unix): {ts}");
        if self.record_start_ms > 500 {
            let _ = writeln!(
                s,
                "Recorded: {:.2}s (session {:.2}s) | Decoded: {} ({:.1} fps avg) | Presented: {} | Wire: {:.2} MiB ({:.2} MiB/s)",
                rec_secs,
                session_secs,
                total_decoded,
                avg_fps,
                self.present_us.len(),
                mb_total,
                mb_total / rec_secs
            );
        } else {
            let _ = writeln!(
                s,
                "Duration: {:.2}s | Decoded: {} ({:.1} fps avg) | Presented: {} | Wire: {:.2} MiB ({:.2} MiB/s)",
                rec_secs,
                total_decoded,
                avg_fps,
                self.present_us.len(),
                mb_total,
                mb_total / rec_secs
            );
        }

        let _ = writeln!(s, "\n--- Startup & Lifecycle Milestones ---");
        for (t, stage, detail) in &self.milestones {
            let _ = writeln!(s, "  +{t:>6} ms  {stage:<24} {detail}");
        }

        if !self.vd_resizes.is_empty() || !self.layouts.is_empty() {
            let _ = writeln!(s, "\n--- Virtual Display & Layout Events ---");
            for (t, rw, rh, pw, ph, dyn_flag) in &self.vd_resizes {
                let _ = writeln!(
                    s,
                    "  +{t:>6} ms  VD_CONFIG_SENT           req={rw}x{rh}pt -> pix={pw}x{ph} dynamic={dyn_flag}"
                );
            }
            for (t, w, h, virt, dens, sc) in &self.layouts {
                let _ = writeln!(
                    s,
                    "  +{t:>6} ms  APPLE_LAYOUT_0x451       fb={w}x{h} virtual={virt} density={dens:.1}x screens={sc}"
                );
            }
        }

        if !self.hp_decode_us.is_empty() || self.hp_audio_packets > 0 {
            let codec = self.hp_codec.unwrap_or("SRTP");
            let dims = self
                .hp_last_dims
                .map(|(w, h)| format!("{w}x{h}"))
                .unwrap_or_else(|| "unknown".to_string());
            let video_mbps = (self.hp_wire_bytes_total as f64 * 8.0) / (rec_secs * 1_000_000.0);
            let audio_kbps = (self.hp_audio_bytes as f64 * 8.0) / (rec_secs * 1_000.0);
            let _ = writeln!(s, "\n--- High Performance SRTP Video & Audio ---");
            let _ = writeln!(
                s,
                "  Stream               : {codec} {dims} | frames={} (keyframes={}) | {:.2} Mbps video | audio={} pkts ({:.0} kbps)",
                self.hp_decode_us.len(),
                self.hp_keyframes,
                video_mbps,
                self.hp_audio_packets,
                audio_kbps,
            );
            let _ = writeln!(
                s,
                "  Decode total (us)    : {}",
                percentiles_str(&self.hp_total_us)
            );
            let _ = writeln!(
                s,
                "    HW/MFT decode (us) : {}",
                percentiles_str(&self.hp_decode_us)
            );
            let _ = writeln!(
                s,
                "    NV12 tile diff (us): {}",
                percentiles_str(&self.hp_nv12_diff_us)
            );
            let _ = writeln!(
                s,
                "    AVX2 tile write(us): {}",
                percentiles_str(&self.hp_tile_write_us)
            );
            let _ = writeln!(
                s,
                "  Dirty tiles / frame  : {}",
                percentiles_str(&self.hp_dirty_tiles)
            );
            let _ = writeln!(
                s,
                "  Inter-frame gap (ms) : {}",
                percentiles_str(&self.hp_inter_frame_ms)
            );
            let _ = writeln!(
                s,
                "  NALU bytes / frame   : {}",
                percentiles_str(&self.hp_wire_bytes_per_frame)
            );
        }

        if !self.fbu_us.is_empty() || self.hp_decode_us.is_empty() {
            let _ = writeln!(s, "\n--- RFB Frame Timing Percentiles ---");
            let _ = writeln!(
                s,
                "  FBU total (us)       : {}",
                percentiles_str(&self.fbu_us)
            );
            let _ = writeln!(
                s,
                "    wire read+aes (us) : {}",
                percentiles_str(&self.read_us)
            );
            let _ = writeln!(
                s,
                "    CPU decode (us)    : {}",
                percentiles_str(&self.decode_us)
            );
            let _ = writeln!(
                s,
                "    fb lock+blit (us)  : {}",
                percentiles_str(&self.blit_us)
            );
            let _ = writeln!(
                s,
                "  Inter-frame gap (ms) : {}",
                percentiles_str(&self.inter_frame_ms)
            );
            let _ = writeln!(
                s,
                "  Wire bytes / FBU     : {}",
                percentiles_str(&self.wire_bytes_per_frame)
            );
        }

        let _ = writeln!(s, "\n--- Presentation Percentiles ---");
        let _ = writeln!(
            s,
            "  {present_label}: {}",
            percentiles_str(&self.present_us)
        );
        if !self.present_tiles.is_empty() {
            let _ = writeln!(
                s,
                "  Uploaded tiles/frame : {}",
                percentiles_str(&self.present_tiles)
            );
        }
        let _ = writeln!(
            s,
            "  Decode->Paint lag(ms): {}",
            percentiles_str(&self.present_lag_ms)
        );

        let _ = writeln!(s, "\n--- Encoding Breakdown ---");
        for (k, v) in &self.encoding_counts {
            let _ = writeln!(s, "  {k:<28} {v}");
        }

        if self.inputs_total > 0 {
            let _ = writeln!(
                s,
                "\n--- Input Routing (total={}, captured={}, sent={}) ---",
                self.inputs_total, self.inputs_captured, self.inputs_sent
            );
            for line in &self.recent_inputs {
                let _ = writeln!(s, "  {line}");
            }
        }

        if !self.errors.is_empty() {
            let _ = writeln!(s, "\n--- Errors ---");
            for (t, msg) in &self.errors {
                let _ = writeln!(s, "  +{t:>6} ms  {msg}");
            }
        }
        s
    }
}

fn percentiles_str(samples: &[u64]) -> String {
    if samples.is_empty() {
        return "n=0".to_string();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let p = |pct: f64| -> u64 {
        let idx = ((sorted.len() - 1) as f64 * pct).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    };
    let avg = sorted.iter().sum::<u64>() / (sorted.len() as u64);
    format!(
        "n={} avg={} p50={} p95={} p99={} max={}",
        sorted.len(),
        avg,
        p(0.50),
        p(0.95),
        p(0.99),
        sorted[sorted.len() - 1]
    )
}

fn open_private_log_file(path: &std::path::Path) -> Option<File> {
    if let Some(parent) = path.parent() {
        match fs::symlink_metadata(parent) {
            Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => return None,
            Ok(_) => {}
            Err(_) => {
                fs::create_dir_all(parent).ok()?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                }
            }
        }
    }
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return None;
    }
    let mut opts = fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path).ok()
}

fn write_private_summary(path: &std::path::Path, content: &str) {
    if let Some(mut f) = open_private_log_file(path) {
        let _ = f.write_all(content.as_bytes());
    }
}

fn run_writer_thread(
    host: String,
    jsonl_path: PathBuf,
    summary_path: PathBuf,
    record_start_ms: u64,
    rx: mpsc::Receiver<ProfilerMsg>,
) {
    let mut writer = open_private_log_file(&jsonl_path).map(BufWriter::new);
    let mut agg = Aggregator::new(record_start_ms);
    let mut written = 0usize;
    let mut last_flush = Instant::now();

    while let Ok(msg) = rx.recv() {
        match msg {
            ProfilerMsg::SeedHistory(events) => {
                for ev in events {
                    agg.record(&ev);
                    if written < MAX_EVENTS_PER_SESSION
                        && let Some(ref mut w) = writer
                        && let Ok(line) = serde_json::to_string(&ev)
                    {
                        let _ = writeln!(w, "{line}");
                        written += 1;
                    }
                }
            }
            ProfilerMsg::AudioStats { packets, bytes } => {
                agg.hp_audio_packets = agg.hp_audio_packets.saturating_add(packets);
                agg.hp_audio_bytes = agg.hp_audio_bytes.saturating_add(bytes);
            }
            ProfilerMsg::Event(ev) => {
                let immediate_flush = matches!(
                    ev,
                    ProfileEvent::Milestone { .. } | ProfileEvent::Error { .. }
                );
                agg.record(&ev);
                if written < MAX_EVENTS_PER_SESSION
                    && let Some(ref mut w) = writer
                    && let Ok(line) = serde_json::to_string(&ev)
                {
                    let _ = writeln!(w, "{line}");
                    written += 1;
                }
                if immediate_flush || last_flush.elapsed().as_secs() >= 2 {
                    if let Some(ref mut w) = writer {
                        let _ = w.flush();
                    }
                    write_private_summary(&summary_path, &agg.render_summary(&host));
                    last_flush = Instant::now();
                }
            }
            ProfilerMsg::FlushSummary => {
                if let Some(ref mut w) = writer {
                    let _ = w.flush();
                }
                write_private_summary(&summary_path, &agg.render_summary(&host));
                last_flush = Instant::now();
            }
        }
    }

    if let Some(ref mut w) = writer {
        let _ = w.flush();
    }
    write_private_summary(&summary_path, &agg.render_summary(&host));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregator_computes_percentiles_and_summary() {
        let mut agg = Aggregator::new(0);
        agg.record(&ProfileEvent::Milestone {
            t_ms: 120,
            stage: "tcp_connected",
            detail: "mac.local:5900".to_string(),
        });
        for i in 1..=10 {
            agg.record(&ProfileEvent::FrameDecoded {
                t_ms: i * 16,
                fbu_id: i,
                inter_frame_ms: 16,
                fbu_us: i * 100,
                read_us: i * 40,
                decode_us: i * 50,
                blit_us: i * 10,
                wire_bytes: 2048,
                rects: 1,
                pixels: 64_000,
                encoding: "Apple DCT",
                detail: "full",
            });
            agg.record(&ProfileEvent::FramePresented {
                t_ms: i * 16 + 2,
                generation: i,
                lag_ms: Some(2),
                present_us: 1500,
                dirty_tiles: 4,
                fb_w: 1920,
                fb_h: 1080,
                surface_w: 1920,
                surface_h: 1080,
            });
        }
        let summary = agg.render_summary("mac-mini.local");
        assert!(summary.contains("tcp_connected"));
        assert!(summary.contains("Apple DCT/full"));
        assert!(summary.contains("p50="));
    }

    #[test]
    fn aggregator_records_hp_srtp_mid_session_without_bogus_lag() {
        // Simulate starting recording mid-session at t = 225_000 ms (like user's GUI session).
        let mut agg = Aggregator::new(225_000);
        agg.record(&ProfileEvent::Milestone {
            t_ms: 300,
            stage: "auth_ok",
            detail: "security_type=33".to_string(),
        });
        for i in 0..10u64 {
            let t = 225_000 + i * 16;
            agg.record(&ProfileEvent::MediaFrameDecoded {
                t_ms: t,
                codec: "H.264",
                display_index: 0,
                width: 3840,
                height: 1350,
                inter_frame_ms: 16,
                decode_us: 3500,
                nv12_diff_us: 600,
                tile_write_us: 120,
                dirty_tiles: 4,
                wire_bytes: 24_000,
                is_keyframe: i == 0,
            });
            agg.record(&ProfileEvent::FramePresented {
                t_ms: t + 2,
                generation: 100 + i,
                lag_ms: Some(2),
                present_us: 840,
                dirty_tiles: 4,
                fb_w: 3840,
                fb_h: 1350,
                surface_w: 3840,
                surface_h: 1350,
            });
        }
        agg.hp_audio_packets = 16;
        agg.hp_audio_bytes = 3200;
        let summary = agg.render_summary("mac-mini.local");
        assert!(summary.contains("Recorded:"));
        assert!(summary.contains("High Performance SRTP Video & Audio"));
        assert!(summary.contains("H.264 3840x1350"));
        assert!(summary.contains("HP H.264"));
        assert!(summary.contains("Decode->Paint lag(ms): n=10 avg=2 p50=2"));
        assert!(summary.contains("auth_ok"));
    }
}
