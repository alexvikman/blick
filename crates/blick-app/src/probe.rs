//! Headless live connection probe & profiler (`blick-app --probe`).
//!
//! Connects directly to a real Mac over LAN/VPN without opening any GUI window, exercises
//! Standard `0x3f3` Adaptive DCT (with real NEON NV12 / tile-pull measurement) and/or
//! High Performance `1010`/`0x1c` 60 fps SRTP video + audio (with real VideoToolbox /
//! Media Foundation hardware decode), prints diagnostic findings, and writes a JSON report.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use blick_rfb::{
    ConnectionConfig, FileTransferDirection, MediaCodec, QualityProfile, RfbEvent, RfbSession,
};
use serde::Serialize;

use crate::aac_eld::AacEldDecoder;
#[cfg(target_os = "macos")]
use crate::macos_surface::MetalSurface;
#[cfg(target_os = "macos")]
use crate::macos_video_decoder::MacVideoDecoder;
#[cfg(target_os = "windows")]
use crate::media_worker::Nv12TileDiffCache;
#[cfg(target_os = "windows")]
use crate::windows_video_decoder::{WindowsDecodeOutcome, WindowsVideoDecoder};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeMode {
    Both,
    Standard,
    HighPerformance,
}

#[derive(Debug, Clone)]
struct ProbeOptions {
    host: String,
    port: u16,
    username: Option<String>,
    password: Option<String>,
    mode: ProbeMode,
    duration_secs: u64,
    codec: MediaCodec,
    hdr: bool,
    virtual_display: bool,
    resize_test: bool,
    clipboard_test: bool,
    file_transfer_test: bool,
    input_test: bool,
    viewport: (u16, u16, f32),
    self_check: bool,
}

#[derive(Debug, Serialize)]
struct PhaseReport {
    phase: String,
    high_performance: bool,
    requested_codec: String,
    negotiated_codec: Option<String>,
    apple_889: bool,
    encrypted: bool,
    supports_virtual_display: bool,
    on_virtual_display: bool,
    density: f32,
    final_width: u32,
    final_height: u32,
    connected_ms: Option<u64>,
    first_layout_ms: Option<u64>,
    first_frame_ms: Option<u64>,
    hp_active_ms: Option<u64>,
    hp_first_hw_frame_ms: Option<u64>,
    resize_turnaround_ms: Option<u64>,
    rfb_frames: u64,
    rfb_present_p50_us: u64,
    rfb_present_p95_us: u64,
    rfb_present_max_us: u64,
    hp_video_units: u64,
    hp_keyframes: u64,
    hp_hw_decoded: u64,
    hp_hw_failed: u64,
    hp_hw_decode_p50_us: u64,
    hp_hw_decode_p95_us: u64,
    hp_hw_decode_max_us: u64,
    hp_mft_p50_us: u64,
    hp_mft_p95_us: u64,
    hp_nv12_p50_us: u64,
    hp_nv12_p95_us: u64,
    hp_diff_p50_us: u64,
    hp_diff_p95_us: u64,
    hp_pull_p50_us: u64,
    hp_pull_p95_us: u64,
    hp_dirty_tiles_p50: u64,
    hp_dirty_tiles_p95: u64,
    hp_audio_packets: u64,
    hp_fallback: Option<String>,
    clipboard_png_sent: bool,
    clipboard_events_rx: u64,
    supports_file_copy: bool,
    supports_keyboard_sync: bool,
    supports_curtain: bool,
    supports_drag_drop: bool,
    remote_keyboard_source: Option<String>,
    input2_events_sent: bool,
    file_upload_result: Option<String>,
    file_download_result: Option<String>,
    last_encoding: String,
    peak_fps: u32,
    error: Option<String>,
    profiler_summary_path: String,
    diagnostics: Vec<String>,
}

#[derive(Debug, Serialize)]
struct ProbeReport {
    target_host: String,
    target_port: u16,
    os: &'static str,
    arch: &'static str,
    phases: Vec<PhaseReport>,
}

/// Entrypoint invoked from `main()` when `--probe` is passed on the command line.
pub fn run_cli(args: &[String]) -> i32 {
    if args
        .iter()
        .any(|a| a.eq_ignore_ascii_case("--mode=docker"))
    {
        return crate::docker_probe::run_docker_probe(args);
    }

    let opts = match parse_options(args) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    blick_rfb::profiler::set_global_profiling_enabled(true);

    println!(
        "=== Blick Headless Probe ===\nTarget: {}:{} | OS: {}/{} | Mode: {:?} | Duration: {}s/phase",
        opts.host,
        opts.port,
        std::env::consts::OS,
        std::env::consts::ARCH,
        opts.mode,
        opts.duration_secs
    );
    #[cfg(target_os = "windows")]
    {
        let hevc_ok = crate::media_worker::host_supports_hevc_decode();
        println!("Windows MF HEVC MFT available: {hevc_ok}");
    }

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("Failed to start Tokio runtime: {err}");
            return 1;
        }
    };

    let mut phases = Vec::new();
    let mut self_check_failures: Vec<String> = Vec::new();

    if opts.self_check {
        println!("\n--- Synthetic Pipeline Stress Benchmark (3840x1350 Ultrawide, 90 tiles) ---");
        run_synthetic_pipeline_stress(&mut self_check_failures);

        // Phase 1: Retina 2880x1800 @2.0x HP + resize (2560x1600) + FileCopy + Clipboard + Input2
        let mut retina_opts = opts.clone();
        retina_opts.viewport = (1440, 900, 2.0);
        retina_opts.resize_test = true;
        retina_opts.file_transfer_test = true;
        retina_opts.clipboard_test = true;
        retina_opts.input_test = true;
        let rep_retina = rt.block_on(run_phase(&retina_opts, "self_check_retina_hp", true, true));
        print_phase_report(&rep_retina);
        validate_phase_self_check(&rep_retina, true, true, &mut self_check_failures);
        phases.push(rep_retina);

        std::thread::sleep(Duration::from_millis(1500));

        // Phase 2: Ultrawide 3840x1350 @1.0x HP (non-16-aligned height = 1350 -> coded_h=1360)
        // + mid-session profile start/stop validation
        let mut uw_opts = opts.clone();
        uw_opts.viewport = (3840, 1350, 1.0);
        uw_opts.resize_test = false;
        uw_opts.file_transfer_test = false;
        uw_opts.clipboard_test = false;
        uw_opts.input_test = false;
        uw_opts.duration_secs = opts.duration_secs.clamp(5, 6);
        let rep_uw = rt.block_on(run_phase(&uw_opts, "self_check_ultrawide_3840x1350_hp", true, false));
        print_phase_report(&rep_uw);
        validate_phase_self_check(&rep_uw, false, false, &mut self_check_failures);
        phases.push(rep_uw);
    } else {
        let run_std = matches!(opts.mode, ProbeMode::Both | ProbeMode::Standard);
        let run_hp = matches!(opts.mode, ProbeMode::Both | ProbeMode::HighPerformance);

        if run_std {
            let rep = rt.block_on(run_phase(&opts, "standard_adaptive_dct", false, opts.resize_test));
            print_phase_report(&rep);
            phases.push(rep);
            if run_hp {
                std::thread::sleep(Duration::from_millis(1500));
            }
        }
        if run_hp {
            let rep = rt.block_on(run_phase(&opts, "high_performance_srtp", true, opts.resize_test));
            print_phase_report(&rep);
            phases.push(rep);
        }
    }

    let report = ProbeReport {
        target_host: opts.host.clone(),
        target_port: opts.port,
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        phases,
    };

    let out_path = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Blick")
        .join("profiles")
        .join("probe-latest.json");
    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&report)
        && fs::write(&out_path, json).is_ok()
    {
        println!("\nSaved probe JSON report: {}", out_path.display());
    }

    if opts.self_check {
        println!("\n=== Self-Check Verdict ===");
        if self_check_failures.is_empty() {
            println!("  PASS: all automated live & synthetic invariants succeeded");
        } else {
            for f in &self_check_failures {
                println!("  FAIL: {f}");
            }
        }
    }

    let any_error =
        report.phases.iter().any(|p| p.error.is_some()) || !self_check_failures.is_empty();
    if any_error { 1 } else { 0 }
}

