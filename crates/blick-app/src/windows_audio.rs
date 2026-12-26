//! Native Windows WASAPI audio renderer playing decoded 48 kHz stereo PCM from
//! High Performance SRTP AAC-ELD packets (`AacEldDecoder`).

#![allow(unsafe_code)]

use std::time::{Duration, Instant};

use tracing::{debug, info, warn};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};

use crate::aac_eld::{AAC_ELD_CHANNELS, AAC_ELD_SAMPLE_RATE, AacEldDecoder};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
/// 100 ms shared-mode WASAPI ring buffer in 100-nanosecond `REFERENCE_TIME` units.
const BUFFER_DURATION_100NS: i64 = 1_000_000;
/// Pre-buffer 20 ms (2 × 480-sample AAC-ELD frames at 48 kHz) before starting playback
/// so minor UDP arrival jitter on the first packet does not cause an immediate underrun glitch.
const PREBUFFER_FRAMES: u32 = 960;
/// If queued audio exceeds ~80 ms, reset the ring buffer rather than locking in high latency.
const MAX_QUEUED_FRAMES: u32 = 3840;
/// Minimum interval between automatic WASAPI re-initialization attempts after device loss.
const REINIT_RETRY_INTERVAL: Duration = Duration::from_millis(500);

struct WasapiOutput {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    started: bool,
    buffered_before_start: u32,
}

impl WasapiOutput {
    unsafe fn open() -> Result<Self, String> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                    .map_err(|e| format!("Failed to create WASAPI IMMDeviceEnumerator: {e}"))?;

            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .map_err(|e| format!("No default Windows audio output endpoint available: {e}"))?;

            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| format!("Failed to activate WASAPI IAudioClient: {e}"))?;

            let block_align = AAC_ELD_CHANNELS * 4;
            let format = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: AAC_ELD_CHANNELS,
                nSamplesPerSec: AAC_ELD_SAMPLE_RATE,
                nAvgBytesPerSec: AAC_ELD_SAMPLE_RATE * u32::from(block_align),
                nBlockAlign: block_align,
                wBitsPerSample: 32,
                cbSize: 0,
            };

            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    BUFFER_DURATION_100NS,
                    0,
                    &format,
                    None,
                )
                .map_err(|e| format!("WASAPI IAudioClient::Initialize failed: {e}"))?;

            let buffer_frames = client
                .GetBufferSize()
                .map_err(|e| format!("WASAPI GetBufferSize failed: {e}"))?;
            if buffer_frames == 0 {
                return Err("WASAPI returned 0-frame buffer size".to_string());
            }

            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("WASAPI GetService<IAudioRenderClient> failed: {e}"))?;

            debug!(
                buffer_frames,
                sample_rate = AAC_ELD_SAMPLE_RATE,
                channels = AAC_ELD_CHANNELS,
                "Windows WASAPI AAC-ELD audio output initialized"
            );

            Ok(Self {
                client,
                render,
                buffer_frames,
                started: false,
                buffered_before_start: 0,
            })
        }
    }

    fn stop_and_reset(&mut self) {
        unsafe {
            if self.started {
                let _ = self.client.Stop();
            }
            let _ = self.client.Reset();
        }
        self.started = false;
        self.buffered_before_start = 0;
    }
}

impl Drop for WasapiOutput {
    fn drop(&mut self) {
        if self.started {
            unsafe {
                let _ = self.client.Stop();
            }
        }
    }
}

/// WASAPI shared-mode audio player fed by pure-Rust [`AacEldDecoder`].
///
/// Automatically recovers from `AUDCLNT_E_DEVICE_INVALIDATED` (headphone / Bluetooth /
/// default playback device switches) by reopening the active default endpoint.
pub struct WindowsAudioPlayer {
    decoder: AacEldDecoder,
    // Drop `output` BEFORE `CoUninitialize` in `Drop`.
    output: Option<WasapiOutput>,
    com_initialized: bool,
    last_reinit_attempt: Instant,
    muted: bool,
}

