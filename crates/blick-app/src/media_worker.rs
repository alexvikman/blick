//! Dedicated background media worker thread for High Performance hardware video decoding
//! (VideoToolbox on macOS, Media Foundation H.264 MFT on Windows) and AAC-ELD audio playback
//! (CoreAudio AudioQueue on macOS, pure-Rust AAC-ELD + WASAPI on Windows).
//!
//! Supports dual virtual display streams (`display_index: 0 | 1`) with independent decoders so
//! switching displays is instantaneous without waiting for a new keyframe.

#![allow(unsafe_code)]

use std::sync::mpsc as std_mpsc;
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[cfg(target_os = "windows")]
use blick_rfb::RfbSession;
use blick_rfb::{EncodedAudioFrame, EncodedVideoFrame, MediaCodec};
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
use crate::windows_video_decoder::WindowsVideoDecoder;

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

#[cfg(target_os = "windows")]
pub type SecondaryBgraFrame = (u32, u32, u64, Vec<u8>);
#[cfg(target_os = "windows")]
type SecondaryBgraSlot = Arc<Mutex<Option<SecondaryBgraFrame>>>;

/// Handle to the per-session off-main-thread hardware video/audio decode worker.
pub struct MediaDecodeWorker {
    tx: std_mpsc::Sender<MediaWork>,
    #[cfg(target_os = "macos")]
    latest_surfaces: Arc<Mutex<[MacSurfaceSlot; 2]>>,
    #[cfg(target_os = "macos")]
    prefer_edr: AtomicBool,
    #[cfg(target_os = "windows")]
    secondary_bgra: SecondaryBgraSlot,
    #[cfg(target_os = "windows")]
    secondary_window_open: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MediaDecodeWorker {
    /// Spawn a background decode worker thread.
    ///
    /// On Windows, `bgra_sink` writes decoded frames directly into the RFB session's
    /// diffed 256×256 tile framebuffer off the UI thread.
    #[cfg(target_os = "macos")]
    pub fn spawn(
        initial_muted: bool,
        notify_tx: tokio_mpsc::UnboundedSender<MediaWorkerEvent>,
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
                            if let Some(pixel_buf) = decoders[idx].decode(&frame) {
                                let g = frame_gen.fetch_add(1, Ordering::Relaxed);
                                if let Ok(mut guard) = slots_bg.lock() {
                                    guard[idx] = Some((SendPixelBuffer(pixel_buf), g));
                                }
                                let _ = notify_tx.send(MediaWorkerEvent::FrameReady {
                                    display_index: idx as u8,
                                    width: frame.width,
                                    height: frame.height,
                                });
                            }
                        }
                        MediaWork::Audio(pkt) => {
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
        bgra_sink: impl Fn(u32, u32, &[u8]) + Send + 'static,
    ) -> Self {
        let (tx, rx) = std_mpsc::channel::<MediaWork>();
        let secondary_bgra: SecondaryBgraSlot = Arc::new(Mutex::new(None));
        let secondary_window_open = Arc::new(AtomicBool::new(false));
        let sec_bgra_bg = Arc::clone(&secondary_bgra);
        let sec_open_bg = Arc::clone(&secondary_window_open);

        let join = std::thread::Builder::new()
            .name("blick-media-dec".to_string())
            .spawn(move || {
                let mut decoders: [Option<WindowsVideoDecoder>; 2] = [None, None];
                let mut audio: Option<WindowsAudioPlayer> = None;
                let mut audio_init_failed = false;
                let mut muted = initial_muted;
                let mut active_display: u8 = 0;
                let mut bgra_scratch: Vec<u8> = Vec::new();
                let mut failed = false;
                let sec_gen = AtomicU64::new(1);

                while let Ok(work) = rx.recv() {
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
                            if let Some(ref mut dec) = decoders[idx]
                                && let Some((w, h)) = dec.decode(&frame, &mut bgra_scratch)
                            {
                                let mut emitted = false;
                                if idx as u8 == active_display {
                                    bgra_sink(w, h, &bgra_scratch);
                                    emitted = true;
                                }
                                if idx == 1 && sec_open_bg.load(Ordering::Relaxed) {
                                    let g = sec_gen.fetch_add(1, Ordering::Relaxed);
                                    if let Ok(mut guard) = sec_bgra_bg.lock() {
                                        *guard = Some((w, h, g, bgra_scratch.clone()));
                                    }
                                    emitted = true;
                                }
                                if emitted {
                                    let _ = notify_tx.send(MediaWorkerEvent::FrameReady {
                                        display_index: idx as u8,
                                        width: w,
                                        height: h,
                                    });
                                }
                            }
                        }
                        MediaWork::Audio(pkt) => {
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
                            active_display = d.min(1);
                        }
                        MediaWork::Reset => {
                            decoders[0] = None;
                            decoders[1] = None;
                            audio = None;
                            audio_init_failed = false;
                            failed = false;
                            if let Ok(mut guard) = sec_bgra_bg.lock() {
                                *guard = None;
                            }
                        }
                        MediaWork::Shutdown => break,
                    }
                }
            })
            .ok();

