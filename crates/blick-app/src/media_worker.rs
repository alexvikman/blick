//! Dedicated background media worker thread for High Performance hardware video decoding
//! (VideoToolbox on macOS, Media Foundation H.264 MFT on Windows) and AAC-ELD audio playback.
//!
//! Keeping synchronous hardware decode and codec session creation off the GPUI UI thread
//! eliminates 90–130 ms cold-start stalls and keeps mouse input & painting at 120 Hz.

#![allow(unsafe_code)]

use std::sync::mpsc as std_mpsc;
#[cfg(target_os = "macos")]
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

#[cfg(target_os = "windows")]
use blick_rfb::RfbSession;
use blick_rfb::{EncodedAudioFrame, EncodedVideoFrame};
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
    FrameReady { width: u32, height: u32 },
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    DecoderUnavailable(String),
}

enum MediaWork {
    Video(EncodedVideoFrame),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Audio(EncodedAudioFrame),
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    SetMuted(bool),
    Reset,
    Shutdown,
}

/// Handle to the per-session off-main-thread hardware video/audio decode worker.
pub struct MediaDecodeWorker {
    tx: std_mpsc::Sender<MediaWork>,
    #[cfg(target_os = "macos")]
    latest_surface: Arc<Mutex<Option<SendPixelBuffer>>>,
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
        let latest_surface: Arc<Mutex<Option<SendPixelBuffer>>> = Arc::new(Mutex::new(None));
        let slot_bg = Arc::clone(&latest_surface);

        let join = std::thread::Builder::new()
            .name("blick-media-dec".to_string())
            .spawn(move || {
                let mut decoder = MacVideoDecoder::new();
                let mut audio: Option<MacAudioPlayer> = None;
                let mut muted = initial_muted;

                while let Ok(work) = rx.recv() {
                    match work {
                        MediaWork::Video(frame) => {
                            if let Some(pixel_buf) = decoder.decode(&frame) {
                                if let Ok(mut guard) = slot_bg.lock() {
                                    *guard = Some(SendPixelBuffer(pixel_buf));
                                }
                                let _ = notify_tx.send(MediaWorkerEvent::FrameReady {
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
                        MediaWork::Reset => {
                            decoder.reset();
                            audio = None;
                            if let Ok(mut guard) = slot_bg.lock() {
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
            latest_surface,
            join,
        }
    }

    #[cfg(target_os = "windows")]
    pub fn spawn(
        _initial_muted: bool,
        notify_tx: tokio_mpsc::UnboundedSender<MediaWorkerEvent>,
        bgra_sink: impl Fn(u32, u32, &[u8]) + Send + 'static,
    ) -> Self {
        let (tx, rx) = std_mpsc::channel::<MediaWork>();

        let join = std::thread::Builder::new()
            .name("blick-media-dec".to_string())
            .spawn(move || {
                let mut decoder: Option<WindowsVideoDecoder> = None;
                let mut bgra_scratch: Vec<u8> = Vec::new();
                let mut failed = false;

                while let Ok(work) = rx.recv() {
                    match work {
                        MediaWork::Video(frame) => {
                            if failed {
                                continue;
                            }
                            if decoder.is_none() {
                                match WindowsVideoDecoder::new(frame.width, frame.height) {
                                    Ok(dec) => decoder = Some(dec),
                                    Err(err) => {
                                        failed = true;
                                        let _ = notify_tx
                                            .send(MediaWorkerEvent::DecoderUnavailable(err));
                                        continue;
                                    }
                                }
                            }
                            if let Some(ref mut dec) = decoder
                                && let Some((w, h)) = dec.decode(&frame, &mut bgra_scratch)
                            {
                                bgra_sink(w, h, &bgra_scratch);
                                let _ = notify_tx.send(MediaWorkerEvent::FrameReady {
                                    width: w,
                                    height: h,
                                });
                            }
                        }
                        MediaWork::Audio(_) | MediaWork::SetMuted(_) => {}
                        MediaWork::Reset => {
                            decoder = None;
                            failed = false;
                        }
                        MediaWork::Shutdown => break,
                    }
                }
            })
            .ok();

        Self { tx, join }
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

    pub fn reset(&self) {
        #[cfg(target_os = "macos")]
        if let Ok(mut guard) = self.latest_surface.lock() {
            *guard = None;
        }
        let _ = self.tx.send(MediaWork::Reset);
    }

    /// Return the latest hardware-decoded `CVPixelBuffer` for zero-copy Metal presentation.
    #[cfg(target_os = "macos")]
    pub fn latest_surface(&self) -> Option<CFRetained<CVPixelBuffer>> {
        self.latest_surface
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.0.clone()))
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