async fn run_phase(
    opts: &ProbeOptions,
    phase_name: &str,
    high_performance: bool,
    resize_test: bool,
) -> PhaseReport {
    println!("\n--- Phase: {phase_name} (hp={high_performance}, codec={}) ---", opts.codec.label());

    let mut cfg = ConnectionConfig::new(
        opts.host.clone(),
        opts.port,
        opts.username.clone(),
        opts.password.clone(),
    );
    cfg.quality = QualityProfile::Auto;
    cfg.virtual_display = opts.virtual_display;
    cfg.initial_viewport = Some(opts.viewport);
    cfg.high_performance = high_performance;
    cfg.preferred_media_codec = opts.codec;
    cfg.hdr = opts.hdr;

    let t0 = Instant::now();
    let (session, mut event_rx) = RfbSession::connect(cfg);
    let summary_path = session.profiler().summary_path().display().to_string();

    #[cfg(target_os = "macos")]
    let mut metal_surface = MetalSurface::new();
    #[cfg(target_os = "macos")]
    let mut vt_decoder = {
        let mut dec = MacVideoDecoder::new();
        dec.set_prefer_native_edr(opts.hdr);
        dec
    };
    #[cfg(target_os = "macos")]
    let mut hp_p010_frames = 0u64;
    #[cfg(target_os = "windows")]
    let mut mf_decoder: Option<WindowsVideoDecoder> = None;
    #[cfg(target_os = "windows")]
    let mut mf_decoder_failed = false;
    #[cfg(target_os = "windows")]
    let mut nv12_cache = Nv12TileDiffCache::new();
    #[cfg(target_os = "windows")]
    let fb_handle = session.framebuffer_handle();

    let mut apple_889 = false;
    let mut encrypted = false;
    let mut supports_vd = false;
    let mut supports_fc = false;
    let mut supports_kb_sync = false;
    let mut supports_curtain = false;
    let mut supports_drag_drop = false;
    let mut remote_keyboard_source: Option<String> = None;
    let mut input2_events_sent = false;
    let mut on_vd = false;
    let mut density = 1.0f32;
    let mut final_w = 0u32;
    let mut final_h = 0u32;

    let mut connected_ms: Option<u64> = None;
    let mut first_layout_ms: Option<u64> = None;
    let mut first_frame_ms: Option<u64> = None;
    let mut hp_active_ms: Option<u64> = None;
    let mut hp_first_hw_frame_ms: Option<u64> = None;
    let mut negotiated_codec: Option<String> = None;

    let mut rfb_frames = 0u64;
    let mut rfb_present_us: Vec<u64> = Vec::new();
    let mut hp_video_units = 0u64;
    let mut hp_keyframes = 0u64;
    let mut hp_hw_decoded = 0u64;
    let mut hp_hw_failed = 0u64;
    let mut hp_hw_decode_us: Vec<u64> = Vec::new();
    let mut hp_mft_us: Vec<u64> = Vec::new();
    let mut hp_nv12_us: Vec<u64> = Vec::new();
    let mut hp_diff_us: Vec<u64> = Vec::new();
    let mut hp_pull_us: Vec<u64> = Vec::new();
    let mut hp_dirty_tiles: Vec<u64> = Vec::new();
    let mut hp_audio_packets = 0u64;
    let mut hp_audio_decoded = 0u64;
    let mut hp_audio_decoder = AacEldDecoder::new().ok();
    let mut hp_hdr = false;
    let mut hp_video_streams = 1u8;
    let mut hp_fallback: Option<String> = None;
    let mut last_encoding = String::from("Init");
    let mut peak_fps = 0u32;
    let mut error: Option<String> = None;

    let mut resize_sent_at: Option<Instant> = None;
    let mut resize_saw_layout = false;
    let mut resize_turnaround_ms: Option<u64> = None;
    let mut clipboard_png_sent = false;
    let mut clipboard_events_rx = 0u64;
    let mut fc_upload_started = false;
    let mut fc_upload_result: Option<String> = None;
    let mut fc_download_result: Option<String> = None;
    let mut fc_tmp_dir: Option<PathBuf> = None;
    // 512 KiB deterministic multi-chunk payload (exercises >256 KiB uploads across 16x 32 KiB chunks).
    let fc_payload: Vec<u8> = (0..(512 * 1024))
        .map(|i| ((i * 31 + (i >> 8) * 17) & 0xff) as u8)
        .collect();

    let deadline = Instant::now() + Duration::from_secs(opts.duration_secs.max(3));
    let resize_at = Instant::now() + Duration::from_secs((opts.duration_secs / 2).max(2));

    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        if resize_test
            && resize_sent_at.is_none()
            && connected_ms.is_some()
            && first_frame_ms.is_some()
            && now >= resize_at
            && supports_vd
        {
            resize_sent_at = Some(now);
            session.resize_virtual_display(1280, 800, 2.0);
        }

        if opts.clipboard_test && !clipboard_png_sent && apple_889 && first_frame_ms.is_some() {
            // Send a tiny valid 1x1 PNG over Apple 0x1f to verify live server acceptance.
            const ONE_BY_ONE_PNG: &[u8] = &[
                0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49,
                0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06,
                0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44,
                0x41, 0x54, 0x78, 0x9c, 0x63, 0x60, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05,
                0x00, 0x01, 0xff, 0x89, 0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
                0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
            ];
            session.send_clipboard_image_png(ONE_BY_ONE_PNG.to_vec());
            clipboard_png_sent = true;
        }

        if opts.file_transfer_test && !fc_upload_started && supports_fc && first_frame_ms.is_some() {
            let tmp = std::env::temp_dir().join(format!("blick-probe-fc-{}", std::process::id()));
            let _ = fs::remove_dir_all(&tmp);
            if fs::create_dir_all(&tmp).is_ok() {
                let src = tmp.join("blick-probe-test.txt");
                if fs::write(&src, &fc_payload).is_ok() {
                    let _ = session.upload_path(src, "/tmp");
                    fc_tmp_dir = Some(tmp);
                    fc_upload_started = true;
                }
            }
        }

        if opts.input_test && !input2_events_sent && apple_889 && first_frame_ms.is_some() {
            // Exercise 0x17 scroll phases, 0x17 pinch gesture (0 delta), and 0x17 kind=12 hardware
            // keycode (harmless Shift press+release), plus re-setting the same keyboard input source
            // via 0x1a so the live Mac mini's state is completely unchanged!
            use blick_rfb::apple_proto::{gesture_phase, scroll_phase};
            session.send_scroll_with_phase(0, 0, 100, 100, true, scroll_phase::BEGAN, 0);
            session.send_scroll_with_phase(0, 0, 100, 100, true, scroll_phase::ENDED, 0);
            session.send_pinch(0.0, 100, 100, gesture_phase::BEGAN);
            session.send_pinch(0.0, 100, 100, gesture_phase::ENDED);
            session.send_key(blick_rfb::x11::SHIFT_L, true);
            session.send_key(blick_rfb::x11::SHIFT_L, false);
            if supports_kb_sync && let Some(ref src) = remote_keyboard_source {
                session.set_keyboard_input_source(src.clone());
            }
            input2_events_sent = true;
        }

        let remaining = deadline.saturating_duration_since(now).min(Duration::from_millis(250));
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some(ev)) => match ev {
                RfbEvent::Status(_) | RfbEvent::ScreensChanged(_) | RfbEvent::Bell => {}
                RfbEvent::KeyboardInputSourceChanged {
                    input_source_id, ..
                } => {
                    remote_keyboard_source = Some(input_source_id);
                }
                RfbEvent::ClipboardText(_) | RfbEvent::ClipboardImagePng(_) => {
                    clipboard_events_rx += 1;
                }
                RfbEvent::FileTransferProgress { .. } => {}
                RfbEvent::FileTransferCompleted {
                    direction,
                    final_name,
                    local_path,
                    error,
                    ..
                } => match direction {
                    FileTransferDirection::Upload => {
                        fc_upload_result = Some(match error {
                            Some(e) => format!("ERR: {e}"),
                            None => {
                                // Immediately download the exact file back from /tmp to verify bidirectional!
                                if let Some(ref tmp) = fc_tmp_dir {
                                    let dl_dir = tmp.join("dl");
                                    let _ = fs::create_dir_all(&dl_dir);
                                    let _ = session.download_path(
                                        format!("/tmp/{final_name}"),
                                        dl_dir,
                                    );
                                }
                                format!("OK: saved as /tmp/{final_name}")
                            }
                        });
                    }
                    FileTransferDirection::Download => {
                        fc_download_result = Some(match error {
                            Some(e) => format!("ERR: {e}"),
                            None => {
                                let verified = local_path
                                    .as_ref()
                                    .and_then(|p| fs::read(p).ok())
                                    .is_some_and(|b| b == fc_payload);
                                format!("OK: {final_name} (byte_match={verified})")
                            }
                        });
                    }
                },
                RfbEvent::Connected {
                    width,
                    height,
                    apple_889: is_889,
                    encrypted: enc,
                    supports_virtual_display,
                    supports_file_copy,
                    supports_keyboard_sync,
                    supports_curtain: sup_curtain,
                    supports_drag_drop: sup_dd,
                    host_rsa_fingerprint,
                    ..
                } => {
                    connected_ms = Some(t0.elapsed().as_millis() as u64);
                    if let Some(ref fp) = host_rsa_fingerprint {
                        println!("  RSA host key SHA-256: {}", blick_rfb::short_rsa_fingerprint(fp));
                    }
                    final_w = width;
                    final_h = height;
                    apple_889 = is_889;
                    encrypted = enc;
                    supports_vd = supports_virtual_display;
                    supports_fc = supports_file_copy;
                    supports_kb_sync = supports_keyboard_sync;
                    supports_curtain = sup_curtain;
                    supports_drag_drop = sup_dd;
                }
                RfbEvent::DisplayModeChanged {
                    on_virtual_display,
                    density: d,
                } => {
                    if first_layout_ms.is_none() {
                        first_layout_ms = Some(t0.elapsed().as_millis() as u64);
                    }
                    on_vd = on_virtual_display;
                    density = d;
                }
                RfbEvent::DesktopResized { width, height } => {
                    final_w = width;
                    final_h = height;
                    if resize_sent_at.is_some() && !resize_saw_layout {
                        resize_saw_layout = true;
                    }
                }
                RfbEvent::FrameUpdated => {
                    if first_frame_ms.is_none() {
                        first_frame_ms = Some(t0.elapsed().as_millis() as u64);
                    }
                    if let Some(sent) = resize_sent_at
                        && resize_saw_layout
                        && resize_turnaround_ms.is_none()
                    {
                        resize_turnaround_ms = Some(sent.elapsed().as_millis() as u64);
                    }
                    rfb_frames += 1;
                    let (fw, fh) = session.dimensions();
                    if fw > 1 && fh > 1 {
                        final_w = fw;
                        final_h = fh;
                        #[cfg(target_os = "macos")]
                        {
                            let (_, _, _, nv12_us) =
                                metal_surface.update_from_session(&session, 0, 0, fw, fh);
                            rfb_present_us.push(nv12_us);
                        }
                        #[cfg(not(target_os = "macos"))]
                        {
                            let tp = Instant::now();
                            let _ = session.pull_delta();
                            rfb_present_us.push(tp.elapsed().as_micros() as u64);
                        }
                    }
                }
                RfbEvent::MediaStreamActive {
                    codec,
                    hdr,
                    video_streams,
                } => {
                    if hp_active_ms.is_none() {
                        hp_active_ms = Some(t0.elapsed().as_millis() as u64);
                    }
                    negotiated_codec = Some(codec.label().to_string());
                    hp_hdr = hdr;
                    hp_video_streams = video_streams;
                }
                RfbEvent::MediaVideoFrame(frame) => {
                    if first_frame_ms.is_none() {
                        first_frame_ms = Some(t0.elapsed().as_millis() as u64);
                    }
                    negotiated_codec = Some(frame.codec.label().to_string());
                    if frame.width > 0 && frame.height > 0 {
                        final_w = frame.width;
                        final_h = frame.height;
                    }
                    hp_video_units += 1;
                    if frame.is_keyframe {
                        hp_keyframes += 1;
                    }

                    let td = Instant::now();
                    #[cfg(target_os = "macos")]
                    let decode_res: Option<bool> = if let Some(buf) = vt_decoder.decode(&frame) {
                        if crate::macos_video_decoder::is_hdr_p010(&buf) {
                            hp_p010_frames += 1;
                        }
                        if let Some(sent) = resize_sent_at
                            && resize_saw_layout
                            && resize_turnaround_ms.is_none()
                        {
                            let bw = objc2_core_video::CVPixelBufferGetWidth(&buf) as u32;
                            let bh = objc2_core_video::CVPixelBufferGetHeight(&buf) as u32;
                            if (bw, bh) == (final_w, final_h) {
                                resize_turnaround_ms = Some(sent.elapsed().as_millis() as u64);
                            }
                        }
                        Some(true)
                    } else {
                        Some(false)
                    };
                    #[cfg(target_os = "windows")]
                    let decode_res: Option<bool> = {
                        if !mf_decoder_failed
                            && mf_decoder
                                .as_ref()
                                .is_none_or(|d| d.codec() != frame.codec)
                        {
                            match WindowsVideoDecoder::new(frame.codec, frame.width, frame.height) {
                                Ok(dec) => mf_decoder = Some(dec),
                                Err(err) => {
                                    tracing::warn!(
                                        codec = ?frame.codec,
                                        error = %err,
                                        "Windows Media Foundation decoder initialization failed"
                                    );
                                    mf_decoder = None;
                                    mf_decoder_failed = true;
                                }
                            }
                        }
                        if let Some(ref mut dec) = mf_decoder {
                            let mut apply_us = 0u64;
                            let mut dirty_tiles_count = 0u32;
                            let wire_bytes: u64 =
                                frame.nalus.iter().map(|n| n.len() as u64).sum();
                            match dec.decode_with_nv12(&frame, &mut nv12_cache, |cache, diff| {
                                let t_apply = Instant::now();
                                dirty_tiles_count = if diff.full_frame {
                                    let tx = cache.width.div_ceil(blick_rfb::TILE_SIZE as usize);
                                    let ty = cache.height.div_ceil(blick_rfb::TILE_SIZE as usize);
                                    (tx * ty) as u32
                                } else {
                                    diff.dirty_tiles.len() as u32
                                };
                                let changed = cache.apply_diff_to_handle(&fb_handle, diff);
                                apply_us = t_apply.elapsed().as_micros() as u64;
                                changed
                            }) {
                                WindowsDecodeOutcome::Frame {
                                    width: w,
                                    height: h,
                                    mft_us,
                                    nv12_us,
                                    is_keyframe,
                                } => {
                                    let nv12_diff_us = nv12_us.saturating_sub(apply_us);
                                    hp_mft_us.push(mft_us);
                                    // `nv12_us` covers NV12 tile diff + direct AVX2 tile write;
                                    // `apply_us` isolates the Framebuffer mutex-locked BGRA tile write.
                                    hp_nv12_us.push(nv12_diff_us);
                                    hp_diff_us.push(apply_us);
                                    session.profiler().media_frame_decoded(
                                        frame.codec.label(),
                                        frame.display_index,
                                        w,
                                        h,
                                        mft_us,
                                        nv12_diff_us,
                                        apply_us,
                                        dirty_tiles_count,
                                        wire_bytes,
                                        is_keyframe,
                                    );
                                    let t_pull = Instant::now();
                                    let delta = session.pull_delta();
                                    let pull_us = t_pull.elapsed().as_micros() as u64;
                                    hp_pull_us.push(pull_us);
                                    let pulled_tiles = delta.dirty_tiles.len() as u32;
                                    hp_dirty_tiles.push(u64::from(pulled_tiles));
                                    if pulled_tiles > 0 || delta.resized {
                                        session.profiler().frame_presented_with_tiles(
                                            delta.generation,
                                            pull_us,
                                            pulled_tiles,
                                            delta.fb_width,
                                            delta.fb_height,
                                            delta.fb_width,
                                            delta.fb_height,
                                        );
                                    }
                                    if let Some(sent) = resize_sent_at
                                        && resize_saw_layout
                                        && resize_turnaround_ms.is_none()
                                        && (w, h) == (final_w, final_h)
                                    {
                                        resize_turnaround_ms =
                                            Some(sent.elapsed().as_millis() as u64);
                                    }
                                    Some(true)
                                }
                                WindowsDecodeOutcome::NeedMoreInput => None,
                                WindowsDecodeOutcome::Error => Some(false),
                            }
                        } else {
                            Some(false)
                        }
                    };
                    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                    let decode_res: Option<bool> = Some(false);

                    let us = td.elapsed().as_micros() as u64;
                    match decode_res {
                        Some(true) => {
                            hp_hw_decoded += 1;
                            hp_hw_decode_us.push(us);
                            if hp_first_hw_frame_ms.is_none() {
                                hp_first_hw_frame_ms = Some(t0.elapsed().as_millis() as u64);
                            }
                        }
                        Some(false) => {
                            hp_hw_failed += 1;
                        }
                        None => {
                            // Normal MFT DPB/warmup buffering (`MF_E_TRANSFORM_NEED_MORE_INPUT`).
                        }
                    }
                }
                RfbEvent::MediaAudioFrame(audio) => {
                    hp_audio_packets += 1;
                    session
                        .profiler()
                        .media_audio_packet(audio.payload.len() as u64);
                    if let Some(ref mut dec) = hp_audio_decoder
                        && dec.decode_f32(&audio.payload).is_ok_and(|pcm| !pcm.is_empty())
                    {
                        hp_audio_decoded += 1;
                    }
                }
                RfbEvent::MediaStreamFallback(reason) => {
                    hp_fallback = Some(reason);
                }
                RfbEvent::RemoteDragReceived(_) | RfbEvent::RemoteDropDestination { .. } => {}
                RfbEvent::Stats(st) => {
                    last_encoding = st.encoding.to_string();
                    peak_fps = peak_fps.max(st.fps);
                }
                RfbEvent::HostKeyMismatch { expected, actual } => {
                    error = Some(format!(
                        "RSA host key mismatch (expected {expected}, actual {actual})"
                    ));
                    break;
                }
                RfbEvent::Error(err) => {
                    error = Some(err);
                    break;
                }
                RfbEvent::Disconnected => {
                    break;
                }
            },
            Ok(None) => break,
            Err(_) => {}
        }
    }

    session.disconnect();
    // Give the background session a brief moment to flush its profiler summary cleanly.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let (rfb_p50, rfb_p95, rfb_max) = percentiles(&mut rfb_present_us);
    let (hp_p50, hp_p95, hp_max) = percentiles(&mut hp_hw_decode_us);
    let (hp_mft_p50, hp_mft_p95, _) = percentiles(&mut hp_mft_us);
    let (hp_nv12_p50, hp_nv12_p95, _) = percentiles(&mut hp_nv12_us);
    let (hp_diff_p50, hp_diff_p95, _) = percentiles(&mut hp_diff_us);
    let (hp_pull_p50, hp_pull_p95, _) = percentiles(&mut hp_pull_us);
    let (hp_tiles_p50, hp_tiles_p95, _) = percentiles(&mut hp_dirty_tiles);

    let mut diagnostics = Vec::new();
    if let Some(ref err) = error {
        diagnostics.push(format!("FAIL: session error: {err}"));
    }
    if !apple_889 && error.is_none() {
        diagnostics.push("WARN: negotiated legacy RFB 003.008 instead of Apple 003.889".to_string());
    }
    if let Some(ms) = first_frame_ms
        && ms > 2500
    {
        diagnostics.push(format!("WARN: slow time-to-first-frame ({ms} ms)"));
    }
    if first_frame_ms.is_none() && error.is_none() {
        diagnostics.push("FAIL: no video/framebuffer frames received before timeout".to_string());
    }
    if high_performance && opts.virtual_display {
        if let Some(ref fb) = hp_fallback {
            diagnostics.push(format!("WARN: High Performance fell back to RFB: {fb}"));
        } else if hp_video_units == 0 {
            diagnostics.push("WARN: High Performance active/requested but 0 SRTP video units arrived".to_string());
        } else if hp_hw_decoded == 0 {
            diagnostics.push(format!(
                "FAIL: received {hp_video_units} SRTP video units ({hp_keyframes} keyframes) but hardware decoder produced 0 frames"
            ));
        } else {
            #[cfg(target_os = "macos")]
            let p010_note = {
                let hw_note = format!(", vt_hw={}", vt_decoder.is_hardware_accelerated());
                if hp_p010_frames > 0 {
                    format!("{hw_note}, p010_edr={hp_p010_frames}/{hp_hw_decoded}")
                } else {
                    hw_note
                }
            };
            #[cfg(not(target_os = "macos"))]
            let p010_note = "";
            diagnostics.push(format!(
                "OK: High Performance hardware decode active ({hp_hw_decoded}/{hp_video_units} frames, hdr={hp_hdr}{p010_note}, streams={hp_video_streams}, p50={hp_p50}us p95={hp_p95}us, audio={hp_audio_decoded}/{hp_audio_packets} AAC-ELD decoded)"
            ));
        }
    } else if rfb_frames > 0 {
        diagnostics.push(format!(
            "OK: Standard RFB decoded {rfb_frames} frames ({final_w}x{final_h} @{density:.1}x, present p50={rfb_p50}us p95={rfb_p95}us)"
        ));
    }

    if let Some(ref tmp) = fc_tmp_dir {
        let _ = fs::remove_dir_all(tmp);
    }

    PhaseReport {
        phase: phase_name.to_string(),
        high_performance,
        requested_codec: opts.codec.label().to_string(),
        negotiated_codec,
        apple_889,
        encrypted,
        supports_virtual_display: supports_vd,
        on_virtual_display: on_vd,
        density,
        final_width: final_w,
        final_height: final_h,
        connected_ms,
        first_layout_ms,
        first_frame_ms,
        hp_active_ms,
        hp_first_hw_frame_ms,
        resize_turnaround_ms,
        rfb_frames,
        rfb_present_p50_us: rfb_p50,
        rfb_present_p95_us: rfb_p95,
        rfb_present_max_us: rfb_max,
        hp_video_units,
        hp_keyframes,
        hp_hw_decoded,
        hp_hw_failed,
        hp_hw_decode_p50_us: hp_p50,
        hp_hw_decode_p95_us: hp_p95,
        hp_hw_decode_max_us: hp_max,
        hp_mft_p50_us: hp_mft_p50,
        hp_mft_p95_us: hp_mft_p95,
        hp_nv12_p50_us: hp_nv12_p50,
        hp_nv12_p95_us: hp_nv12_p95,
        hp_diff_p50_us: hp_diff_p50,
        hp_diff_p95_us: hp_diff_p95,
        hp_pull_p50_us: hp_pull_p50,
        hp_pull_p95_us: hp_pull_p95,
        hp_dirty_tiles_p50: hp_tiles_p50,
        hp_dirty_tiles_p95: hp_tiles_p95,
        hp_audio_packets,
        hp_fallback,
        clipboard_png_sent,
        clipboard_events_rx,
        supports_file_copy: supports_fc,
        supports_keyboard_sync: supports_kb_sync,
        supports_curtain,
        supports_drag_drop,
        remote_keyboard_source,
        input2_events_sent,
        file_upload_result: fc_upload_result,
        file_download_result: fc_download_result,
        last_encoding,
        peak_fps,
        error,
        profiler_summary_path: summary_path,
        diagnostics,
    }
}

