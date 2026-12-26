//! Low-overhead flight-recorder profiler for RFB connection milestones, wire/decode timings,
//! Metal NV12 presentation latency, and input routing diagnostics.
//!
//! Writes structured JSONL events asynchronously on a dedicated background thread (never blocking
//! TCP I/O or the GPUI render thread) to `<config_dir>/Blick/profiles/latest.jsonl` alongside a
//! human-readable percentile summary at `<config_dir>/Blick/profiles/latest-summary.txt`.
//! Never logs credentials, usernames, passwords, or clipboard text.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    FramePresented {
        t_ms: u64,
        generation: u64,
        lag_ms: u64,
        nv12_us: u64,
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
    Event(ProfileEvent),
    FlushSummary,
}

/// Thread-safe handle to a session's opt-in background flight-recorder profiler.
///
/// Off by default (spawns no thread and touches no files) unless enabled via `--profile`,
/// `BLICK_PROFILE=1`, or [`Self::start_recording`] from the UI.
pub struct SessionProfiler {
    host_label: String,
    started_at: Instant,
    enabled: AtomicBool,
    tx: Mutex<Option<SyncSender<ProfilerMsg>>>,
    last_decoded_t_ms: AtomicU64,
    first_frame_painted: AtomicBool,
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
            last_decoded_t_ms: AtomicU64::new(0),
            first_frame_painted: AtomicBool::new(false),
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
            let _ = std::thread::Builder::new()
                .name("blick-profiler".to_string())
                .spawn(move || run_writer_thread(host, j_path, s_path, rx));
            *guard = Some(tx);
        }
        self.enabled.store(true, Ordering::Release);
    }

    /// Stop recording, flush `latest-summary.txt`, and shut down the background writer thread.
    pub fn stop_recording(&self) {
        self.enabled.store(false, Ordering::Release);
        let mut guard = self.tx.lock();
        if let Some(tx) = guard.take() {
            let _ = tx.try_send(ProfilerMsg::FlushSummary);
            drop(tx);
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

    /// Record a named connection/session lifecycle milestone.
    pub fn milestone(&self, stage: &'static str, detail: impl Into<String>) {
        self.emit(ProfileEvent::Milestone {
            t_ms: self.elapsed_ms(),
            stage,
            detail: detail.into(),
        });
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
        self.emit(ProfileEvent::DisplayLayout {
            t_ms: self.elapsed_ms(),
            fb_w,
            fb_h,
            is_virtual,
            density,
            screens,
        });
    }

    /// Record an outbound `SetDisplayConfiguration` (`0x1d`) virtual display request.
    pub fn vd_resize_sent(&self, req_w: u16, req_h: u16, pix_w: u16, pix_h: u16, dynamic: bool) {
        self.emit(ProfileEvent::VdResizeSent {
            t_ms: self.elapsed_ms(),
            req_w,
            req_h,
            pix_w,
            pix_h,
            dynamic,
        });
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

    /// Record a GPUI / Metal surface presentation with exact NV12 conversion time and decode->paint lag.
    pub fn frame_presented(
        &self,
        generation: u64,
        nv12_us: u64,
        fb_w: u32,
        fb_h: u32,
        surface_w: u32,
        surface_h: u32,
    ) {
        let t_ms = self.elapsed_ms();
        if !self.first_frame_painted.swap(true, Ordering::AcqRel) {
            self.milestone(
                "first_frame_painted",
                format!("{fb_w}x{fb_h} -> surface {surface_w}x{surface_h} (nv12 {nv12_us}us)"),
            );
        }
        let decoded_ms = self.last_decoded_t_ms.load(Ordering::Acquire);
        let lag_ms = t_ms.saturating_sub(decoded_ms);
        self.emit(ProfileEvent::FramePresented {
            t_ms,
            generation,
            lag_ms,
            nv12_us,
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
        if let Some(tx) = self.tx.get_mut().take() {
            let _ = tx.try_send(ProfilerMsg::FlushSummary);
        }
    }
}

#[derive(Default)]
struct Aggregator {
    milestones: Vec<(u64, &'static str, String)>,
    layouts: Vec<(u64, u32, u32, bool, f32, usize)>,
    vd_resizes: Vec<(u64, u16, u16, u16, u16, bool)>,
    fbu_us: Vec<u64>,
    read_us: Vec<u64>,
    decode_us: Vec<u64>,
    blit_us: Vec<u64>,
    inter_frame_ms: Vec<u64>,
    wire_bytes_total: u64,
    wire_bytes_per_frame: Vec<u64>,
    pixels_total: u64,
    encoding_counts: BTreeMap<String, u64>,
    nv12_us: Vec<u64>,
    present_lag_ms: Vec<u64>,
    inputs_total: u64,
    inputs_captured: u64,
    inputs_sent: u64,
    recent_inputs: Vec<String>,
    errors: Vec<(u64, String)>,
    last_t_ms: u64,
}

impl Aggregator {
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
            ProfileEvent::FramePresented {
                t_ms,
                lag_ms,
                nv12_us,
                ..
            } => {
                self.last_t_ms = self.last_t_ms.max(*t_ms);
                self.nv12_us.push(*nv12_us);
                self.present_lag_ms.push(*lag_ms);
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
        let secs = (self.last_t_ms as f64 / 1000.0).max(0.001);
        let mb_total = self.wire_bytes_total as f64 / (1024.0 * 1024.0);
        let avg_fps = self.fbu_us.len() as f64 / secs;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let _ = writeln!(s, "=== Blick Session Profile Summary ===");
        let _ = writeln!(s, "Host: {host}");
        let _ = writeln!(s, "Timestamp (unix): {ts}");
        let _ = writeln!(
            s,
            "Duration: {:.2}s | Decoded FBUs: {} ({:.1} fps avg) | Presented: {} | Wire: {:.2} MiB ({:.2} MiB/s)",
            secs,
            self.fbu_us.len(),
            avg_fps,
            self.nv12_us.len(),
            mb_total,
            mb_total / secs
        );

        let _ = writeln!(s, "\n--- Startup & Lifecycle Milestones ---");
        for (t, stage, detail) in &self.milestones {
            let _ = writeln!(s, "  +{t:>6} ms  {stage:<22} {detail}");
        }

        if !self.vd_resizes.is_empty() || !self.layouts.is_empty() {
            let _ = writeln!(s, "\n--- Virtual Display & Layout Events ---");
            for (t, rw, rh, pw, ph, dyn_flag) in &self.vd_resizes {
                let _ = writeln!(
                    s,
                    "  +{t:>6} ms  VD_CONFIG_SENT         req={rw}x{rh}pt -> pix={pw}x{ph} dynamic={dyn_flag}"
                );
            }
            for (t, w, h, virt, dens, sc) in &self.layouts {
                let _ = writeln!(
                    s,
                    "  +{t:>6} ms  APPLE_LAYOUT_0x451     fb={w}x{h} virtual={virt} density={dens:.1}x screens={sc}"
                );
            }
        }

        let _ = writeln!(s, "\n--- Frame Timing Percentiles ---");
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
        let _ = writeln!(
            s,
            "  Metal NV12 copy (us) : {}",
            percentiles_str(&self.nv12_us)
        );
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

fn run_writer_thread(
    host: String,
    jsonl_path: PathBuf,
    summary_path: PathBuf,
    rx: mpsc::Receiver<ProfilerMsg>,
) {
    if let Some(parent) = jsonl_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut writer = File::create(&jsonl_path).ok().map(BufWriter::new);
    let mut agg = Aggregator::default();
    let mut written = 0usize;
    let mut last_flush = Instant::now();

    while let Ok(msg) = rx.recv() {
        match msg {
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
                    let _ = fs::write(&summary_path, agg.render_summary(&host));
                    last_flush = Instant::now();
                }
            }
            ProfilerMsg::FlushSummary => {
                if let Some(ref mut w) = writer {
                    let _ = w.flush();
                }
                let _ = fs::write(&summary_path, agg.render_summary(&host));
                last_flush = Instant::now();
            }
        }
    }

    if let Some(ref mut w) = writer {
        let _ = w.flush();
    }
    let _ = fs::write(&summary_path, agg.render_summary(&host));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregator_computes_percentiles_and_summary() {
        let mut agg = Aggregator::default();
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
                lag_ms: 2,
                nv12_us: 1500,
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
}
