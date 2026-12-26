//! Pure-Rust AAC-ELD (48 kHz stereo, 480 samples/packet) audio decoder used for
//! cross-platform High Performance SRTP audio playback (Windows WASAPI and headless probe verification).

use rusty_aac::config::{EldConfig, StreamConfig, aot, sf_index_for_any_rate};
use rusty_aac::decode::Decoder;

/// Standard sample rate used by Apple `RFB 003.889` High Performance AAC-ELD streams.
pub const AAC_ELD_SAMPLE_RATE: u32 = 48_000;
/// Stereo channel count used by Apple `RFB 003.889` High Performance AAC-ELD streams.
pub const AAC_ELD_CHANNELS: u16 = 2;
/// Samples per channel per access unit (`10 ms` at 48 kHz).
pub const AAC_ELD_FRAME_SAMPLES: usize = 480;

/// Stateful pure-Rust decoder for raw 48 kHz stereo 480-sample ER AAC-ELD access units.
pub struct AacEldDecoder {
    inner: Decoder,
}

impl AacEldDecoder {
    /// Construct a new ER AAC-ELD decoder configured for 48 kHz stereo 480-sample packets.
    pub fn new() -> Result<Self, String> {
        let cfg = StreamConfig {
            object_type: aot::ER_AAC_ELD,
            sf_index: sf_index_for_any_rate(AAC_ELD_SAMPLE_RATE),
            sample_rate: AAC_ELD_SAMPLE_RATE,
            channel_config: AAC_ELD_CHANNELS as u8,
            pce: None,
            frame_length: AAC_ELD_FRAME_SAMPLES,
            depends_on_core_coder: false,
            core_coder_delay: 0,
            section_data_resilience: false,
            scalefactor_data_resilience: false,
            spectral_data_resilience: false,
            ep_config: 0,
            sbr: false,
            sbr_explicitly_absent: true,
            ps: false,
            ext_sample_rate: AAC_ELD_SAMPLE_RATE,
            ext_rate_signalled: false,
            eld: Some(EldConfig::default()),
        };
        let inner = Decoder::with_stream_config(cfg)
            .map_err(|e| format!("failed to initialize AAC-ELD decoder: {e}"))?;
        Ok(Self { inner })
    }

    /// Decode one raw AAC-ELD access unit into interleaved stereo `f32` PCM samples in `[-1.0, 1.0]`.
    pub fn decode_f32(&mut self, payload: &[u8]) -> Result<Vec<f32>, String> {
        if payload.is_empty() {
            return Err("empty AAC-ELD access unit".to_string());
        }
        let decoded = self
            .inner
            .decode(payload, None)
            .map_err(|e| format!("AAC-ELD decode error: {e}"))?;
        Ok(decoded.samples)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aac_eld_decoder_initializes_for_48khz_stereo_480_samples() {
        let mut dec = AacEldDecoder::new().expect("ER AAC-ELD decoder must initialize");
        assert!(dec.decode_f32(&[]).is_err());
        // Truncated/corrupt frame must return Err cleanly without panicking.
        let _ = dec.decode_f32(&[0xff, 0x00]);
    }
}
