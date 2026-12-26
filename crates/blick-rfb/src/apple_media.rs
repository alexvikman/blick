//! Apple RFB `003.889` High Performance media stream protocol (encoding `1010` / message `0x1c`).
//!
//! Negotiates encrypted SRTP/SRTCP UDP video (HEVC or H.264, 60 fps, whole-frame `tilesPerFrame = 1`)
//! and audio (AAC-ELD 48 kHz stereo) streams with macOS Screen Sharing / ARD, authenticates and
//! decrypts incoming RTP packets (RFC 3711 AES-256-CM + HMAC-SHA1-80), reassembles complete
//! video access units (RFC 7798 HEVC / RFC 6184 H.264) and audio frames, and sends periodic
//! SRTCP keepalives, `RCTL` one-way-delay rate feedback, reference ACKs, and PLI recovery requests.

use std::collections::HashMap;
use std::io::Write as _;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aes::Aes256;
use aes::cipher::{BlockEncrypt as _, KeyInit as _};
use sha1::{Digest as _, Sha1};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zeroize::Zeroize;

use crate::{RfbError, RfbEvent};

/// RFB encoding `1010` (`0x3f2`): macOS High Performance media stream negotiation & replies.
pub const ENCODING_MEDIA_STREAM: i32 = 1010;

/// RFB client message `0x1c`: media stream server configuration & offer payload.
pub const MSG_MEDIA_STREAM_CONFIG: u8 = 0x1c;

/// `0x1c` flags: 60 fps + capture display without baking cursor into video frames.
pub const FLAG_60FPS: u32 = 0x1;
pub const FLAG_NO_CURSOR: u32 = 0x4;
pub const DEFAULT_MEDIA_FLAGS: u32 = FLAG_60FPS | FLAG_NO_CURSOR;

/// 46-byte SRTP master key material: 32 bytes AES-256 key + 14 bytes salt.
pub type MasterKey = [u8; 46];

/// `(viewer_to_server, server_to_viewer)` SRTP master keys.
pub type KeyPair = (MasterKey, MasterKey);

const MODE_AUDIO: u8 = 8;
const MODE_VIDEO: u8 = 7;

const REMOTE_ENDPOINT_INFO: &[u8] = &[
    0x08, 0x00, 0x10, 0x01, 0x1a, 0x0d, b'V', b'i', b'r', b't', b'u', b'a', b'l', b'M', b'a', b'c',
    b'2', b',', b'1', 0x22, 0x08, b'2', b'2', b'1', b'5', b'.', b'5', b'.', b'1', 0x2a, 0x05,
    b'2', b'5', b'G', b'8', b'3',
];
const NEGOTIATOR_VERSION: &str = "Viceroy 1.7.0";
const AUDIO_CAP_ID: u64 = 17_169_649_764_059_066_368;
const VIDEO_CAP_ID: u64 = 17_169_649_764_516_085_760;

const CODEC_BITRATE_ENTRIES: &[(u64, u64, Option<u64>)] = &[
    (1, 299, None),
    (4074, 0, Some(16_384)),
    (0, 75_000_000, Some(524_288)),
    (0, 20_000_000, Some(98_304)),
    (0, 40_000_000, Some(12_288)),
    (0, 60_000_000, Some(262_144)),
    (16, 4100, None),
    (0, 100_000_000, Some(1_048_576)),
    (4, 6500, None),
    (0, 6_000_000, Some(131_072)),
];

const AUTH_TAG_LEN: usize = 10;
const EXTENSION_PROFILE: u16 = 0x9301;
const EXTENSION_VARIES: u16 = 0x0030;
const EXTENSION_REFRESH: u16 = 0x0020;

const RTCP_RECEIVER_REPORT: u8 = 201;
const VIDEO_CLOCK_HZ: f64 = 24_000.0;
const REPORTED_BANDWIDTH_KBPS: u16 = 60_000;
const SPURIOUS_LAG_SECS: f64 = 30.0;

const HEVC_NAL_AP: u8 = 48;
const HEVC_NAL_FU: u8 = 49;
const H264_STAP_A: u8 = 24;
const H264_FU_A: u8 = 28;
const H264_DESCRIPTION: u8 = 18;
const H264_IDR: u8 = 5;
const H264_SPS: u8 = 7;
const H264_PPS: u8 = 8;

/// Video codec negotiated for High Performance mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaCodec {
    /// HEVC (H.265, RTP PT 100) — ideal for Apple Silicon hardware decode.
    #[default]
    Hevc,
    /// H.264 High profile 8-bit 4:2:0 (RTP PT 123) — universally supported by built-in Windows MFT & VideoToolbox.
    H264,
}

impl MediaCodec {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hevc => "HEVC",
            Self::H264 => "H.264",
        }
    }

    pub fn is_irap_or_idr(self, nal: &[u8]) -> bool {
        if nal.is_empty() {
            return false;
        }
        match self {
            Self::Hevc => (16..=23).contains(&hevc_nal_type(nal[0])),
            Self::H264 => (nal[0] & 0x1f) == H264_IDR,
        }
    }

    pub fn is_parameter_set(self, nal: &[u8]) -> bool {
        if nal.is_empty() {
            return false;
        }
        match self {
            Self::Hevc => (32..=34).contains(&hevc_nal_type(nal[0])),
            Self::H264 => matches!(nal[0] & 0x1f, H264_SPS | H264_PPS),
        }
    }
}

/// Complete reassembled video access unit (NAL units without Annex-B start codes).
#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub codec: MediaCodec,
    pub width: u32,
    pub height: u32,
    pub timestamp: u32,
    pub is_keyframe: bool,
    /// Virtual display stream index (`0` = primary `video_port`, `1` = secondary `video2_port`).
    pub display_index: u8,
    /// Whether this video stream was negotiated as 10-bit HDR (`video_flags & 0x02 != 0`).
    pub is_hdr: bool,
    /// Number of tiles carried in this access unit (`1` for whole-frame mode, `> 1` for multi-tile).
    pub tiles_per_frame: u8,
    pub nalus: Vec<Vec<u8>>,
}

/// Single AAC-ELD audio access unit (48 kHz stereo, 480 samples/packet).
#[derive(Debug, Clone)]
pub struct EncodedAudioFrame {
    pub timestamp: u32,
    pub payload: Vec<u8>,
}

/// Parsed server reply carried inside an encoding-`1010` rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaReply {
    Ports {
        audio_port: u16,
        video_port: u16,
        video1_hdr: bool,
        video2_port: Option<u16>,
        video2_hdr: bool,
    },
    Answer {
        videos: usize,
    },
    Error {
        kind: u32,
        sub_code: u32,
    },
    Other(u16),
}

/// Parse the payload of an encoding-`1010` rectangle (following its `u16` length prefix).
pub fn parse_media_reply(body: &[u8]) -> Result<MediaReply, RfbError> {
    if body.len() < 8 {
        return Err(RfbError::Protocol(format!(
            "media stream reply too short ({} bytes)",
            body.len()
        )));
    }
    let kind = u16::from_be_bytes([body[0], body[1]]);
    match kind {
        1 => {
            if body.len() < 36 {
                return Err(RfbError::Protocol(format!(
                    "media stream ports reply truncated ({} bytes)",
                    body.len()
                )));
            }
            let audio_flags = u32::from_be_bytes([body[10], body[11], body[12], body[13]]);
            let video_flags = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
            let video2_flags = u32::from_be_bytes([body[22], body[23], body[24], body[25]]);
            if (audio_flags & video_flags & 1) == 0 {
                return Err(RfbError::Protocol(
                    "media stream ports reply did not enable both audio and video legs".to_string(),
                ));
            }
            let video2_port = (video2_flags & 1 != 0)
                .then(|| u16::from_be_bytes([body[20], body[21]]));
            Ok(MediaReply::Ports {
                audio_port: u16::from_be_bytes([body[8], body[9]]),
                video_port: u16::from_be_bytes([body[14], body[15]]),
                video1_hdr: (video_flags & 2) != 0,
                video2_port,
                video2_hdr: video2_port.is_some() && (video2_flags & 2) != 0,
            })
        }
        2 => {
            if body.len() < 18 {
                return Err(RfbError::Protocol(format!(
                    "media stream answer truncated ({} bytes)",
                    body.len()
                )));
            }
            let audio_len = usize::from(u16::from_be_bytes([body[8], body[9]]));
            let video_len = usize::from(u16::from_be_bytes([body[10], body[11]]));
            let video2_len = usize::from(u16::from_be_bytes([body[12], body[13]]));
            let expected = 18 + audio_len + video_len + video2_len;
            if body.len() != expected {
                return Err(RfbError::Protocol(format!(
                    "media stream answer size mismatch ({} != {expected})",
                    body.len()
                )));
            }
            Ok(MediaReply::Answer {
                videos: if video2_len == 0 { 1 } else { 2 },
            })
        }
        3 => {
            if body.len() < 16 {
                return Err(RfbError::Protocol(
                    "media stream error reply truncated".to_string(),
                ));
            }
            Ok(MediaReply::Error {
                kind: u32::from_be_bytes([body[8], body[9], body[10], body[11]]),
                sub_code: u32::from_be_bytes([body[12], body[13], body[14], body[15]]),
            })
        }
        other => Ok(MediaReply::Other(other)),
    }
}

// ---------------------------------------------------------------------------
// Minimal Protobuf + bplist00 Offer Builder for 0x1c
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Proto(Vec<u8>);

impl Proto {
    fn varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.0.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn uint(&mut self, field: u64, value: u64) {
        self.varint(field << 3);
        self.varint(value);
    }

    fn bytes(&mut self, field: u64, value: &[u8]) {
        self.varint((field << 3) | 2);
        self.varint(value.len() as u64);
        self.0.extend_from_slice(value);
    }

    fn message(&mut self, field: u64, inner: Proto) {
        self.bytes(field, &inner.0);
    }
}

fn codec_entry((f1, f2, f3): (u64, u64, Option<u64>)) -> Proto {
    let mut entry = Proto::default();
    entry.uint(1, f1);
    entry.uint(2, f2);
    if let Some(f3) = f3 {
        entry.uint(3, f3);
    }
    entry
}

fn blob_tail(blob: &mut Proto, codecs: &[(u64, u64, Option<u64>)], cap_id: u64) {
    blob.bytes(6, NEGOTIATOR_VERSION.as_bytes());
    blob.uint(8, 0);
    for &entry in codecs {
        blob.message(9, codec_entry(entry));
    }
    blob.uint(13, cap_id);
    blob.uint(14, 2);
    blob.uint(16, 0);
}