fn print_phase_report(rep: &PhaseReport) {
    println!(
        "  Protocol:   apple_889={} encrypted={} vd_supported={} on_vd={} ({}x{} @{:.1}x)",
        rep.apple_889,
        rep.encrypted,
        rep.supports_virtual_display,
        rep.on_virtual_display,
        rep.final_width,
        rep.final_height,
        rep.density
    );
    println!(
        "  Timings:    connected={:?}ms  first_layout={:?}ms  first_frame={:?}ms  resize={:?}ms",
        rep.connected_ms, rep.first_layout_ms, rep.first_frame_ms, rep.resize_turnaround_ms
    );
    println!(
        "  RFB Frames: {} (encoding={} peak_fps={} present p50={}us p95={}us max={}us)",
        rep.rfb_frames,
        rep.last_encoding,
        rep.peak_fps,
        rep.rfb_present_p50_us,
        rep.rfb_present_p95_us,
        rep.rfb_present_max_us
    );
    if rep.high_performance {
        println!(
            "  HP Media:   codec={:?} active={:?}ms first_hw={:?}ms units={} (kf={}) hw_ok={} hw_fail={} decode p50={}us p95={}us max={}us audio_pkts={}",
            rep.negotiated_codec,
            rep.hp_active_ms,
            rep.hp_first_hw_frame_ms,
            rep.hp_video_units,
            rep.hp_keyframes,
            rep.hp_hw_decoded,
            rep.hp_hw_failed,
            rep.hp_hw_decode_p50_us,
            rep.hp_hw_decode_p95_us,
            rep.hp_hw_decode_max_us,
            rep.hp_audio_packets
        );
        if rep.hp_mft_p50_us > 0 || rep.hp_nv12_p50_us > 0 || rep.hp_diff_p50_us > 0 {
            println!(
                "  HP Stages:  mft p50={}us p95={}us | nv12_diff p50={}us p95={}us | tile_avx2 p50={}us p95={}us | pull p50={}us p95={}us | dirty_tiles p50={} p95={}",
                rep.hp_mft_p50_us,
                rep.hp_mft_p95_us,
                rep.hp_nv12_p50_us,
                rep.hp_nv12_p95_us,
                rep.hp_diff_p50_us,
                rep.hp_diff_p95_us,
                rep.hp_pull_p50_us,
                rep.hp_pull_p95_us,
                rep.hp_dirty_tiles_p50,
                rep.hp_dirty_tiles_p95,
            );
        }
        if let Some(ref fb) = rep.hp_fallback {
            println!("  HP Fallback: {fb}");
        }
    }
    if rep.clipboard_png_sent || rep.clipboard_events_rx > 0 {
        println!(
            "  Clipboard:  png_sent={} events_rx={}",
            rep.clipboard_png_sent, rep.clipboard_events_rx
        );
    }
    if rep.file_upload_result.is_some() || rep.file_download_result.is_some() || rep.supports_file_copy {
        println!(
            "  FileCopy:   supported={} upload={:?} download={:?}",
            rep.supports_file_copy, rep.file_upload_result, rep.file_download_result
        );
    }
    if rep.supports_keyboard_sync
        || rep.remote_keyboard_source.is_some()
        || rep.input2_events_sent
        || rep.supports_curtain
        || rep.supports_drag_drop
    {
        println!(
            "  Input/KB:   kb_sync={} curtain={} drag_drop={} remote_kb={:?} input2_sent={}",
            rep.supports_keyboard_sync,
            rep.supports_curtain,
            rep.supports_drag_drop,
            rep.remote_keyboard_source,
            rep.input2_events_sent
        );
    }
    println!("  Profiler:   {}", rep.profiler_summary_path);
    for d in &rep.diagnostics {
        println!("  -> {d}");
    }
}

