//! Native Windows WASAPI audio renderer playing decoded 48 kHz stereo PCM from
//! High Performance SRTP AAC-ELD packets (`AacEldDecoder`).

#![allow(unsafe_code)]

use tracing::{debug, warn};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};

use crate::aac_eld::{AAC_ELD_CHANNELS, AAC_ELD_SAMPLE_RATE, AacEldDecoder};

const WAVE_FORMAT_IEEE_FLOAT: u16 = 0x0003;
/// 100 ms shared-mode WASAPI ring buffer in 100-nanosecond `REFERENCE_TIME` units.
const BUFFER_DURATION_100NS: i64 = 1_000_000;

/// WASAPI shared-mode audio player fed by pure-Rust [`AacEldDecoder`].
pub struct WindowsAudioPlayer {
    decoder: AacEldDecoder,
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
    started: bool,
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

        unsafe {
            // COM may already be initialized on this thread; RPC_E_CHANGED_MODE is fine.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

            let enumerator: IMMDeviceEnumerator =
                match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                    Ok(e) => e,
                    Err(err) => {
                        warn!(error = %err, "Failed to create WASAPI IMMDeviceEnumerator");
                        return None;
                    }
                };

            let device = match enumerator.GetDefaultAudioEndpoint(eRender, eConsole) {
                Ok(d) => d,
                Err(err) => {
                    warn!(error = %err, "No default Windows audio output endpoint available");
                    return None;
                }
            };

            let client: IAudioClient = match device.Activate(CLSCTX_ALL, None) {
                Ok(c) => c,
                Err(err) => {
                    warn!(error = %err, "Failed to activate WASAPI IAudioClient");
                    return None;
                }
            };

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
            if let Err(err) = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                BUFFER_DURATION_100NS,
                0,
                &format,
                None,
            ) {
                warn!(error = %err, "WASAPI IAudioClient::Initialize failed");
                return None;
            }

            let buffer_frames = match client.GetBufferSize() {
                Ok(n) if n > 0 => n,
                Ok(_) => return None,
                Err(err) => {
                    warn!(error = %err, "WASAPI GetBufferSize failed");
                    return None;
                }
            };

            let render: IAudioRenderClient = match client.GetService() {
                Ok(r) => r,
                Err(err) => {
                    warn!(error = %err, "WASAPI GetService<IAudioRenderClient> failed");
                    return None;
                }
            };

            debug!(
                buffer_frames,
                sample_rate = AAC_ELD_SAMPLE_RATE,
                channels = AAC_ELD_CHANNELS,
                "Windows WASAPI AAC-ELD audio output initialized"
            );

            Some(Self {
                decoder,
                client,
                render,
                buffer_frames,
                started: false,
                muted,
            })
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        if muted && self.started {
            unsafe {
                let _ = self.client.Stop();
                let _ = self.client.Reset();
            }
            self.started = false;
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
        if frames == 0 {
            return;
        }

        unsafe {
            let Ok(padding) = self.client.GetCurrentPadding() else {
                return;
            };
            let available = self.buffer_frames.saturating_sub(padding);
            if available < frames {
                // Drop overflow packet rather than accumulating multi-hundred-ms latency.
                return;
            }
            let Ok(dst_ptr) = self.render.GetBuffer(frames) else {
                return;
            };
            let byte_len = (frames as usize) * channels * std::mem::size_of::<f32>();
            std::ptr::copy_nonoverlapping(samples.as_ptr() as *const u8, dst_ptr, byte_len);
            let _ = self.render.ReleaseBuffer(frames, 0);

            if !self.started && self.client.Start().is_ok() {
                self.started = true;
            }
        }
    }
}

impl Drop for WindowsAudioPlayer {
    fn drop(&mut self) {
        if self.started {
            unsafe {
                let _ = self.client.Stop();
            }
        }
    }
}