fn audio_offer_blob(ssrc: u32) -> Vec<u8> {
    let mut blob = Proto::default();
    blob.uint(1, 1);
    blob.uint(2, 1);
    let mut stream = Proto::default();
    stream.uint(1, u64::from(ssrc));
    stream.uint(2, 0);
    stream.uint(3, 0);
    // Supported audio payload type bitmask (includes AAC-ELD PT 101).
    stream.uint(4, 24_191);
    stream.uint(5, 0);
    stream.uint(6, 0);
    blob.message(3, stream);
    blob_tail(&mut blob, CODEC_BITRATE_ENTRIES, AUDIO_CAP_ID);
    blob.0
}

fn video_codec_level(which: u64) -> Proto {
    let mut level = Proto::default();
    level.uint(1, 1);
    level.uint(2, which);
    level.uint(3, 50_115);
    level.uint(4, 0);
    level
}

fn video_codec(id: u64, levels: &[u64], features: &str, f4: u64) -> Proto {
    let mut codec = Proto::default();
    codec.uint(1, id);
    for &level in levels {
        codec.message(2, video_codec_level(level));
    }
    codec.bytes(3, features.as_bytes());
    codec.uint(4, f4);
    codec
}

fn video_offer_blob(
    ssrc: u32,
    width: u16,
    height: u16,
    codec: MediaCodec,
    tiles_per_frame: u8,
) -> Vec<u8> {
    let mut blob = Proto::default();
    blob.uint(1, 1);
    blob.uint(2, 1);
    let mut stream = Proto::default();
    stream.uint(1, u64::from(ssrc));
    stream.uint(2, 0);
    stream.message(
        3,
        video_codec(
            123,
            &[1, 2, 1, 2],
            "FLS;MS:-1;LF:-1;LTR;CABAC;POS:0;EOD:1;HTS:2;RR:3;AR:4/3,5/8;XR:4/3,5/8;",
            1,
        ),
    );
    if codec == MediaCodec::Hevc {
        stream.message(
            3,
            video_codec(
                100,
                &[1, 2],
                "FLS;LF:-1;POS:5;EOD:1;HTS:2;RR:3;POSE:4;AR:4/3,5/8;XR:4/3,5/8;",
                14,
            ),
        );
    }
    stream.uint(4, u64::from(width));
    stream.uint(5, u64::from(height));
    stream.uint(6, u64::from(tiles_per_frame.max(1)));
    stream.uint(7, 1);
    stream.uint(8, 63);
    stream.uint(9, 1);
    stream.uint(12, 1);
    blob.message(5, stream);

    let mut codecs = CODEC_BITRATE_ENTRIES.to_vec();
    let bitrate = codecs.remove(4);
    codecs.insert(0, bitrate);
    blob_tail(&mut blob, &codecs, VIDEO_CAP_ID);
    blob.0
}