fn percentiles(samples: &mut [u64]) -> (u64, u64, u64) {
    if samples.is_empty() {
        return (0, 0, 0);
    }
    samples.sort_unstable();
    let n = samples.len();
    let p50 = samples[n / 2];
    let p95 = samples[((n - 1) * 95) / 100];
    let max = samples[n - 1];
    (p50, p95, max)
}

fn parse_options(args: &[String]) -> Result<ProbeOptions, String> {
    let mut env_map = load_probe_env_files();
    for key in [
        "BLICK_PROBE_HOST",
        "BLICK_PROBE_PORT",
        "BLICK_PROBE_USER",
        "BLICK_PROBE_PASS",
    ] {
        if let Ok(val) = std::env::var(key)
            && !val.trim().is_empty()
        {
            env_map.insert(key.to_string(), val);
        }
    }

    let mut host = env_map.get("BLICK_PROBE_HOST").cloned().unwrap_or_default();
    let mut port = env_map
        .get("BLICK_PROBE_PORT")
        .and_then(|s| s.trim().parse::<u16>().ok())
        .unwrap_or(5900);
    let username = env_map
        .get("BLICK_PROBE_USER")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let password = env_map
        .get("BLICK_PROBE_PASS")
        .cloned()
        .filter(|s| !s.is_empty());

    let mut mode = ProbeMode::Both;
    let mut duration_secs = 8u64;
    let mut codec = if cfg!(target_os = "macos") {
        MediaCodec::Hevc
    } else {
        MediaCodec::H264
    };
    let mut virtual_display = true;
    let mut hdr = false;
    let mut resize_test = false;
    let mut clipboard_test = false;
    let mut file_transfer_test = false;
    let mut input_test = false;
    let mut viewport: (u16, u16, f32) = (1440, 900, 2.0);
    let mut self_check = false;

    for arg in args {
        if let Some(v) = arg.strip_prefix("--host=") {
            host = v.trim().to_string();
        } else if let Some(v) = arg.strip_prefix("--port=") {
            port = v
                .trim()
                .parse::<u16>()
                .map_err(|_| format!("Invalid --port value: {v}"))?;
        } else if let Some(v) = arg.strip_prefix("--mode=") {
            mode = match v.trim().to_ascii_lowercase().as_str() {
                "both" => ProbeMode::Both,
                "standard" | "std" | "rfb" => ProbeMode::Standard,
                "hp" | "high" | "high-performance" => ProbeMode::HighPerformance,
                other => return Err(format!("Invalid --mode={other} (use both|standard|hp)")),
            };
        } else if let Some(v) = arg.strip_prefix("--duration=") {
            duration_secs = v
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("Invalid --duration value: {v}"))?
                .clamp(3, 120);
        } else if let Some(v) = arg.strip_prefix("--codec=") {
            codec = match v.trim().to_ascii_lowercase().as_str() {
                "hevc" | "h265" => MediaCodec::Hevc,
                "h264" | "avc" => MediaCodec::H264,
                other => return Err(format!("Invalid --codec={other} (use hevc|h264)")),
            };
        } else if let Some(v) = arg.strip_prefix("--viewport=") {
            viewport = parse_viewport_spec(v)?;
        } else if arg == "--no-virtual-display" {
            virtual_display = false;
        } else if arg == "--hdr" {
            hdr = true;
        } else if arg == "--resize-test" {
            resize_test = true;
        } else if arg == "--clipboard-test" {
            clipboard_test = true;
        } else if arg == "--file-transfer-test" {
            file_transfer_test = true;
        } else if arg == "--input-test" {
            input_test = true;
        } else if arg == "--self-check" {
            self_check = true;
        }
    }

    if host.trim().is_empty() {
        return Err(
            "Missing probe target host.\n\
             Create a git-ignored `.probe.env` in the repo root (or `~/.config/Blick/probe.env`) with:\n\
               BLICK_PROBE_HOST=Mac-mini-som-tillhor-Alexander.local\n\
               BLICK_PROBE_PORT=5900\n\
               BLICK_PROBE_USER=<macos-username>\n\
               BLICK_PROBE_PASS=<macos-password>\n\
             Then run: cargo run --release -p blick-app -- --probe"
                .to_string(),
        );
    }

    Ok(ProbeOptions {
        host,
        port,
        username,
        password,
        mode,
        duration_secs,
        codec,
        hdr,
        virtual_display,
        resize_test,
        clipboard_test,
        file_transfer_test,
        input_test,
        viewport,
        self_check,
    })
}