        Self {
            tx,
            secondary_bgra,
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
        self.secondary_window_open.store(_open, Ordering::Relaxed);
    }

    /// Take the latest decoded BGRA frame for Virtual Display #2 on Windows.
    #[cfg(target_os = "windows")]
    pub fn take_secondary_bgra(&self) -> Option<SecondaryBgraFrame> {
        self.secondary_bgra.lock().ok().and_then(|mut g| g.take())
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

/// Helper to build a cloneable framebuffer sink on Windows.
#[cfg(target_os = "windows")]
pub fn windows_fb_sink(session: &RfbSession) -> impl Fn(u32, u32, &[u8]) + Send + 'static {
    session.bgra_diff_writer()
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

/// Convert NV12 (`Y` + interleaved `CbCr`) planes to tightly packed BGRA8888 pixels.
///
/// Supports both full-range (`0..255`) and limited-range (`16..235`) in BT.709 and BT.601,
/// and converts only `width × height` visible pixels (cropping any macroblock-padded rows below
/// `height` while the caller indexes `uv_plane` starting at `y_stride * coded_height`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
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
    let even_w = width & !1;
    let even_h = height & !1;
    let dst_row_bytes = width * 4;

    // Fixed-point 8-bit fractional coefficients:
    //   R = (y_term + r_cr * cr + 128) >> 8
    //   G = (y_term + g_cb * cb + g_cr * cr + 128) >> 8
    //   B = (y_term + b_cb * cb + 128) >> 8
    let (y_off, y_mul, r_cr, g_cb, g_cr, b_cb): (i32, i32, i32, i32, i32, i32) =
        match (color.full_range, color.bt601) {
            // Full-range BT.709: R=Y+1.5748*Cr, G=Y-0.1873*Cb-0.4681*Cr, B=Y+1.8556*Cb
            (true, false) => (0, 256, 403, -48, -120, 475),
            // Full-range BT.601: R=Y+1.4020*Cr, G=Y-0.3441*Cb-0.7141*Cr, B=Y+1.7720*Cb
            (true, true) => (0, 256, 359, -88, -183, 454),
            // Limited-range BT.709: C=(Y-16)*1.1644
            (false, false) => (16, 298, 459, -55, -136, 541),
            // Limited-range BT.601: C=(Y-16)*1.1644
            (false, true) => (16, 298, 409, -100, -208, 516),
        };

    let mut row = 0usize;
    while row < even_h {
        let y_row0 = &y_plane[row * y_stride..row * y_stride + width];
        let y_row1 = &y_plane[(row + 1) * y_stride..(row + 1) * y_stride + width];
        let uv_row = &uv_plane[(row >> 1) * uv_stride..(row >> 1) * uv_stride + even_w];
        let (dst0, dst1) =
            out[row * dst_row_bytes..(row + 2) * dst_row_bytes].split_at_mut(dst_row_bytes);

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
        row += 2;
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
}