impl WindowsAudioPlayer {
    pub fn new(muted: bool) -> Option<Self> {
        let decoder = match AacEldDecoder::new() {
            Ok(d) => d,
            Err(err) => {
                warn!(%err, "Failed to create Windows AAC-ELD decoder");
                return None;
            }
        };

        // COM may already be initialized on this thread; RPC_E_CHANGED_MODE returns Err
        // and must NOT be paired with CoUninitialize.
        let com_initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        let output = match unsafe { WasapiOutput::open() } {
            Ok(out) => Some(out),
            Err(err) => {
                warn!(%err, "Initial WASAPI audio output open failed; will retry on audio packets");
                None
            }
        };

        Some(Self {
            decoder,
            output,
            com_initialized,
            last_reinit_attempt: Instant::now(),
            muted,
        })
    }

    pub fn set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        if muted && let Some(ref mut out) = self.output {
            out.stop_and_reset();
        }
    }

    fn ensure_output(&mut self) -> bool {
        if self.output.is_some() {
            return true;
        }
        if self.last_reinit_attempt.elapsed() < REINIT_RETRY_INTERVAL {
            return false;
        }
        self.last_reinit_attempt = Instant::now();
        match unsafe { WasapiOutput::open() } {
            Ok(out) => {
                info!("Recovered Windows WASAPI audio output on default endpoint");
                self.output = Some(out);
                true
            }
            Err(err) => {
                debug!(%err, "WASAPI audio endpoint reopen still unavailable");
                false
            }
        }
    }

    pub fn push_packet(&mut self, payload: &[u8]) {
        if self.muted || payload.is_empty() {
            return;
        }
        let Ok(samples) = self.decoder.decode_f32(payload) else {
            return;
        };
        let channels = usize::from(AAC_ELD_CHANNELS);
        let frames = (samples.len() / channels) as u32;
        if frames == 0 || !self.ensure_output() {
            return;
        }

        let mut invalidated = false;
        if let Some(ref mut out) = self.output {
            unsafe {
                let padding = match out.client.GetCurrentPadding() {
                    Ok(p) => p,
                    Err(err) => {
                        warn!(error = %err, "WASAPI GetCurrentPadding failed; reopening audio endpoint");
                        invalidated = true;
                        0
                    }
                };
                if !invalidated {
                    let available = out.buffer_frames.saturating_sub(padding);
                    let high_water = out.buffer_frames.min(MAX_QUEUED_FRAMES);
                    if available < frames || padding > high_water {
                        // Trim accumulated drift/stall latency rather than staying pinned at ~100 ms.
                        out.stop_and_reset();
                    }
                    if out.buffer_frames >= frames {
                        match out.render.GetBuffer(frames) {
                            Ok(dst_ptr) => {
                                let byte_len =
                                    (frames as usize) * channels * std::mem::size_of::<f32>();
                                if dst_ptr.is_null() {
                                    invalidated = true;
                                } else {
                                    std::ptr::copy_nonoverlapping(
                                        samples.as_ptr() as *const u8,
                                        dst_ptr,
                                        byte_len,
                                    );
                                }
                                if !invalidated
                                    && let Err(err) = out.render.ReleaseBuffer(frames, 0)
                                {
                                    warn!(error = %err, "WASAPI ReleaseBuffer failed; reopening audio endpoint");
                                    invalidated = true;
                                } else if !out.started {
                                    out.buffered_before_start =
                                        out.buffered_before_start.saturating_add(frames);
                                    let target = PREBUFFER_FRAMES.min(out.buffer_frames / 2).max(frames);
                                    if out.buffered_before_start >= target {
                                        if let Err(err) = out.client.Start() {
                                            warn!(error = %err, "WASAPI Start failed; reopening audio endpoint");
                                            invalidated = true;
                                        } else {
                                            out.started = true;
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(error = %err, "WASAPI GetBuffer failed; reopening audio endpoint");
                                invalidated = true;
                            }
                        }
                    }
                }
            }
        }

        if invalidated {
            self.output = None;
            self.last_reinit_attempt = Instant::now() - REINIT_RETRY_INTERVAL;
        }
    }
}

impl Drop for WindowsAudioPlayer {
    fn drop(&mut self) {
        self.output = None;
        if self.com_initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}