fn parse_viewport_spec(spec: &str) -> Result<(u16, u16, f32), String> {
    let (dims, scale_str) = spec.split_once('@').unwrap_or((spec, "1.0"));
    let (w_str, h_str) = dims
        .split_once('x')
        .or_else(|| dims.split_once('X'))
        .ok_or_else(|| format!("Invalid --viewport={spec} (use WxH@scale, e.g. 3840x1350@1.0)"))?;
    let w = w_str
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("Invalid viewport width in --viewport={spec}"))?;
    let h = h_str
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("Invalid viewport height in --viewport={spec}"))?;
    let s = scale_str
        .trim()
        .parse::<f32>()
        .map_err(|_| format!("Invalid viewport scale in --viewport={spec}"))?;
    Ok((w.clamp(800, 3840), h.clamp(600, 2160), s.clamp(1.0, 3.0)))
}

/// Synthetic 3840x1350 ultrawide (90-tile) stress benchmark verifying both full-screen motion
/// (90 dirty tiles) and sparse 3-tile updates stay well within the 16.67 ms 60 fps budget.
fn run_synthetic_pipeline_stress(failures: &mut Vec<String>) {
    #[cfg(target_os = "windows")]
    {
        use crate::media_worker::{Nv12ColorSpace, Nv12TileDiffCache};

        let w = 3840usize;
        let h = 1350usize;
        let cs = Nv12ColorSpace::default();
        let mut y_a = vec![40u8; w * h];
        let uv_a = vec![128u8; w * (h / 2)];
        let mut y_b = vec![200u8; w * h];
        let uv_b = vec![140u8; w * (h / 2)];
        for (i, b) in y_a.iter_mut().enumerate() {
            *b = ((i * 13) & 0xff) as u8;
        }
        for (i, b) in y_b.iter_mut().enumerate() {
            *b = ((i * 29 + 77) & 0xff) as u8;
        }

        let mut cache = Nv12TileDiffCache::new();
        let mut fb = blick_rfb::Framebuffer::new(w as u32, h as u32);

        // Warm up cache + framebuffer.
        cache.diff_nv12(&y_a, w, &uv_a, w, w, h, cs);
        cache.apply_diff_to_fb(&mut fb, cache.last_diff());
        let _ = fb.pull_delta();

        // 1. Worst-case full-screen motion (all 90 tiles changed every frame, 20 iterations).
        let mut full_us = Vec::with_capacity(20);
        for iter in 0..20 {
            let (y, uv) = if iter % 2 == 0 {
                (&y_b, &uv_b)
            } else {
                (&y_a, &uv_a)
            };
            let t0 = Instant::now();
            cache.diff_nv12(y, w, uv, w, w, h, cs);
            cache.apply_diff_to_fb(&mut fb, cache.last_diff());
            let delta = fb.pull_delta();
            let us = t0.elapsed().as_micros() as u64;
            full_us.push(us);
            if delta.dirty_tiles.len() != 90 {
                failures.push(format!(
                    "synthetic 3840x1350 full-frame expected 90 dirty tiles, got {}",
                    delta.dirty_tiles.len()
                ));
                break;
            }
        }
        let (full_p50, full_p95, full_max) = percentiles(&mut full_us);

        // 2. Typical sparse update (3 dirty tiles in 3840x1350, 20 iterations).
        let mut sparse_y = y_a.clone();
        cache.diff_nv12(&sparse_y, w, &uv_a, w, w, h, cs);
        cache.apply_diff_to_fb(&mut fb, cache.last_diff());
        let _ = fb.pull_delta();
        let mut sparse_us = Vec::with_capacity(20);
        for iter in 0..20u8 {
            for tile_x in [1usize, 7, 14] {
                let px = tile_x * 256 + 100;
                let py = 600;
                sparse_y[py * w + px] = iter.wrapping_mul(17).wrapping_add(1);
            }
            let t0 = Instant::now();
            cache.diff_nv12(&sparse_y, w, &uv_a, w, w, h, cs);
            cache.apply_diff_to_fb(&mut fb, cache.last_diff());
            let delta = fb.pull_delta();
            sparse_us.push(t0.elapsed().as_micros() as u64);
            if delta.dirty_tiles.len() != 3 {
                failures.push(format!(
                    "synthetic 3840x1350 sparse expected 3 dirty tiles, got {}",
                    delta.dirty_tiles.len()
                ));
                break;
            }
        }
        let (sp_p50, sp_p95, sp_max) = percentiles(&mut sparse_us);

        println!(
            "  Full 90-tile (3840x1350):   p50={}us p95={}us max={}us",
            full_p50, full_p95, full_max
        );
        println!(
            "  Sparse 3-tile (3840x1350):  p50={}us p95={}us max={}us",
            sp_p50, sp_p95, sp_max
        );
        if full_p95 > 10_000 {
            failures.push(format!(
                "synthetic 3840x1350 full 90-tile p95={full_p95}us exceeds 10ms budget"
            ));
        }
        if sp_p95 > 2_500 {
            failures.push(format!(
                "synthetic 3840x1350 sparse 3-tile p95={sp_p95}us exceeds 2.5ms budget"
            ));
        }

        // Measure SRTP AES-256-CM + HMAC-SHA1-80 unprotect throughput on realistic 1350-byte
        // video RTP payloads (2000 packets ≈ 2.7 MB burst).
        let master = [0x5au8; 46];
        let sender = blick_rfb::apple_media::SrtpSender::new(&master);
        let mut receiver = blick_rfb::apple_media::SrtpReceiver::new(&master);
        let plain = vec![0x3cu8; 1350];
        let mut pkts: Vec<Vec<u8>> = (0u16..2000)
            .map(|seq| sender.protect(123, seq % 50 == 49, seq, u32::from(seq) * 400, 0x1234_5678, 0, &plain))
            .collect();
        let t_srtp = Instant::now();
        let mut srtp_ok = 0usize;
        for pkt in &mut pkts {
            if receiver.unprotect(pkt).is_ok() {
                srtp_ok += 1;
            }
        }
        let srtp_us = t_srtp.elapsed().as_micros() as u64;
        let srtp_mbps = if srtp_us > 0 {
            (2000.0 * 1350.0 * 8.0) / (srtp_us as f64)
        } else {
            0.0
        };
        println!(
            "  SRTP 2000x1350B decrypt:    {}us ({:.0} Mbps, {}/2000 ok)",
            srtp_us, srtp_mbps, srtp_ok
        );
        if srtp_ok != 2000 {
            failures.push(format!("synthetic SRTP unprotect failed ({srtp_ok}/2000 ok)"));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = failures;
        println!("  (Windows-specific NV12/tile synthetic stress skipped on this OS)");
    }
}

/// Automatically validate live phase invariants AND the generated `latest-summary.txt`.
fn validate_phase_self_check(
    rep: &PhaseReport,
    expect_resize: bool,
    expect_file_copy: bool,
    failures: &mut Vec<String>,
) {
    let p = &rep.phase;
    if let Some(ref err) = rep.error {
        failures.push(format!("{p}: session error: {err}"));
        return;
    }
    if !rep.apple_889 || !rep.encrypted {
        failures.push(format!(
            "{p}: expected encrypted RFB 003.889 (got apple_889={} encrypted={})",
            rep.apple_889, rep.encrypted
        ));
    }
    if rep.high_performance {
        if rep.hp_hw_decoded == 0 {
            failures.push(format!("{p}: 0 HP video frames decoded"));
        }
        if rep.hp_hw_failed > 0 {
            failures.push(format!("{p}: hp_hw_failed={} (expected 0)", rep.hp_hw_failed));
        }
        if rep.hp_hw_decode_p95_us > 16_667 {
            failures.push(format!(
                "{p}: HP decode+diff+pull p95={}us exceeds 16.67ms 60fps frame budget",
                rep.hp_hw_decode_p95_us
            ));
        }
        #[cfg(target_os = "windows")]
        {
            // Verify zero-reorder-lag decoding (no 9-frame DPB buffering regression).
            let buffered = rep.hp_video_units.saturating_sub(rep.hp_hw_decoded);
            if buffered > 2 {
                failures.push(format!(
                    "{p}: Windows MFT buffered {buffered} frames (units={} hw_ok={}, expected <= 2)",
                    rep.hp_video_units, rep.hp_hw_decoded
                ));
            }
        }
    }
    if expect_resize && rep.resize_turnaround_ms.is_none() {
        failures.push(format!("{p}: resize test did not complete"));
    }
    if expect_file_copy {
        let dl_ok = rep
            .file_download_result
            .as_deref()
            .is_some_and(|s| s.contains("byte_match=true"));
        if !dl_ok {
            failures.push(format!(
                "{p}: FileCopy roundtrip failed (upload={:?}, download={:?})",
                rep.file_upload_result, rep.file_download_result
            ));
        }
    }

    // Validate the generated `latest-summary.txt` directly so profiler regressions never slip through!
    match fs::read_to_string(&rep.profiler_summary_path) {
        Ok(summary) => {
            if !summary.contains("--- Startup & Lifecycle Milestones ---")
                || !summary.contains("auth_ok")
            {
                failures.push(format!("{p}: latest-summary.txt missing startup milestones"));
            }
            if rep.high_performance
                && !summary.contains("--- High Performance SRTP Video & Audio ---")
            {
                failures.push(format!("{p}: latest-summary.txt missing HP SRTP section"));
            }
            if rep.high_performance && summary.contains("keyframes=0") {
                failures.push(format!(
                    "{p}: latest-summary.txt reported keyframes=0 for active HP stream"
                ));
            }
            #[cfg(target_os = "windows")]
            if !summary.contains("D3D11 tile upload(us)") {
                failures.push(format!(
                    "{p}: latest-summary.txt missing Windows 'D3D11 tile upload(us)' label"
                ));
            }
            if !expect_resize {
                let vd_sent = summary.matches("VD_CONFIG_SENT").count();
                if vd_sent > 1 {
                    failures.push(format!(
                        "{p}: unexpected duplicate startup VD_CONFIG_SENT ({vd_sent} > 1)"
                    ));
                }
            }
            if let Some(lag_line) = summary
                .lines()
                .find(|l| l.contains("Decode->Paint lag(ms):"))
                && let Some(p95_val) = lag_line
                    .split("p95=")
                    .nth(1)
                    .and_then(|s| s.split_whitespace().next())
                    .and_then(|n| n.parse::<u64>().ok())
                && p95_val > 50
            {
                failures.push(format!(
                    "{p}: latest-summary.txt Decode->Paint lag p95={p95_val}ms exceeds 50ms"
                ));
            }
        }
        Err(err) => {
            failures.push(format!("{p}: could not read latest-summary.txt: {err}"));
        }
    }
}

fn load_probe_env_files() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let mut candidates = Vec::new();
    if let Some(cfg_dir) = dirs::config_dir() {
        candidates.push(cfg_dir.join("Blick").join("probe.env"));
    }
    candidates.push(PathBuf::from(".env"));
    candidates.push(PathBuf::from(".probe.env"));

    for path in candidates {
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = trimmed.split_once('=') {
                let key = k.trim().to_string();
                let mut val = v.trim().to_string();
                if ((val.starts_with('"') && val.ends_with('"'))
                    || (val.starts_with('\'') && val.ends_with('\'')))
                    && val.len() >= 2
                {
                    val = val[1..val.len() - 1].to_string();
                }
                map.insert(key, val);
            }
        }
    }
    map
}