enum PlistVal<'a> {
    Data(&'a [u8]),
    Int(u8),
    Str(&'a str),
}

fn bplist_dict(entries: &[(&str, PlistVal<'_>)]) -> Vec<u8> {
    fn marker(out: &mut Vec<u8>, kind: u8, count: usize) {
        if count < 15 {
            out.push(kind | count as u8);
        } else if count < 256 {
            out.extend_from_slice(&[kind | 0x0f, 0x10, count as u8]);
        } else {
            out.extend_from_slice(&[kind | 0x0f, 0x11]);
            out.extend_from_slice(&(count as u16).to_be_bytes());
        }
    }

    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::with_capacity(1 + entries.len() * 2);
    offsets.push(out.len());
    let n = entries.len();
    marker(&mut out, 0xd0, n);
    for i in 0..n {
        out.push((1 + i) as u8);
    }
    for i in 0..n {
        out.push((1 + n + i) as u8);
    }
    for (key, _) in entries {
        offsets.push(out.len());
        marker(&mut out, 0x50, key.len());
        out.extend_from_slice(key.as_bytes());
    }
    for (_, value) in entries {
        offsets.push(out.len());
        match value {
            PlistVal::Data(bytes) => {
                marker(&mut out, 0x40, bytes.len());
                out.extend_from_slice(bytes);
            }
            PlistVal::Int(v) => out.extend_from_slice(&[0x10, *v]),
            PlistVal::Str(s) => {
                marker(&mut out, 0x50, s.len());
                out.extend_from_slice(s.as_bytes());
            }
        }
    }
    let table = out.len();
    for offset in &offsets {
        out.extend_from_slice(&(*offset as u16).to_be_bytes());
    }
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 2, 1]);
    out.extend_from_slice(&(offsets.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&(table as u64).to_be_bytes());
    out
}

fn zlib_compress(blob: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = enc.write_all(blob);
    enc.finish().unwrap_or_default()
}

fn build_offer_plist(mode: u8, blob: &[u8], call_id: &str) -> Vec<u8> {
    let compressed = zlib_compress(blob);
    bplist_dict(&[
        (
            "avcMediaStreamOptionRemoteEndpointInfo",
            PlistVal::Data(REMOTE_ENDPOINT_INFO),
        ),
        ("avcMediaStreamNegotiatorMode", PlistVal::Int(mode)),
        (
            "avcMediaStreamNegotiatorMediaBlob",
            PlistVal::Data(&compressed),
        ),
        ("avcMediaStreamOptionCallID", PlistVal::Str(call_id)),
    ])
}

/// Cryptographic identities & SSRCs for one High Performance media session.
#[derive(Clone)]
pub struct MediaOfferState {
    pub session_uuid: [u8; 16],
    pub call_id: String,
    pub audio_keys: KeyPair,
    pub audio_ssrc: u32,
    pub video_keys: KeyPair,
    pub video_ssrc: u32,
    pub video2_keys: KeyPair,
    pub video2_ssrc: u32,
    pub codec: MediaCodec,
}

fn random_bytes<const N: usize>() -> Result<[u8; N], RfbError> {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf)
        .map_err(|e| RfbError::Crypto(format!("OS CSPRNG failed for media keys: {e}")))?;
    Ok(buf)
}

impl MediaOfferState {
    pub fn generate(codec: MediaCodec) -> Result<Self, RfbError> {
        let session_uuid = random_bytes::<16>()?;
        let call_uuid = random_bytes::<16>()?;
        let call_id = format_uuid(&call_uuid);
        let audio_keys = (random_bytes::<46>()?, random_bytes::<46>()?);
        let video_keys = (random_bytes::<46>()?, random_bytes::<46>()?);
        let video2_keys = (random_bytes::<46>()?, random_bytes::<46>()?);
        let audio_ssrc = u32::from_be_bytes(random_bytes::<4>()?) | 1;
        let video_ssrc = u32::from_be_bytes(random_bytes::<4>()?) | 1;
        let video2_ssrc = u32::from_be_bytes(random_bytes::<4>()?) | 1;
        Ok(Self {
            session_uuid,
            call_id,
            audio_keys,
            audio_ssrc,
            video_keys,
            video_ssrc,
            video2_keys,
            video2_ssrc,
            codec,
        })
    }

    /// Build the `0x1c` version-3 configuration message for a single virtual display of `(width, height)` backing pixels.
    pub fn build_config_message(&self, width: u16, height: u16) -> Vec<u8> {
        self.build_config_message_for_displays(&[(width, height)], 1)
    }

    /// Build the `0x1c` version-3 configuration message for 1 or 2 virtual displays and `tiles_per_frame`
    /// (`1` = whole-frame mode, `> 1` = multi-tile frame encoding).
    pub fn build_config_message_for_displays(
        &self,
        displays: &[(u16, u16)],
        tiles_per_frame: u8,
    ) -> Vec<u8> {
        let (w1, h1) = displays.first().copied().unwrap_or((1920, 1080));
        let even_w1 = (w1 & !1).max(64);
        let even_h1 = (h1 & !1).max(64);
        let tiles = tiles_per_frame.max(1);

        let audio_offer =
            build_offer_plist(MODE_AUDIO, &audio_offer_blob(self.audio_ssrc), &self.call_id);
        let video_offer = build_offer_plist(
            MODE_VIDEO,
            &video_offer_blob(self.video_ssrc, even_w1, even_h1, self.codec, tiles),
            &self.call_id,
        );
        let video2_offer = displays.get(1).map(|&(w2, h2)| {
            let even_w2 = (w2 & !1).max(64);
            let even_h2 = (h2 & !1).max(64);
            build_offer_plist(
                MODE_VIDEO,
                &video_offer_blob(self.video2_ssrc, even_w2, even_h2, self.codec, tiles),
                &self.call_id,
            )
        });

        let mut msg = vec![0u8; 0x80];
        msg[0] = MSG_MEDIA_STREAM_CONFIG;
        msg[4..6].copy_from_slice(&3u16.to_be_bytes());
        msg[6..10].copy_from_slice(&DEFAULT_MEDIA_FLAGS.to_be_bytes());
        msg[0x0a..0x0c].copy_from_slice(&(audio_offer.len() as u16).to_be_bytes());
        msg[0x0c..0x0e].copy_from_slice(&(video_offer.len() as u16).to_be_bytes());
        if let Some(ref v2) = video2_offer {
            msg[0x0e..0x10].copy_from_slice(&(v2.len() as u16).to_be_bytes());
        }
        msg[0x14..0x24].copy_from_slice(&self.session_uuid);
        msg[0x24..0x52].copy_from_slice(&self.audio_keys.0);
        msg[0x52..0x80].copy_from_slice(&self.audio_keys.1);
        msg.extend_from_slice(&audio_offer);
        msg.extend_from_slice(&self.video_keys.0);
        msg.extend_from_slice(&self.video_keys.1);
        msg.extend_from_slice(&video_offer);
        if let Some(ref v2) = video2_offer {
            msg.extend_from_slice(&self.video2_keys.0);
            msg.extend_from_slice(&self.video2_keys.1);
            msg.extend_from_slice(v2);
        }
        let body_len = (msg.len() - 4) as u16;
        msg[2..4].copy_from_slice(&body_len.to_be_bytes());
        msg
    }
}

fn format_uuid(b: &[u8; 16]) -> String {
    format!(
        "{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15]
    )
}

// ---------------------------------------------------------------------------
// RFC 3711 SRTP / SRTCP (AES-256-CM + HMAC-SHA1-80)
// ---------------------------------------------------------------------------

fn aes_ctr_xor(cipher: &Aes256, iv: u128, data: &mut [u8]) {
    use aes::cipher::generic_array::GenericArray;

    let mut ctr = iv;
    let (chunks8, remainder) = data.as_chunks_mut::<128>(); // 8 × 16-byte AES blocks in parallel
    for chunk8 in chunks8 {
        let mut blocks = [GenericArray::default(); 8];
        for b in &mut blocks {
            *b = ctr.to_be_bytes().into();
            ctr = ctr.wrapping_add(1);
        }
        cipher.encrypt_blocks(&mut blocks);
        for (dst16, ks) in chunk8.as_chunks_mut::<16>().0.iter_mut().zip(blocks.iter()) {
            let d = u128::from_ne_bytes(*dst16);
            let k = u128::from_ne_bytes(ks.as_slice().try_into().unwrap());
            *dst16 = (d ^ k).to_ne_bytes();
        }
    }
    for chunk in remainder.chunks_mut(16) {
        let mut block = ctr.to_be_bytes();
        ctr = ctr.wrapping_add(1);
        cipher.encrypt_block((&mut block).into());
        for (byte, k) in chunk.iter_mut().zip(block) {
            *byte ^= k;
        }
    }
}

struct SessionKeys {
    cipher: Aes256,
    /// Pre-hashed SHA-1 inner/outer HMAC pad states (saves 2 SHA-1 compressions per SRTP packet).
    hmac_inner: Sha1,
    hmac_outer: Sha1,
    salt: u128,
}

impl Drop for SessionKeys {
    fn drop(&mut self) {
        self.salt.zeroize();
    }
}

impl SessionKeys {
    fn derive(master: &MasterKey, base: u8) -> Self {
        let mut master_key = [0u8; 32];
        master_key.copy_from_slice(&master[..32]);
        let master_cipher = Aes256::new(&master_key.into());
        master_key.zeroize();

        let mut master_salt = [0u8; 16];
        master_salt[2..].copy_from_slice(&master[32..46]);
        let x = u128::from_be_bytes(master_salt);
        master_salt.zeroize();

        let derive_label = |label: u8, dst: &mut [u8]| {
            dst.fill(0);
            aes_ctr_xor(
                &master_cipher,
                (x ^ (u128::from(label) << 48)) << 16,
                dst,
            );
        };

        let mut key = [0u8; 32];
        derive_label(base, &mut key);
        let mut auth = [0u8; 20];
        derive_label(base + 1, &mut auth);
        let mut salt = [0u8; 16];
        derive_label(base + 2, &mut salt[2..]);

        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for i in 0..20 {
            ipad[i] ^= auth[i];
            opad[i] ^= auth[i];
        }
        let mut hmac_inner = Sha1::new();
        hmac_inner.update(ipad);
        let mut hmac_outer = Sha1::new();
        hmac_outer.update(opad);

        let cipher = Aes256::new(&key.into());
        let salt_word = u128::from_be_bytes(salt);
        key.zeroize();
        auth.zeroize();
        salt.zeroize();
        ipad.zeroize();
        opad.zeroize();

        Self {
            cipher,
            hmac_inner,
            hmac_outer,
            salt: salt_word,
        }
    }

    fn iv(&self, ssrc: u32, index: u64) -> u128 {
        (self.salt << 16) ^ (u128::from(ssrc) << 64) ^ (u128::from(index) << 16)
    }

    fn tag(&self, parts: &[&[u8]]) -> [u8; AUTH_TAG_LEN] {
        let mut inner = self.hmac_inner.clone();
        for p in parts {
            inner.update(p);
        }
        let inner_hash = inner.finalize();

        let mut outer = self.hmac_outer.clone();
        outer.update(inner_hash);
        let full = outer.finalize();
        let mut tag = [0u8; AUTH_TAG_LEN];
        tag.copy_from_slice(&full[..AUTH_TAG_LEN]);
        tag
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtpError {
    NotRtp,
    Rtcp,
    Forged,
    Stale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpHeader {
    pub payload_type: u8,
    pub marker: bool,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
    pub refresh: bool,
    pub payload: (usize, usize),
}

fn parse_rtp_header(data: &[u8]) -> Result<RtpHeader, SrtpError> {
    if data.len() < 12 || (data[0] >> 6) != 2 {
        return Err(SrtpError::NotRtp);
    }
    if (200..=207).contains(&data[1]) {
        return Err(SrtpError::Rtcp);
    }
    let cc = usize::from(data[0] & 0x0f);
    let mut at = 12 + 4 * cc;
    let mut refresh = false;
    if (data[0] & 0x10) != 0 {
        if data.len() < at + 4 {
            return Err(SrtpError::NotRtp);
        }
        let profile = u16::from_be_bytes([data[at], data[at + 1]]);
        refresh =
            (profile & !EXTENSION_VARIES) == EXTENSION_PROFILE && (profile & EXTENSION_REFRESH) != 0;
        let words = usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
        at += 4 + 4 * words;
    }
    if data.len() < at + AUTH_TAG_LEN {
        return Err(SrtpError::NotRtp);
    }
    let payload_end = data.len() - AUTH_TAG_LEN;
    Ok(RtpHeader {
        payload_type: data[1] & 0x7f,
        marker: (data[1] & 0x80) != 0,
        sequence: u16::from_be_bytes([data[2], data[3]]),
        timestamp: u32::from_be_bytes([data[4], data[5], data[6], data[7]]),
        ssrc: u32::from_be_bytes([data[8], data[9], data[10], data[11]]),
        refresh,
        payload: (at, payload_end),
    })
}

/// Per-SSRC RFC 3711 64-packet sliding replay window state.
#[derive(Debug, Clone, Copy)]
struct ReplayWindow {
    ssrc: u32,
    highest_seq: u16,
    roc: u32,
    /// Bit 0 = `highest_index`, bit `k` = `highest_index - k` (`1 <= k < 64`).
    mask: u64,
}

impl ReplayWindow {
    #[inline]
    fn highest_index(&self) -> u64 {
        (u64::from(self.roc) << 16) | u64::from(self.highest_seq)
    }
}

/// RFC 3711 SRTP receiver (AES-256-CM + HMAC-SHA1-80, 64-packet sliding replay window).
pub struct SrtpReceiver {
    keys: SessionKeys,
    windows: Vec<ReplayWindow>,
}

impl SrtpReceiver {
    pub fn new(master: &MasterKey) -> Self {
        Self {
            keys: SessionKeys::derive(master, 0),
            windows: Vec::with_capacity(4),
        }
    }

    fn guess_roc(&self, ssrc: u32, seq: u16) -> u32 {
        let Some(w) = self.windows.iter().find(|w| w.ssrc == ssrc) else {
            return 0;
        };
        // RFC 3711 Appendix A ROC estimation for out-of-order packets around 16-bit wraparound.
        if w.highest_seq < 0x8000 {
            if seq.wrapping_sub(w.highest_seq) > 0x8000 && seq > w.highest_seq {
                w.roc.wrapping_sub(1)
            } else {
                w.roc
            }
        } else if w.highest_seq.wrapping_sub(seq) > 0x8000 && seq < w.highest_seq {
            w.roc.wrapping_add(1)
        } else {
            w.roc
        }
    }

    pub fn unprotect(&mut self, data: &mut [u8]) -> Result<RtpHeader, SrtpError> {
        let header = parse_rtp_header(data)?;
        let roc = self.guess_roc(header.ssrc, header.sequence);
        let index = (u64::from(roc) << 16) | u64::from(header.sequence);

        // Pre-check replay window before doing SHA-1 / AES work on stale/duplicate packets.
        if let Some(w) = self.windows.iter().find(|w| w.ssrc == header.ssrc) {
            let hi = w.highest_index();
            if index <= hi {
                let delta = hi - index;
                if delta >= 64 || ((w.mask >> delta) & 1) != 0 {
                    return Err(SrtpError::Stale);
                }
            }
        }

        let end = header.payload.1;
        let expected_tag = self.keys.tag(&[&data[..end], &roc.to_be_bytes()]);
        if !ct_eq(&expected_tag, &data[end..]) {
            return Err(SrtpError::Forged);
        }

        let iv = self.keys.iv(header.ssrc, index);
        aes_ctr_xor(&self.keys.cipher, iv, &mut data[header.payload.0..end]);

        // Advance or mark the 64-packet sliding replay window only AFTER authentication succeeds.
        if let Some(w) = self.windows.iter_mut().find(|w| w.ssrc == header.ssrc) {
            let hi = w.highest_index();
            if index > hi {
                let delta = index - hi;
                w.mask = if delta >= 64 {
                    1
                } else {
                    (w.mask << delta) | 1
                };
                w.highest_seq = header.sequence;
                w.roc = roc;
            } else {
                let delta = hi - index;
                if delta < 64 {
                    w.mask |= 1u64 << delta;
                }
            }
        } else {
            if self.windows.len() >= 4 {
                self.windows.remove(0);
            }
            self.windows.push(ReplayWindow {
                ssrc: header.ssrc,
                highest_seq: header.sequence,
                roc,
                mask: 1,
            });
        }
        Ok(header)
    }
}

/// RFC 3711 SRTP sender (AES-256-CM + HMAC-SHA1-80), used by loopback harnesses & benchmarks.
pub struct SrtpSender {
    keys: SessionKeys,
}

impl SrtpSender {
    pub fn new(master: &MasterKey) -> Self {
        Self {
            keys: SessionKeys::derive(master, 0),
        }
    }

    /// Protect an RTP packet `(12-byte header + payload)` at `(ssrc, sequence, roc)` in place
    /// and append the 10-byte HMAC-SHA1-80 authentication tag.
    #[allow(clippy::too_many_arguments)]
    pub fn protect(
        &self,
        payload_type: u8,
        marker: bool,
        sequence: u16,
        timestamp: u32,
        ssrc: u32,
        roc: u32,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut pkt = Vec::with_capacity(12 + payload.len() + AUTH_TAG_LEN);
        pkt.push(0x80);
        pkt.push((payload_type & 0x7f) | if marker { 0x80 } else { 0 });
        pkt.extend_from_slice(&sequence.to_be_bytes());
        pkt.extend_from_slice(&timestamp.to_be_bytes());
        pkt.extend_from_slice(&ssrc.to_be_bytes());
        let start = pkt.len();
        pkt.extend_from_slice(payload);
        let index = (u64::from(roc) << 16) | u64::from(sequence);
        let iv = self.keys.iv(ssrc, index);
        aes_ctr_xor(&self.keys.cipher, iv, &mut pkt[start..]);
        let tag = self.keys.tag(&[&pkt, &roc.to_be_bytes()]);
        pkt.extend_from_slice(&tag);
        pkt
    }
}

/// RFC 3711 SRTCP sender (AES-256-CM + HMAC-SHA1-80).
pub struct SrtcpSender {
    keys: SessionKeys,
    index: u32,
}

impl SrtcpSender {
    pub fn new(master: &MasterKey) -> Self {
        Self {
            keys: SessionKeys::derive(master, 3),
            index: 0,
        }
    }

    pub fn protect(&mut self, report: &[u8]) -> Vec<u8> {
        if report.len() < 8 {
            return Vec::new();
        }
        let ssrc = u32::from_be_bytes([report[4], report[5], report[6], report[7]]);
        let mut out = report.to_vec();
        let iv = self.keys.iv(ssrc, u64::from(self.index));
        aes_ctr_xor(&self.keys.cipher, iv, &mut out[8..]);
        out.extend_from_slice(&(0x8000_0000 | self.index).to_be_bytes());
        let tag = self.keys.tag(&[&out]);
        out.extend_from_slice(&tag);
        self.index = (self.index + 1) & 0x7fff_ffff;
        out
    }
}

/// RFC 3711 SRTCP receiver verifying server keepalive reports.
pub struct SrtcpReceiver {
    keys: SessionKeys,
    last: HashMap<u32, u32>,
}

impl SrtcpReceiver {
    pub fn new(master: &MasterKey) -> Self {
        Self {
            keys: SessionKeys::derive(master, 3),
            last: HashMap::new(),
        }
    }

    pub fn authenticate(&mut self, data: &[u8]) -> Result<(), SrtpError> {
        if data.len() < 8 + 4 + AUTH_TAG_LEN || (data[0] >> 6) != 2 {
            return Err(SrtpError::NotRtp);
        }
        let end = data.len() - AUTH_TAG_LEN;
        let expected = self.keys.tag(&[&data[..end]]);
        if !ct_eq(&expected, &data[end..]) {
            return Err(SrtpError::Forged);
        }
        let ssrc = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
        let idx =
            u32::from_be_bytes([data[end - 4], data[end - 3], data[end - 2], data[end - 1]])
                & 0x7fff_ffff;
        if self.last.get(&ssrc).is_some_and(|&prev| idx <= prev) {
            return Err(SrtpError::Stale);
        }
        if !self.last.contains_key(&ssrc) && self.last.len() >= 16 {
            self.last.clear();
        }
        self.last.insert(ssrc, idx);
        Ok(())
    }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// RTCP Feedback Packets
// ---------------------------------------------------------------------------

pub fn rtcp_receiver_report(ssrc: u32) -> [u8; 8] {
    let mut r = [0x80, RTCP_RECEIVER_REPORT, 0, 1, 0, 0, 0, 0];
    r[4..8].copy_from_slice(&ssrc.to_be_bytes());
    r
}

pub fn rtcp_reference_ack(ssrc: u32, picture: u32) -> [u8; 16] {
    let mut r = [0x80, 204, 0, 3, 0, 0, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0];
    r[4..8].copy_from_slice(&ssrc.to_be_bytes());
    r[12..16].copy_from_slice(&picture.to_be_bytes());
    r
}

pub fn rtcp_refresh(ssrc: u32, media_ssrc: u32, width: u16, height: u16) -> [u8; 16] {
    let mut r = [0x82, 206, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    r[4..8].copy_from_slice(&ssrc.to_be_bytes());
    r[8..12].copy_from_slice(&media_ssrc.to_be_bytes());
    r[12..14].copy_from_slice(&width.to_be_bytes());
    r[14..16].copy_from_slice(&height.to_be_bytes());
    r
}

pub fn rtcp_pli(ssrc: u32, media_ssrc: u32) -> [u8; 12] {
    let mut r = [0x81, 206, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0];
    r[4..8].copy_from_slice(&ssrc.to_be_bytes());
    r[8..12].copy_from_slice(&media_ssrc.to_be_bytes());
    r
}

/// 50 ms one-way relative delay estimator producing `RCTL` feedback reports.
pub struct RateFeedback {
    epoch: Instant,
    ssrc: u32,
    last: Option<(u32, Instant)>,
    received: u32,
    first: Option<(u32, Instant)>,
    previous_ts: u32,
    ticks: u64,
    short: f64,
    long: f64,
    owrd: f64,
}

impl RateFeedback {
    pub fn new(epoch: Instant) -> Self {
        Self {
            epoch,
            ssrc: 0,
            last: None,
            received: 0,
            first: None,
            previous_ts: 0,
            ticks: 0,
            short: 0.0,
            long: 0.0,
            owrd: 0.0,
        }
    }

    pub fn received(&mut self, ssrc: u32, timestamp: u32, at: Instant) {
        if ssrc != self.ssrc {
            *self = Self::new(self.epoch);
            self.ssrc = ssrc;
        }
        self.last = Some((timestamp, at));
        self.received = self.received.wrapping_add(1);
        self.sample_delay(timestamp, at);
    }

    fn sample_delay(&mut self, timestamp: u32, at: Instant) {
        let Some((_, since)) = self.first else {
            self.first = Some((timestamp, at));
            self.previous_ts = timestamp;
            self.ticks = 0;
            self.short = 0.0;
            self.long = 0.0;
            self.owrd = 0.0;
            return;
        };
        let step = timestamp.wrapping_sub(self.previous_ts) as i32;
        if step <= 0 {
            return;
        }
        self.previous_ts = timestamp;
        self.ticks += step as u64;
        let lag = at.saturating_duration_since(since).as_secs_f64()
            - (self.ticks as f64) / VIDEO_CLOCK_HZ;
        if (lag - self.short) > SPURIOUS_LAG_SECS || (self.long - lag) > SPURIOUS_LAG_SECS {
            self.first = Some((timestamp, at));
            self.previous_ts = timestamp;
            self.ticks = 0;
            self.short = 0.0;
            self.long = 0.0;
            self.owrd = 0.0;
            return;
        }
        self.long = 0.9999 * self.long + 0.0001 * lag;
        self.short = 0.9 * self.short + 0.1 * lag;
        self.owrd = self.short - self.long;
        if self.owrd < 0.0 {
            self.long = self.short;
            self.owrd = 0.0;
        }
    }

    pub fn report(&self, ssrc: u32, now: Instant) -> Option<[u8; 32]> {
        let (timestamp, at) = self.last?;
        let elapsed_ms = now.saturating_duration_since(at).as_millis().min(0xffff) as u16;
        let clock =
            (now.saturating_duration_since(self.epoch).as_secs_f64() * 1024.0) as u64 as u16;
        let delay = (self.owrd * 8192.0).min(f64::from(u16::MAX)) as u16;
        let mut r = [0u8; 32];
        r[..4].copy_from_slice(&[0x80, 204, 0, 7]);
        r[4..8].copy_from_slice(&ssrc.to_be_bytes());
        r[8..12].copy_from_slice(b"RCTL");
        r[12..16].copy_from_slice(&[0x85, 0, 0, 4]);
        r[16..18].copy_from_slice(&((timestamp >> 8) as u16).to_be_bytes());
        r[22..24].copy_from_slice(&elapsed_ms.to_be_bytes());
        r[24..26].copy_from_slice(&clock.to_be_bytes());
        r[26..28].copy_from_slice(&delay.to_be_bytes());
        r[28..30].copy_from_slice(&((self.received & 0xfff) as u16).to_be_bytes());
        r[30..32].copy_from_slice(&REPORTED_BANDWIDTH_KBPS.to_be_bytes());
        Some(r)
    }
}

// ---------------------------------------------------------------------------
// Whole-Frame HEVC (RFC 7798) & H.264 (RFC 6184) RTP Depacketizer
// ---------------------------------------------------------------------------

#[inline]
fn hevc_nal_type(first_byte: u8) -> u8 {
    (first_byte >> 1) & 0x3f
}

/// Extract SPS/PPS NAL units from Apple's H.264 NAL type 18 (`avc1` / `avcC` sample description).
fn extract_h264_avcc_parameter_sets(description: &[u8]) -> Option<Vec<Vec<u8>>> {
    let pos = description.windows(4).position(|w| w == b"avcC")?;
    let rec = description.get(pos + 4..)?;
    let mut sets = Vec::new();
    let mut at = 5usize;
    for mask in [0x1fu8, 0xffu8] {
        let count = (*rec.get(at)? & mask) as usize;
        at += 1;
        for _ in 0..count {
            let len = usize::from(u16::from_be_bytes([*rec.get(at)?, *rec.get(at + 1)?]));
            let set = rec.get(at + 2..at + 2 + len)?;
            if set.is_empty() {
                return None;
            }
            sets.push(set.to_vec());
            at += 2 + len;
        }
    }
    (!sets.is_empty()).then_some(sets)
}

#[derive(Debug, PartialEq, Eq)]
pub enum DepacketizeOutcome {
    Pending,
    Unit {
        nalus: Vec<Vec<u8>>,
        is_keyframe: bool,
        timestamp: u32,
        ack_picture: Option<u32>,
    },
    Lost,
}

/// Maximum number of ahead-of-order RTP packets buffered before declaring packet loss.
const MAX_REORDER_PKTS: usize = 16;

/// Whole-frame and multi-tile RTP video depacketizer supporting RFC 7798 HEVC and RFC 6184 H.264.
///
/// Includes a zero-latency in-order fast path and a small reorder buffer (up to 16 packets) so
/// minor Wi-Fi/VPN UDP packet reordering does not drop frames or trigger 500 ms PLI stalls.
///
/// When `tiles_per_frame > 1`, reassembles multiple tile sub-access-units sharing the same RTP
/// timestamp (deduplicating repeated parameter sets across tiles) and emits one unified access unit
/// when all expected tiles arrive or when the next frame timestamp begins.
pub struct VideoDepacketizer {
    codec: MediaCodec,
    tiles_per_frame: u8,
    completed_tiles: u8,
    ssrc: Option<u32>,
    next_seq: Option<u16>,
    cur_ts: Option<u32>,
    unit: Vec<Vec<u8>>,
    fragment: Option<Vec<u8>>,
    reorder_buf: Vec<(RtpHeader, Vec<u8>)>,
    damaged: bool,
    refresh: bool,
    synced: bool,
    resumable: bool,
}

impl VideoDepacketizer {
    pub fn new(codec: MediaCodec) -> Self {
        Self::with_tiles(codec, 1)
    }

    pub fn with_tiles(codec: MediaCodec, tiles_per_frame: u8) -> Self {
        Self {
            codec,
            tiles_per_frame: tiles_per_frame.max(1),
            completed_tiles: 0,
            ssrc: None,
            next_seq: None,
            cur_ts: None,
            unit: Vec::new(),
            fragment: None,
            reorder_buf: Vec::new(),
            damaged: false,
            refresh: false,
            synced: false,
            resumable: false,
        }
    }

    pub fn tiles_per_frame(&self) -> u8 {
        self.tiles_per_frame
    }

    /// Dynamic codec detection from RTP payload type (`100` = HEVC, `123` = H.264).
    pub fn codec(&self) -> MediaCodec {
        self.codec
    }

    pub fn set_codec(&mut self, codec: MediaCodec) {
        if self.codec != codec {
            self.codec = codec;
            self.completed_tiles = 0;
            self.ssrc = None;
            self.next_seq = None;
            self.cur_ts = None;
            self.unit.clear();
            self.fragment = None;
            self.reorder_buf.clear();
            self.damaged = false;
            self.refresh = false;
            self.synced = false;
            self.resumable = false;
        }
    }

    pub fn resumes_at_refresh(&self) -> bool {
        self.resumable && self.codec == MediaCodec::Hevc
    }

    fn reset_stream(&mut self, ssrc: u32) {
        self.ssrc = Some(ssrc);
        self.next_seq = None;
        self.cur_ts = None;
        self.completed_tiles = 0;
        self.unit.clear();
        self.fragment = None;
        self.reorder_buf.clear();
        self.damaged = false;
        self.refresh = false;
        self.synced = false;
        self.resumable = false;
    }

    fn finalize_unit(&mut self, timestamp: u32) -> DepacketizeOutcome {
        let nalus = std::mem::take(&mut self.unit);
        let damaged = self.damaged || self.fragment.take().is_some();
        let is_refresh = std::mem::take(&mut self.refresh);
        self.cur_ts = None;
        self.completed_tiles = 0;
        self.damaged = false;

        if !damaged && !nalus.is_empty() {
            let is_keyframe = nalus.iter().any(|n| self.codec.is_irap_or_idr(n));
            if is_keyframe || (is_refresh && self.resumable) {
                self.synced = true;
                self.resumable = false;
            }
            if self.synced {
                let ack_picture = (self.codec == MediaCodec::Hevc).then_some(timestamp);
                return DepacketizeOutcome::Unit {
                    nalus,
                    is_keyframe,
                    timestamp,
                    ack_picture,
                };
            }
        }
        DepacketizeOutcome::Lost
    }

    fn push_nal(&mut self, nal: Vec<u8>) {
        // In multi-tile mode, deduplicate identical parameter sets repeated per tile.
        if self.tiles_per_frame > 1
            && self.codec.is_parameter_set(&nal)
            && self.unit.iter().any(|existing| existing == &nal)
        {
            return;
        }
        self.unit.push(nal);
    }

    pub fn push(&mut self, header: &RtpHeader, payload: &[u8]) -> DepacketizeOutcome {
        if self.ssrc != Some(header.ssrc) {
            self.reset_stream(header.ssrc);
        }

        if let Some(expected) = self.next_seq {
            let diff = header.sequence.wrapping_sub(expected);
            if diff >= 0x8000 {
                // Late duplicate behind `expected`.
                return DepacketizeOutcome::Pending;
            }
            if diff > 0 {
                let same_ts = self.cur_ts.is_none_or(|ts| ts == header.timestamp);
                if same_ts
                    && usize::from(diff) <= MAX_REORDER_PKTS
                    && self.reorder_buf.len() < MAX_REORDER_PKTS
                {
                    if !self
                        .reorder_buf
                        .iter()
                        .any(|(h, _)| h.sequence == header.sequence)
                    {
                        self.reorder_buf.push((*header, payload.to_vec()));
                    }
                    return DepacketizeOutcome::Pending;
                }
                // Gap too large, new timestamp arrived while missing a packet, or reorder buffer full:
                // declare loss and skip ahead to the earliest available sequence number.
                return self.flush_after_gap(header, payload);
            }
        }

        // In-order fast path (zero allocation when `reorder_buf` is empty).
        let mut last_outcome = self.process_in_order(header, payload, false);
        while !self.reorder_buf.is_empty() {
            let Some(exp) = self.next_seq else { break };
            let Some(pos) = self.reorder_buf.iter().position(|(h, _)| h.sequence == exp) else {
                break;
            };
            let (buffered_hdr, buffered_payload) = self.reorder_buf.swap_remove(pos);
            let out = self.process_in_order(&buffered_hdr, &buffered_payload, false);
            if !matches!(out, DepacketizeOutcome::Pending) {
                last_outcome = out;
            }
        }
        last_outcome
    }

    fn flush_after_gap(&mut self, header: &RtpHeader, payload: &[u8]) -> DepacketizeOutcome {
        let mut pending = std::mem::take(&mut self.reorder_buf);
        if !pending.iter().any(|(h, _)| h.sequence == header.sequence) {
            pending.push((*header, payload.to_vec()));
        }
        let base = self.next_seq.unwrap_or(header.sequence);
        pending.sort_by_key(|(h, _)| h.sequence.wrapping_sub(base));

        self.unit.clear();
        self.fragment = None;
        self.completed_tiles = 0;
        self.damaged = true;
        self.resumable |= self.synced && self.codec == MediaCodec::Hevc;
        self.synced = false;

        let mut last_outcome = DepacketizeOutcome::Lost;
        let mut iter = pending.into_iter();
        if let Some((first_hdr, first_payload)) = iter.next() {
            let out = self.process_in_order(&first_hdr, &first_payload, true);
            if !matches!(out, DepacketizeOutcome::Pending) {
                last_outcome = out;
            }
            for (next_hdr, next_payload) in iter {
                if let Some(exp) = self.next_seq {
                    let d = next_hdr.sequence.wrapping_sub(exp);
                    if d == 0 {
                        let out = self.process_in_order(&next_hdr, &next_payload, false);
                        if !matches!(out, DepacketizeOutcome::Pending) {
                            last_outcome = out;
                        }
                    } else if d < 0x8000 && self.reorder_buf.len() < MAX_REORDER_PKTS {
                        self.reorder_buf.push((next_hdr, next_payload));
                    }
                }
            }
        }
        last_outcome
    }

    fn process_in_order(
        &mut self,
        header: &RtpHeader,
        payload: &[u8],
        lost: bool,
    ) -> DepacketizeOutcome {
        self.next_seq = Some(header.sequence.wrapping_add(1));

        let mut flushed_prev: Option<DepacketizeOutcome> = None;
        if let Some(prev_ts) = self.cur_ts
            && prev_ts != header.timestamp
        {
            if self.tiles_per_frame > 1 && self.completed_tiles > 0 && !self.damaged {
                // Previous timestamp had >= 1 complete tile (e.g. server placed all tiles under
                // one RTP marker); emit the buffered frame before processing the new timestamp.
                flushed_prev = Some(self.finalize_unit(prev_ts));
            } else {
                // New timestamp started without previous marker -> discard incomplete frame.
                self.unit.clear();
                self.fragment = None;
                self.completed_tiles = 0;
                self.damaged = false;
                self.refresh = false;
            }
        }
        if self.cur_ts != Some(header.timestamp) {
            self.cur_ts = Some(header.timestamp);
            self.completed_tiles = 0;
            self.damaged = false;
            self.refresh = header.refresh;
        } else {
            self.refresh |= header.refresh;
        }

        if !self.damaged {
            match self.codec {
                MediaCodec::Hevc => self.push_hevc(payload),
                MediaCodec::H264 => self.push_h264(payload),
            }
        }

        if header.marker {
            if self.fragment.is_some() {
                self.damaged = true;
            }
            self.completed_tiles = self.completed_tiles.saturating_add(1);
            if self.completed_tiles >= self.tiles_per_frame {
                return self.finalize_unit(header.timestamp);
            }
            // Still waiting for remaining tiles of this timestamp.
            if let Some(prev) = flushed_prev {
                return prev;
            }
            return DepacketizeOutcome::Pending;
        }

        if let Some(prev) = flushed_prev {
            return prev;
        }

        if lost {
            DepacketizeOutcome::Lost
        } else {
            DepacketizeOutcome::Pending
        }
    }

    fn push_hevc(&mut self, payload: &[u8]) {
        if payload.len() < 2 {
            self.damaged = true;
            return;
        }
        let kind = hevc_nal_type(payload[0]);
        match kind {
            HEVC_NAL_AP => {
                let mut rest = &payload[2..];
                while rest.len() >= 2 {
                    let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                    if size < 2 || rest.len() < 2 + size {
                        self.damaged = true;
                        return;
                    }
                    self.push_nal(rest[2..2 + size].to_vec());
                    rest = &rest[2 + size..];
                }
            }
            HEVC_NAL_FU => {
                if payload.len() < 3 {
                    self.damaged = true;
                    return;
                }
                let fu = payload[2];
                let start = (fu & 0x80) != 0;
                let end = (fu & 0x40) != 0;
                let inner_kind = fu & 0x3f;
                let body = &payload[3..];
                if start {
                    let mut nal = Vec::with_capacity(2 + body.len());
                    nal.push((payload[0] & 0x81) | (inner_kind << 1));
                    nal.push(payload[1]);
                    nal.extend_from_slice(body);
                    self.fragment = Some(nal);
                } else if let Some(nal) = self.fragment.as_mut() {
                    nal.extend_from_slice(body);
                } else {
                    self.damaged = true;
                    return;
                }
                if end && let Some(nal) = self.fragment.take() {
                    self.push_nal(nal);
                }
            }
            _ => {
                self.push_nal(payload.to_vec());
            }
        }
    }

    fn push_h264(&mut self, payload: &[u8]) {
        if payload.is_empty() {
            self.damaged = true;
            return;
        }
        let kind = payload[0] & 0x1f;
        match kind {
            H264_STAP_A => {
                let mut rest = &payload[1..];
                while rest.len() >= 2 {
                    let size = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
                    if size == 0 || rest.len() < 2 + size {
                        self.damaged = true;
                        return;
                    }
                    self.push_h264_single(&rest[2..2 + size]);
                    rest = &rest[2 + size..];
                }
            }
            H264_FU_A => {
                if payload.len() < 2 {
                    self.damaged = true;
                    return;
                }
                let fu = payload[1];
                let start = (fu & 0x80) != 0;
                let end = (fu & 0x40) != 0;
                let inner_kind = fu & 0x1f;
                let body = &payload[2..];
                if start {
                    let mut nal = Vec::with_capacity(1 + body.len());
                    nal.push((payload[0] & 0xe0) | inner_kind);
                    nal.extend_from_slice(body);
                    self.fragment = Some(nal);
                } else if let Some(nal) = self.fragment.as_mut() {
                    nal.extend_from_slice(body);
                } else {
                    self.damaged = true;
                    return;
                }
                if end && let Some(nal) = self.fragment.take() {
                    self.push_h264_single(&nal);
                }
            }
            _ => self.push_h264_single(payload),
        }
    }

    fn push_h264_single(&mut self, nal: &[u8]) {
        if nal.is_empty() {
            return;
        }
        if (nal[0] & 0x1f) == H264_DESCRIPTION {
            if let Some(sets) = extract_h264_avcc_parameter_sets(nal) {
                for set in sets {
                    self.push_nal(set);
                }
            }
        } else {
            self.push_nal(nal.to_vec());
        }
    }
}

// ---------------------------------------------------------------------------
// Async Tokio UDP Media Runner
// ---------------------------------------------------------------------------

/// Handle to a running High Performance UDP SRTP/SRTCP media stream.
pub struct MediaStreamHandle {
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
    video_port: u16,
    video1_hdr: bool,
    video2_port: Option<u16>,
    video2_hdr: bool,
    audio_port: u16,
    width: u16,
    height: u16,
}

impl MediaStreamHandle {
    #[allow(clippy::too_many_arguments)]
    pub fn matches(
        &self,
        video_port: u16,
        video1_hdr: bool,
        video2_port: Option<u16>,
        video2_hdr: bool,
        audio_port: u16,
        width: u16,
        height: u16,
    ) -> bool {
        self.video_port == video_port
            && self.video1_hdr == video1_hdr
            && self.video2_port == video2_port
            && self.video2_hdr == video2_hdr
            && self.audio_port == audio_port
            && self.width == width
            && self.height == height
            && !self.task.is_finished()
    }

    /// Abort the UDP receiver task and wait for its sockets to be fully closed by the OS
    /// so the same local UDP ports can be re-bound immediately without `AddrInUse`.
    pub async fn stop(self) {
        self.stop.store(true, Ordering::Release);
        self.task.abort();
        let _ = self.task.await;
    }
}

/// Parameters for spawning a High Performance SRTP/SRTCP UDP receiver.
pub struct MediaStreamParams {
    /// Full remote socket address from the TCP session (preserves IPv6 `scope_id`).
    pub peer_addr: SocketAddr,
    pub video_port: u16,
    pub video1_hdr: bool,
    pub video2_port: Option<u16>,
    pub video2_dims: Option<(u16, u16)>,
    pub video2_hdr: bool,
    pub audio_port: u16,
    pub width: u16,
    pub height: u16,
    pub tiles_per_frame: u8,
    pub offer: MediaOfferState,
    pub event_tx: mpsc::UnboundedSender<RfbEvent>,
    pub on_fallback: Arc<AtomicBool>,
    pub frames_counter: Arc<std::sync::atomic::AtomicU32>,
}

async fn bind_media_socket(
    peer_addr: SocketAddr,
    preferred_port: u16,
) -> Result<UdpSocket, std::io::Error> {
    let make_bind = |port: u16| match peer_addr {
        SocketAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port),
        SocketAddr::V6(v6) => SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::UNSPECIFIED,
            port,
            0,
            v6.scope_id(),
        )),
    };
    match UdpSocket::bind(make_bind(preferred_port)).await {
        Ok(sock) => Ok(sock),
        Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {
            debug!(
                preferred_port,
                "UDP port already in use locally; binding ephemeral port"
            );
            UdpSocket::bind(make_bind(0)).await
        }
        Err(err) => Err(err),
    }
}

struct VideoLegState {
    display_index: u8,
    width: u16,
    height: u16,
    is_hdr: bool,
    client_ssrc: u32,
    srtp: SrtpReceiver,
    srtcp_tx: SrtcpSender,
    srtcp_rx: SrtcpReceiver,
    depkt: VideoDepacketizer,
    rate_fb: RateFeedback,
    media_ssrc: Option<u32>,
    got_first_video: bool,
    last_recovery_sent: Instant,
    need_recovery: bool,
    raw_pkts: u64,
    forged_pkts: u64,
}

impl VideoLegState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        display_index: u8,
        width: u16,
        height: u16,
        is_hdr: bool,
        client_ssrc: u32,
        keys: &KeyPair,
        codec: MediaCodec,
        tiles_per_frame: u8,
        started_at: Instant,
    ) -> Self {
        Self {
            display_index,
            width,
            height,
            is_hdr,
            client_ssrc,
            srtp: SrtpReceiver::new(&keys.1),
            srtcp_tx: SrtcpSender::new(&keys.0),
            srtcp_rx: SrtcpReceiver::new(&keys.1),
            depkt: VideoDepacketizer::with_tiles(codec, tiles_per_frame),
            rate_fb: RateFeedback::new(started_at),
            media_ssrc: None,
            got_first_video: false,
            last_recovery_sent: started_at - Duration::from_secs(2),
            need_recovery: false,
            raw_pkts: 0,
            forged_pkts: 0,
        }
    }

    async fn handle_packet(
        &mut self,
        sock: &UdpSocket,
        pkt: &mut [u8],
        event_tx: &mpsc::UnboundedSender<RfbEvent>,
        frames_counter: &Arc<std::sync::atomic::AtomicU32>,
        video_streams: u8,
    ) {
        self.raw_pkts += 1;
        match self.srtp.unprotect(pkt) {
            Ok(hdr) => {
                if self.raw_pkts <= 3 {
                    debug!(
                        display_index = self.display_index,
                        raw_pkts = self.raw_pkts,
                        pt = hdr.payload_type,
                        seq = hdr.sequence,
                        ts = hdr.timestamp,
                        marker = hdr.marker,
                        len = hdr.payload.1 - hdr.payload.0,
                        "First decrypted HP SRTP video RTP packet"
                    );
                }
                let now = Instant::now();
                self.media_ssrc = Some(hdr.ssrc);
                self.rate_fb.received(hdr.ssrc, hdr.timestamp, now);
                let pkt_codec = match hdr.payload_type {
                    123 => MediaCodec::H264,
                    100 => MediaCodec::Hevc,
                    _ => self.depkt.codec(),
                };
                if pkt_codec != self.depkt.codec() {
                    info!(
                        display_index = self.display_index,
                        from = self.depkt.codec().label(),
                        to = pkt_codec.label(),
                        pt = hdr.payload_type,
                        "Switching video depacketizer to server-selected RTP payload type"
                    );
                    self.depkt.set_codec(pkt_codec);
                    if self.display_index == 0 {
                        let _ = event_tx.send(RfbEvent::MediaStreamActive {
                            codec: pkt_codec,
                            hdr: self.is_hdr,
                            video_streams,
                        });
                    }
                }
                let payload = &pkt[hdr.payload.0..hdr.payload.1];
                match self.depkt.push(&hdr, payload) {
                    DepacketizeOutcome::Unit {
                        nalus,
                        is_keyframe,
                        timestamp,
                        ack_picture,
                    } => {
                        self.got_first_video = true;
                        self.need_recovery = false;
                        frames_counter.fetch_add(1, Ordering::Relaxed);
                        if let Some(pic) = ack_picture {
                            let ack = self
                                .srtcp_tx
                                .protect(&rtcp_reference_ack(self.client_ssrc, pic));
                            let _ = sock.send(&ack).await;
                        }
                        let _ = event_tx.send(RfbEvent::MediaVideoFrame(EncodedVideoFrame {
                            codec: self.depkt.codec(),
                            width: u32::from(self.width),
                            height: u32::from(self.height),
                            timestamp,
                            is_keyframe,
                            display_index: self.display_index,
                            is_hdr: self.is_hdr,
                            tiles_per_frame: self.depkt.tiles_per_frame(),
                            nalus,
                        }));
                    }
                    DepacketizeOutcome::Lost => {
                        self.need_recovery = true;
                        // Trigger first PLI/refresh immediately on loss instead of waiting up to
                        // 50 ms for the periodic RTCP timer.
                        self.maybe_send_recovery(sock, now).await;
                    }
                    DepacketizeOutcome::Pending => {}
                }
            }
            Err(SrtpError::Rtcp) => {
                let _ = self.srtcp_rx.authenticate(pkt);
            }
            Err(SrtpError::Forged) => {
                self.forged_pkts += 1;
                if self.forged_pkts <= 3 {
                    warn!(
                        display_index = self.display_index,
                        n = pkt.len(),
                        forged_pkts = self.forged_pkts,
                        "HP video SRTP packet failed auth tag"
                    );
                }
            }
            Err(SrtpError::NotRtp | SrtpError::Stale) => {}
        }
    }

    async fn maybe_send_recovery(&mut self, sock: &UdpSocket, now: Instant) {
        if self.need_recovery
            && now.duration_since(self.last_recovery_sent) >= Duration::from_millis(250)
            && let Some(m_ssrc) = self.media_ssrc
        {
            self.last_recovery_sent = now;
            let req = if self.depkt.resumes_at_refresh() {
                self.srtcp_tx.protect(&rtcp_refresh(
                    self.client_ssrc,
                    m_ssrc,
                    self.width,
                    self.height,
                ))
            } else {
                self.srtcp_tx
                    .protect(&rtcp_pli(self.client_ssrc, m_ssrc))
            };
            let _ = sock.send(&req).await;
        }
    }

    async fn tick_50ms(&mut self, sock: &UdpSocket, now: Instant) {
        if let Some(rctl) = self.rate_fb.report(self.client_ssrc, now) {
            let enc = self.srtcp_tx.protect(&rctl);
            let _ = sock.send(&enc).await;
        }
        self.maybe_send_recovery(sock, now).await;
    }

    async fn send_keepalive(&mut self, sock: &UdpSocket) {
        let rr = self
            .srtcp_tx
            .protect(&rtcp_receiver_report(self.client_ssrc));
        let _ = sock.send(&rr).await;
    }
}

async fn recv_opt(sock: Option<&UdpSocket>, buf: &mut [u8]) -> std::io::Result<usize> {
    match sock {
        Some(s) => s.recv(buf).await,
        None => std::future::pending().await,
    }
}

/// Bind UDP sockets matching the negotiated ports and spawn the SRTP video + audio receiver loop
/// (including optional secondary virtual display stream on `video2_port`).
pub async fn start_media_stream(params: MediaStreamParams) -> Result<MediaStreamHandle, RfbError> {
    let MediaStreamParams {
        peer_addr,
        video_port,
        video1_hdr,
        video2_port,
        video2_dims,
        video2_hdr,
        audio_port,
        width,
        height,
        tiles_per_frame,
        offer,
        event_tx,
        on_fallback,
        frames_counter,
    } = params;

    let video_sock = bind_media_socket(peer_addr, video_port)
        .await
        .map_err(|e| RfbError::Protocol(format!("UDP bind video port {video_port} failed: {e}")))?;
    let audio_sock = bind_media_socket(peer_addr, audio_port)
        .await
        .map_err(|e| RfbError::Protocol(format!("UDP bind audio port {audio_port} failed: {e}")))?;

    let video2_sock = if let Some(v2_port) = video2_port {
        let s = bind_media_socket(peer_addr, v2_port).await.map_err(|e| {
            RfbError::Protocol(format!("UDP bind video2 port {v2_port} failed: {e}"))
        })?;
        let mut peer2 = peer_addr;
        peer2.set_port(v2_port);
        s.connect(peer2).await.map_err(|e| {
            RfbError::Protocol(format!("UDP connect video2 {peer2} failed: {e}"))
        })?;
        Some(s)
    } else {
        None
    };

    let mut video_peer = peer_addr;
    video_peer.set_port(video_port);
    let mut audio_peer = peer_addr;
    audio_peer.set_port(audio_port);
    video_sock
        .connect(video_peer)
        .await
        .map_err(|e| RfbError::Protocol(format!("UDP connect video {video_peer} failed: {e}")))?;
    audio_sock
        .connect(audio_peer)
        .await
        .map_err(|e| RfbError::Protocol(format!("UDP connect audio {audio_peer} failed: {e}")))?;

    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let video_streams: u8 = if video2_sock.is_some() { 2 } else { 1 };

    let task = tokio::spawn(async move {
        let started_at = Instant::now();
        let mut v1 = VideoLegState::new(
            0,
            width,
            height,
            video1_hdr,
            offer.video_ssrc,
            &offer.video_keys,
            offer.codec,
            tiles_per_frame,
            started_at,
        );
        let (w2, h2) = video2_dims.unwrap_or((width, height));
        let mut v2 = video2_sock.as_ref().map(|_| {
            VideoLegState::new(
                1,
                w2,
                h2,
                video2_hdr,
                offer.video2_ssrc,
                &offer.video2_keys,
                offer.codec,
                tiles_per_frame,
                started_at,
            )
        });

        let mut a_srtp = SrtpReceiver::new(&offer.audio_keys.1);
        let mut a_srtcp_tx = SrtcpSender::new(&offer.audio_keys.0);
        let mut a_srtcp_rx = SrtcpReceiver::new(&offer.audio_keys.1);

        // Kick off NAT/firewall traversal & receiver reports on all legs immediately.
        v1.send_keepalive(&video_sock).await;
        if let (Some(sock2), Some(leg2)) = (video2_sock.as_ref(), v2.as_mut()) {
            leg2.send_keepalive(sock2).await;
        }
        let a_rr = a_srtcp_tx.protect(&rtcp_receiver_report(offer.audio_ssrc));
        let _ = audio_sock.send(&a_rr).await;

        let mut v1_buf = vec![0u8; 65_536];
        let mut v2_buf = vec![0u8; 65_536];
        let mut a_buf = vec![0u8; 8_192];
        let mut tick_50ms = tokio::time::interval(Duration::from_millis(50));
        let mut tick_1s = tokio::time::interval(Duration::from_secs(1));

        let local_video = video_sock.local_addr().ok();
        let local_video2 = video2_sock.as_ref().and_then(|s| s.local_addr().ok());
        let local_audio = audio_sock.local_addr().ok();
        let mut raw_audio_pkts = 0u64;

        info!(
            ?local_video,
            ?local_video2,
            ?local_audio,
            %video_peer,
            %audio_peer,
            video1_hdr,
            video2_hdr,
            video_streams,
            tiles_per_frame,
            codec = offer.codec.label(),
            "High Performance SRTP UDP media stream started"
        );

        const MAX_UDP_BURST_DRAIN: usize = 64;
        while !stop_bg.load(Ordering::Acquire) {
            tokio::select! {
                res = video_sock.recv(&mut v1_buf) => {
                    let Ok(mut n) = res else { continue };
                    for _ in 0..MAX_UDP_BURST_DRAIN {
                        v1.handle_packet(
                            &video_sock,
                            &mut v1_buf[..n],
                            &event_tx,
                            &frames_counter,
                            video_streams,
                        ).await;
                        match video_sock.try_recv(&mut v1_buf) {
                            Ok(next_n) => n = next_n,
                            Err(_) => break,
                        }
                    }
                }
                res = recv_opt(video2_sock.as_ref(), &mut v2_buf) => {
                    let Ok(mut n) = res else { continue };
                    if let (Some(sock2), Some(leg2)) = (video2_sock.as_ref(), v2.as_mut()) {
                        for _ in 0..MAX_UDP_BURST_DRAIN {
                            leg2.handle_packet(
                                sock2,
                                &mut v2_buf[..n],
                                &event_tx,
                                &frames_counter,
                                video_streams,
                            ).await;
                            match sock2.try_recv(&mut v2_buf) {
                                Ok(next_n) => n = next_n,
                                Err(_) => break,
                            }
                        }
                    }
                }
                res = audio_sock.recv(&mut a_buf) => {
                    let Ok(mut n) = res else { continue };
                    for _ in 0..MAX_UDP_BURST_DRAIN {
                        raw_audio_pkts += 1;
                        let pkt = &mut a_buf[..n];
                        match a_srtp.unprotect(pkt) {
                            Ok(hdr) => {
                                let payload = pkt[hdr.payload.0..hdr.payload.1].to_vec();
                                if !payload.is_empty() {
                                    let _ = event_tx.send(RfbEvent::MediaAudioFrame(EncodedAudioFrame {
                                        timestamp: hdr.timestamp,
                                        payload,
                                    }));
                                }
                            }
                            Err(SrtpError::Rtcp) => {
                                let _ = a_srtcp_rx.authenticate(pkt);
                            }
                            Err(_) => {}
                        }
                        match audio_sock.try_recv(&mut a_buf) {
                            Ok(next_n) => n = next_n,
                            Err(_) => break,
                        }
                    }
                }
                _ = tick_50ms.tick() => {
                    let now = Instant::now();
                    v1.tick_50ms(&video_sock, now).await;
                    if let (Some(sock2), Some(leg2)) = (video2_sock.as_ref(), v2.as_mut()) {
                        leg2.tick_50ms(sock2, now).await;
                    }
                }
                _ = tick_1s.tick() => {
                    v1.send_keepalive(&video_sock).await;
                    if let (Some(sock2), Some(leg2)) = (video2_sock.as_ref(), v2.as_mut()) {
                        leg2.send_keepalive(sock2).await;
                    }
                    let a_rr = a_srtcp_tx.protect(&rtcp_receiver_report(offer.audio_ssrc));
                    let _ = audio_sock.send(&a_rr).await;

                    if !v1.got_first_video && started_at.elapsed() >= Duration::from_secs(4) {
                        warn!(
                            raw_video_pkts = v1.raw_pkts,
                            raw_audio_pkts,
                            forged_video_pkts = v1.forged_pkts,
                            "High Performance UDP video stream timed out after 4s; triggering fallback"
                        );
                        on_fallback.store(true, Ordering::Release);
                        let _ = event_tx.send(RfbEvent::MediaStreamFallback(
                            "UDP media stream timed out — switched to Adaptive DCT".to_string(),
                        ));
                        break;
                    }
                    debug!(
                        got_first_video = v1.got_first_video,
                        raw_video_pkts = v1.raw_pkts,
                        raw_video2_pkts = v2.as_ref().map_or(0, |l| l.raw_pkts),
                        raw_audio_pkts,
                        "High Performance SRTCP keepalive sent"
                    );
                }
            }
        }
    });

    Ok(MediaStreamHandle {
        stop,
        task,
        video_port,
        video1_hdr,
        video2_port,
        video2_hdr,
        audio_port,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offer_config_message_has_valid_header_and_lengths() {
        let state = MediaOfferState::generate(MediaCodec::Hevc).unwrap();
        let msg = state.build_config_message(1920, 1080);
        assert_eq!(msg[0], MSG_MEDIA_STREAM_CONFIG);
        assert_eq!(u16::from_be_bytes([msg[2], msg[3]]) as usize, msg.len() - 4);
        assert_eq!(u16::from_be_bytes([msg[4], msg[5]]), 3);
        assert_eq!(
            u32::from_be_bytes([msg[6], msg[7], msg[8], msg[9]]),
            DEFAULT_MEDIA_FLAGS
        );
        let audio_len = u16::from_be_bytes([msg[0x0a], msg[0x0b]]) as usize;
        let video_len = u16::from_be_bytes([msg[0x0c], msg[0x0d]]) as usize;
        assert_eq!(msg.len(), 0x80 + audio_len + 92 + video_len);
        assert_eq!(&msg[0x80..0x88], b"bplist00");
    }

    #[test]
    fn parses_media_reply_ports_answer_and_error() {
        let mut ports = vec![0u8; 36];
        ports[0..2].copy_from_slice(&1u16.to_be_bytes());
        ports[8..10].copy_from_slice(&50000u16.to_be_bytes());
        ports[10..14].copy_from_slice(&1u32.to_be_bytes());
        ports[14..16].copy_from_slice(&50002u16.to_be_bytes());
        ports[16..20].copy_from_slice(&3u32.to_be_bytes()); // enabled + HDR
        ports[20..22].copy_from_slice(&50004u16.to_be_bytes());
        ports[22..26].copy_from_slice(&1u32.to_be_bytes()); // enabled SDR
        assert_eq!(
            parse_media_reply(&ports).unwrap(),
            MediaReply::Ports {
                audio_port: 50000,
                video_port: 50002,
                video1_hdr: true,
                video2_port: Some(50004),
                video2_hdr: false,
            }
        );

        let mut err = vec![0u8; 16];
        err[0..2].copy_from_slice(&3u16.to_be_bytes());
        err[8..12].copy_from_slice(&7u32.to_be_bytes());
        err[12..16].copy_from_slice(&99u32.to_be_bytes());
        assert_eq!(
            parse_media_reply(&err).unwrap(),
            MediaReply::Error {
                kind: 7,
                sub_code: 99
            }
        );
    }

    #[test]
    fn srtp_and_srtcp_authenticate_decrypt_and_reject_tamper_and_replay() {
        let master: MasterKey = [0x42u8; 46];
        let mut rx = SrtpReceiver::new(&master);
        let keys = SessionKeys::derive(&master, 0);

        let mut pkt = vec![
            0x80, 100 | 0x80, 0x00, 0x05, 0x00, 0x00, 0x01, 0x00, 0x11, 0x22, 0x33, 0x44,
        ];
        let plain = b"hello-hevc-nal";
        let mut cipher = plain.to_vec();
        let iv = keys.iv(0x1122_3344, 5);
        aes_ctr_xor(&keys.cipher, iv, &mut cipher);
        pkt.extend_from_slice(&cipher);
        let tag = keys.tag(&[&pkt, &0u32.to_be_bytes()]);
        pkt.extend_from_slice(&tag);

        let mut copy = pkt.clone();
        let hdr = rx.unprotect(&mut copy).unwrap();
        assert_eq!(hdr.sequence, 5);
        assert_eq!(&copy[hdr.payload.0..hdr.payload.1], plain);

        // Replay must be rejected as Stale.
        let mut replay = pkt.clone();
        assert_eq!(rx.unprotect(&mut replay), Err(SrtpError::Stale));

        // Tampered payload must be rejected as Forged.
        let mut forged = pkt.clone();
        forged[3] = 6;
        assert_eq!(rx.unprotect(&mut forged), Err(SrtpError::Forged));

        // SRTCP roundtrip.
        let mut tx_rtcp = SrtcpSender::new(&master);
        let mut rx_rtcp = SrtcpReceiver::new(&master);
        let protected = tx_rtcp.protect(&rtcp_receiver_report(0x1234_5678));
        assert!(rx_rtcp.authenticate(&protected).is_ok());
        assert_eq!(rx_rtcp.authenticate(&protected), Err(SrtpError::Stale));
    }

    #[test]
    fn hevc_fu_and_h264_fua_depacketizers_reassemble_keyframes() {
        // HEVC FU reassembly of an IDR NAL (type 19 -> header bytes [19<<1, 1]).
        let mut depkt = VideoDepacketizer::new(MediaCodec::Hevc);
        let h1 = RtpHeader {
            payload_type: 100,
            marker: false,
            sequence: 1,
            timestamp: 9000,
            ssrc: 1,
            refresh: false,
            payload: (0, 0),
        };
        let h2 = RtpHeader {
            marker: true,
            sequence: 2,
            ..h1
        };
        // FU header: type 49 = 0x62, 0x01; FU indicator: S=1, kind=19 -> 0x93
        assert_eq!(depkt.push(&h1, &[0x62, 0x01, 0x93, 0xaa, 0xbb]), DepacketizeOutcome::Pending);
        let out = depkt.push(&h2, &[0x62, 0x01, 0x53, 0xcc, 0xdd]);
        match out {
            DepacketizeOutcome::Unit {
                nalus, is_keyframe, ..
            } => {
                assert!(is_keyframe);
                assert_eq!(nalus, vec![vec![19 << 1, 0x01, 0xaa, 0xbb, 0xcc, 0xdd]]);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }

        // H.264 FU-A reassembly of an IDR NAL (type 5).
        let mut h264 = VideoDepacketizer::new(MediaCodec::H264);
        assert_eq!(h264.push(&h1, &[0x7c, 0x85, 0x11, 0x22]), DepacketizeOutcome::Pending);
        match h264.push(&h2, &[0x7c, 0x45, 0x33, 0x44]) {
            DepacketizeOutcome::Unit {
                nalus, is_keyframe, ..
            } => {
                assert!(is_keyframe);
                assert_eq!(nalus, vec![vec![0x65, 0x11, 0x22, 0x33, 0x44]]);
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
    }

    #[test]
    fn offer_config_message_encodes_dual_video_stream_payload() {
        let state = MediaOfferState::generate(MediaCodec::Hevc).unwrap();
        let msg = state.build_config_message_for_displays(&[(2880, 1800), (2560, 1440)], 2);
        assert_eq!(msg[0], MSG_MEDIA_STREAM_CONFIG);
        let audio_len = u16::from_be_bytes([msg[0x0a], msg[0x0b]]) as usize;
        let video1_len = u16::from_be_bytes([msg[0x0c], msg[0x0d]]) as usize;
        let video2_len = u16::from_be_bytes([msg[0x0e], msg[0x0f]]) as usize;
        assert!(video2_len > 0);
        assert_eq!(msg.len(), 0x80 + audio_len + 92 + video1_len + 92 + video2_len);
        let v2_offer_off = 0x80 + audio_len + 92 + video1_len + 92;
        assert_eq!(&msg[v2_offer_off..v2_offer_off + 8], b"bplist00");
    }

    #[test]
    fn multi_tile_depacketizer_reassembles_tiles_and_deduplicates_parameter_sets() {
        let mut depkt = VideoDepacketizer::with_tiles(MediaCodec::Hevc, 2);
        let vps = vec![32 << 1, 0x01, 0xaa];
        let tile0_idr = vec![19 << 1, 0x01, 0x10, 0x11];
        let tile1_idr = vec![19 << 1, 0x01, 0x20, 0x22];

        let base = RtpHeader {
            payload_type: 100,
            marker: false,
            sequence: 10,
            timestamp: 48_000,
            ssrc: 7,
            refresh: false,
            payload: (0, 0),
        };
        // Tile 0: VPS + IDR slice, marker on tile 0 -> still Pending waiting for tile 1.
        assert_eq!(depkt.push(&base, &vps), DepacketizeOutcome::Pending);
        assert_eq!(
            depkt.push(
                &RtpHeader {
                    sequence: 11,
                    marker: true,
                    ..base
                },
                &tile0_idr
            ),
            DepacketizeOutcome::Pending
        );
        // Tile 1: repeated VPS (deduplicated) + tile 1 IDR slice, marker -> emits full frame!
        assert_eq!(
            depkt.push(
                &RtpHeader {
                    sequence: 12,
                    marker: false,
                    ..base
                },
                &vps
            ),
            DepacketizeOutcome::Pending
        );
        match depkt.push(
            &RtpHeader {
                sequence: 13,
                marker: true,
                ..base
            },
            &tile1_idr,
        ) {
            DepacketizeOutcome::Unit {
                nalus,
                is_keyframe,
                timestamp,
                ..
            } => {
                assert!(is_keyframe);
                assert_eq!(timestamp, 48_000);
                assert_eq!(nalus, vec![vps, tile0_idr, tile1_idr]);
            }
            other => panic!("expected multi-tile Unit, got {other:?}"),
        }
    }

    #[test]
    fn srtp_sliding_replay_window_accepts_reordered_packets_and_rejects_duplicates() {
        let master: MasterKey = [0x99u8; 46];
        let tx = SrtpSender::new(&master);
        let mut rx = SrtpReceiver::new(&master);

        let mut p10 = tx.protect(123, false, 10, 1000, 0x5555, 0, b"pkt-10");
        let mut p12 = tx.protect(123, false, 12, 1000, 0x5555, 0, b"pkt-12");
        let mut p11 = tx.protect(123, true, 11, 1000, 0x5555, 0, b"pkt-11");
        let mut p11_dup = p11.clone();

        // Receive 10, then 12 (out of order), then 11 -> all must decrypt cleanly.
        assert_eq!(rx.unprotect(&mut p10).unwrap().sequence, 10);
        assert_eq!(rx.unprotect(&mut p12).unwrap().sequence, 12);
        let h11 = rx.unprotect(&mut p11).unwrap();
        assert_eq!(h11.sequence, 11);
        assert_eq!(&p11[h11.payload.0..h11.payload.1], b"pkt-11");

        // Duplicate of 11 must still be rejected as Stale.
        assert_eq!(rx.unprotect(&mut p11_dup), Err(SrtpError::Stale));

        // Packet >64 behind highest must be rejected as Stale.
        let mut p80 = tx.protect(123, false, 80, 2000, 0x5555, 0, b"pkt-80");
        let mut p15 = tx.protect(123, false, 15, 1000, 0x5555, 0, b"pkt-15");
        assert_eq!(rx.unprotect(&mut p80).unwrap().sequence, 80);
        assert_eq!(rx.unprotect(&mut p15), Err(SrtpError::Stale));
    }

    #[test]
    fn video_depacketizer_recovers_reordered_packets_without_loss() {
        let mut depkt = VideoDepacketizer::new(MediaCodec::H264);
        let base = RtpHeader {
            payload_type: 123,
            marker: false,
            sequence: 100,
            timestamp: 24_000,
            ssrc: 42,
            refresh: false,
            payload: (0, 0),
        };
        // Seq 100: SPS; Seq 101: FU-A start of IDR; Seq 102: FU-A end of IDR (marker=true).
        let h100 = base;
        let h101 = RtpHeader {
            sequence: 101,
            ..base
        };
        let h102 = RtpHeader {
            sequence: 102,
            marker: true,
            ..base
        };

        // Deliver 100, then 102 BEFORE 101 (single-packet UDP reorder).
        assert_eq!(depkt.push(&h100, &[0x67, 0xaa]), DepacketizeOutcome::Pending);
        assert_eq!(
            depkt.push(&h102, &[0x7c, 0x45, 0x33, 0x44]),
            DepacketizeOutcome::Pending
        );
        match depkt.push(&h101, &[0x7c, 0x85, 0x11, 0x22]) {
            DepacketizeOutcome::Unit {
                nalus, is_keyframe, ..
            } => {
                assert!(is_keyframe);
                assert_eq!(nalus, vec![vec![0x67, 0xaa], vec![0x65, 0x11, 0x22, 0x33, 0x44]]);
            }
            other => panic!("expected recovered reordered Unit, got {other:?}"),
        }
    }
}
