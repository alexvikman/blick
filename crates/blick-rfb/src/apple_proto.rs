//! Apple `RFB 003.889` protocol messages and metadata parsers:
//! - Extended `ServerInit` (capability bitmap + UTF-8 desktop name)
//! - Cleartext setup prelude (`ViewerInfo`, `SetMode`, `SetEncryption`)
//! - `AutoFrameBufferUpdate` (`0x09`) continuous push arming
//! - `SetDisplay` (`0x0d`) & `AppleDisplayLayout` (`0x451`) multi-display control
//! - `SetServerScaling` (`0x08`)
//! - Smooth scroll-wheel event (`0x17`, kind 11)
//! - Cached cursor shape decoding (`0x450`)

use aes::Aes128;
use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress};

use crate::RfbError;
use crate::framebuffer::RemoteScreen;

/// Server message types specific to Apple `RFB 003.889`.
pub mod srv_msg {
    pub const MISC_STATUS: u8 = 0x14;
    pub const FILE_DROP_DESTINATION: u8 = 0x1e;
    pub const PASTEBOARD_DATA: u8 = 0x1f;
    pub const SERVER_SENT_DRAG: u8 = 0x20;
    pub const FILE_COPY: u8 = 0x22;
    pub const USER_REQUEST: u8 = 0x23;
}

/// Client message types specific to Apple `RFB 003.889`.
pub mod cli_msg {
    pub const SET_SERVER_SCALING: u8 = 0x08;
    pub const AUTO_FB_UPDATE: u8 = 0x09;
    pub const SET_MODE: u8 = 0x0a;
    pub const PASTEBOARD_FETCH: u8 = 0x0b;
    pub const CHANGE_SESSION_VISIBILITY: u8 = 0x0c;
    pub const SET_DISPLAY: u8 = 0x0d;
    pub const DRAG_EVENT: u8 = 0x0e;
    pub const SET_ENCRYPTION: u8 = 0x12;
    pub const AUTO_PASTEBOARD: u8 = 0x15;
    pub const ASSIST_CURSOR: u8 = 0x16;
    pub const INPUT_EVENT_2: u8 = 0x17;
    pub const MODIFY_SESSION: u8 = 0x19;
    pub const SET_KEYBOARD_INPUT_SOURCE: u8 = 0x1a;
    pub const SET_DISPLAY_CONFIGURATION: u8 = 0x1d;
    pub const PASTEBOARD_DATA: u8 = 0x1f;
    pub const DROP_EVENT: u8 = 0x20;
    pub const VIEWER_INFO: u8 = 0x21;
    pub const FILE_COPY: u8 = 0x22;
    pub const HID_REPORT: u8 = 0x26;
}

/// Virtual display mode requested via `SetDisplayConfiguration` (`0x1d`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDisplayMode {
    /// Backing framebuffer resolution in pixels (e.g. `2880x1800` at 2x).
    pub pixels: (u16, u16),
    /// Logical macOS desktop resolution in points (e.g. `1440x900`).
    pub scaled: (u16, u16),
}

/// Configuration for a single virtual display in `SetDisplayConfiguration` (`0x1d`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDisplaySpec {
    pub mode: VirtualDisplayMode,
    /// When true, sets bit 0 (`0x01`) of each mode entry's `mode_flags` to request 10-bit HDR.
    pub hdr: bool,
}

/// Mode flag bit 0 inside a `0x1d` display mode entry: request 10-bit HDR virtual display.
pub const DISPLAY_MODE_FLAG_HDR: u32 = 0x0000_0001;

/// Canonical initial mode used to create a virtual display before applying the live window size.
pub const VIRTUAL_OPENING_MODE: VirtualDisplayMode = VirtualDisplayMode {
    pixels: (3840, 2160),
    scaled: (1920, 1080),
};

const DYNAMIC_MAX_WIDTH: u32 = 3840;
const DYNAMIC_MAX_HEIGHT: u32 = 2160;
const DYNAMIC_MIN_POINTS_W: u16 = 800;
const DYNAMIC_MIN_POINTS_H: u16 = 600;
const MM_PER_PIXEL: f64 = 25.4 / 264.0;
const VIRTUAL_DISPLAY_HZ: f64 = 60.0;
const DESCRIPTOR_HEAD: usize = 0x9c;
const MODE_ENTRY: usize = 0x1c;

/// Compute a macOS-safe virtual display mode from window logical points and display scale factor.
///
/// Enforces integer density (`1x` or `2x` only — macOS does not round fractional scales),
/// engaging `2x` Retina HiDPI at `scale_factor >= 1.5` (avoiding 2.56× oversampling at 125%
/// Windows scaling), minimum 800x600 points, even backing dimensions, and the 3840x2160 ceiling.
pub fn compute_virtual_display_mode(
    width_points: u16,
    height_points: u16,
    scale_factor: f32,
) -> VirtualDisplayMode {
    let density: u32 = if scale_factor >= 1.5 { 2 } else { 1 };
    let req_w = u32::from(width_points.max(DYNAMIC_MIN_POINTS_W));
    let req_h = u32::from(height_points.max(DYNAMIC_MIN_POINTS_H));

    let max_pts_w = DYNAMIC_MAX_WIDTH / density;
    let max_pts_h = DYNAMIC_MAX_HEIGHT / density;

    let scaled_w = req_w.min(max_pts_w);
    let scaled_h = req_h.min(max_pts_h);
    // Keep backing pixels even for clean NV12 4:2:0 + 8x8 tile boundaries.
    let mut pix_w = (scaled_w * density) & !1;
    let mut pix_h = (scaled_h * density) & !1;
    pix_w = pix_w.max(u32::from(DYNAMIC_MIN_POINTS_W));
    pix_h = pix_h.max(u32::from(DYNAMIC_MIN_POINTS_H));

    VirtualDisplayMode {
        pixels: (pix_w as u16, pix_h as u16),
        scaled: ((pix_w / density) as u16, (pix_h / density) as u16),
    }
}

/// Build a `SetDisplayConfiguration` (`0x1d`) message requesting one virtual display.
pub fn set_display_configuration(mode: VirtualDisplayMode, dynamic: bool) -> Vec<u8> {
    set_display_configurations(&[VirtualDisplaySpec { mode, hdr: false }], dynamic)
}

/// Build a `SetDisplayConfiguration` (`0x1d`) message requesting 1 or 2 virtual displays,
/// with optional per-display 10-bit HDR mode flags (`DISPLAY_MODE_FLAG_HDR`).
pub fn set_display_configurations(displays: &[VirtualDisplaySpec], dynamic: bool) -> Vec<u8> {
    const PRESETS: [VirtualDisplayMode; 4] = [
        VirtualDisplayMode {
            pixels: (2880, 1800),
            scaled: (1440, 900),
        },
        VirtualDisplayMode {
            pixels: (3840, 2160),
            scaled: (1920, 1080),
        },
        VirtualDisplayMode {
            pixels: (2880, 1620),
            scaled: (1440, 810),
        },
        VirtualDisplayMode {
            pixels: (2624, 1696),
            scaled: (1312, 848),
        },
    ];
    const MODE_COUNT: usize = 1 + PRESETS.len();
    let descriptor_len = DESCRIPTOR_HEAD + MODE_COUNT * MODE_ENTRY;

    let fallback = [VirtualDisplaySpec {
        mode: VIRTUAL_OPENING_MODE,
        hdr: false,
    }];
    let active = if displays.is_empty() {
        &fallback[..]
    } else {
        &displays[..displays.len().min(2)]
    };
    let count = active.len();

    let mut body = Vec::with_capacity(8 + descriptor_len * count);
    body.extend_from_slice(&1u16.to_be_bytes()); // version
    body.extend_from_slice(&(count as u16).to_be_bytes()); // display_count (1 or 2)
    body.extend_from_slice(&0u32.to_be_bytes()); // flags

    for (idx, spec) in active.iter().enumerate() {
        let mut desc = Vec::with_capacity(descriptor_len);
        desc.extend_from_slice(&(descriptor_len as u16).to_be_bytes());
        if count == 1 {
            desc.extend_from_slice(b"Screen Sharing Virtual Display");
        } else {
            let name = format!("Screen Sharing Virtual Display {}", idx + 1);
            desc.extend_from_slice(name.as_bytes());
        }
        desc.resize(0x7a, 0); // 120-byte NUL-padded UTF-8 display name
        desc.extend_from_slice(&u32::from(dynamic).to_be_bytes()); // display_flags (bit 0 = dynamic)
        desc.extend_from_slice(&0u32.to_be_bytes()); // display_type

        let all_modes = [spec.mode, PRESETS[0], PRESETS[1], PRESETS[2], PRESETS[3]];
        let max_w = all_modes.iter().map(|m| m.pixels.0).max().unwrap_or(3840);
        let max_h = all_modes.iter().map(|m| m.pixels.1).max().unwrap_or(2160);

        let mm_w = (f64::from(max_w) * MM_PER_PIXEL) as f32;
        let mm_h = (f64::from(max_h) * MM_PER_PIXEL) as f32;
        desc.extend_from_slice(&mm_w.to_be_bytes());
        desc.extend_from_slice(&mm_h.to_be_bytes());
        desc.extend_from_slice(&u32::from(max_w).to_be_bytes());
        desc.extend_from_slice(&u32::from(max_h).to_be_bytes());
        desc.extend_from_slice(&0u16.to_be_bytes()); // current_mode_index
        desc.extend_from_slice(&0u16.to_be_bytes()); // preferred_mode_index
        desc.extend_from_slice(&7u32.to_be_bytes()); // supported rotations mask
        desc.extend_from_slice(&(MODE_COUNT as u16).to_be_bytes());
        debug_assert_eq!(desc.len(), DESCRIPTOR_HEAD);

        let mode_flags = if spec.hdr { DISPLAY_MODE_FLAG_HDR } else { 0 };
        for m in all_modes {
            for v in [m.pixels.0, m.pixels.1, m.scaled.0, m.scaled.1] {
                desc.extend_from_slice(&u32::from(v).to_be_bytes());
            }
            desc.extend_from_slice(&VIRTUAL_DISPLAY_HZ.to_be_bytes());
            desc.extend_from_slice(&mode_flags.to_be_bytes()); // mode flags (bit 0 = HDR)
        }
        debug_assert_eq!(desc.len(), descriptor_len);
        body.extend_from_slice(&desc);
    }

    let mut msg = Vec::with_capacity(4 + body.len());
    msg.push(cli_msg::SET_DISPLAY_CONFIGURATION);
    msg.push(0);
    msg.extend_from_slice(&(body.len() as u16).to_be_bytes());
    msg.extend_from_slice(&body);
    msg
}

/// Build `AutoPasteboard` (`0x15`) to enable (`true`) or disable (`false`) automatic
/// clipboard change notifications (`MiscStatus` command 2) from the remote Mac.
pub fn auto_pasteboard(enabled: bool) -> [u8; 8] {
    [
        cli_msg::AUTO_PASTEBOARD,
        0,
        0,
        if enabled { 1 } else { 2 },
        0,
        0,
        0,
        0,
    ]
}

/// Build a pasteboard fetch request (`0x0b`) sent after receiving `MiscStatus` command 2.
pub fn pasteboard_fetch(request_id: u32) -> [u8; 8] {
    let mut msg = [0u8; 8];
    msg[0] = cli_msg::PASTEBOARD_FETCH;
    msg[4..8].copy_from_slice(&request_id.to_be_bytes());
    msg
}

const UTF8_FLAVOR: &[u8] = b"public.utf8-plain-text";
const PNG_FLAVOR: &[u8] = b"public.png";
const TIFF_FLAVOR: &[u8] = b"public.tiff";
const JPEG_FLAVOR: &[u8] = b"public.jpeg";
const FILE_URL_FLAVOR: &[u8] = b"public.file-url";
const DRAG_IMAGE_PNG_FLAVOR: &[u8] = b"com.apple.remotedesktop.dragimage-png";
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const MAX_CLIPBOARD_TEXT_BYTES: usize = 2 * 1024 * 1024;
/// Maximum raw or encoded image size synced across Apple `0x1f` pasteboard messages.
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_PASTEBOARD_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;
const MAX_CLIPBOARD_IMAGE_DIM: u32 = 16_384;
/// Maximum path length accepted in `0x1e` (`FILE_DROP_DESTINATION`).
pub const MAX_DROP_DESTINATION_PATH_BYTES: usize = 1024;

/// Parsed payload of an inbound Apple `0x20` (`ServerSentDrag`) message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteDragPayload {
    pub session_id: u32,
    /// Decoded remote POSIX paths from `public.file-url` pasteboard items.
    /// Empty when the server signals that the active drag has ended.
    pub file_paths: Vec<String>,
    /// Optional UTF-8 text flavor (`public.utf8-plain-text`), if present.
    pub text: Option<String>,
    /// Optional drag preview icon PNG (`com.apple.remotedesktop.dragimage-png` or `public.png`).
    pub icon_png: Option<Vec<u8>>,
}

/// Clipboard payload exchanged over Apple `RFB 003.889` (`0x1f` `PasteboardData`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Text(String),
    /// PNG-encoded image bytes (universal interchange format across macOS & Windows).
    ImagePng(Vec<u8>),
}

/// Raster image formats supported for clipboard-to-PNG transcoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardImageFormat {
    Png,
    Jpeg,
    Tiff,
    Bmp,
    Gif,
    Webp,
}

fn is_valid_png(bytes: &[u8]) -> bool {
    bytes.len() >= PNG_SIGNATURE.len() && &bytes[..PNG_SIGNATURE.len()] == PNG_SIGNATURE
}

/// Transcode a raster clipboard image (`PNG`, `JPEG`, `TIFF`, `BMP`, `GIF`, `WebP`) into
/// standard PNG bytes suitable for Apple `0x1f` (`public.png`) and cross-platform paste.
///
/// Valid PNG inputs are returned verbatim without re-encoding.
pub fn transcode_image_to_png(bytes: &[u8], format: ClipboardImageFormat) -> Option<Vec<u8>> {
    if bytes.is_empty() || bytes.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    if format == ClipboardImageFormat::Png && is_valid_png(bytes) {
        return Some(bytes.to_vec());
    }
    let img_fmt = match format {
        ClipboardImageFormat::Png => image::ImageFormat::Png,
        ClipboardImageFormat::Jpeg => image::ImageFormat::Jpeg,
        ClipboardImageFormat::Tiff => image::ImageFormat::Tiff,
        ClipboardImageFormat::Bmp => image::ImageFormat::Bmp,
        ClipboardImageFormat::Gif => image::ImageFormat::Gif,
        ClipboardImageFormat::Webp => image::ImageFormat::WebP,
    };
    let decoded = image::load_from_memory_with_format(bytes, img_fmt).ok()?;
    if decoded.width() == 0
        || decoded.height() == 0
        || decoded.width() > MAX_CLIPBOARD_IMAGE_DIM
        || decoded.height() > MAX_CLIPBOARD_IMAGE_DIM
    {
        return None;
    }
    let mut out = Vec::with_capacity((bytes.len() / 2).clamp(1024, 512 * 1024));
    let encoder = image::codecs::png::PngEncoder::new_with_quality(
        &mut out,
        image::codecs::png::CompressionType::Fast,
        image::codecs::png::FilterType::Adaptive,
    );
    decoded.write_with_encoder(encoder).ok()?;
    if out.is_empty() || out.len() > MAX_CLIPBOARD_IMAGE_BYTES {
        return None;
    }
    Some(out)
}

fn build_single_flavor_archive(flavor: &[u8], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(24 + flavor.len() + data.len());
    out.extend_from_slice(&1u32.to_be_bytes()); // flavor_count
    out.extend_from_slice(&(flavor.len() as u32).to_be_bytes());
    out.extend_from_slice(flavor);
    out.extend_from_slice(&0u32.to_be_bytes()); // reserved
    out.extend_from_slice(&0u32.to_be_bytes()); // tag_count
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    out
}

fn pack_scrap_message(
    msg_type: u8,
    session_id: u32,
    archive: &[u8],
    level: Compression,
) -> Result<Vec<u8>, RfbError> {
    let mut comp = Compress::new(level, true);
    let mut compressed = Vec::with_capacity(archive.len().min(64 * 1024) + 64);
    let mut chunk = [0u8; 8192];
    let mut in_pos = 0usize;
    loop {
        let before_in = comp.total_in();
        let before_out = comp.total_out();
        let status = comp
            .compress(&archive[in_pos..], &mut chunk, FlushCompress::Sync)
            .map_err(|e| RfbError::Protocol(format!("scrap deflate failed: {e}")))?;
        let consumed = (comp.total_in() - before_in) as usize;
        let produced = (comp.total_out() - before_out) as usize;
        in_pos += consumed;
        if produced > 0 {
            compressed.extend_from_slice(&chunk[..produced]);
        }
        if in_pos >= archive.len() && produced < chunk.len() {
            break;
        }
        if matches!(status, flate2::Status::StreamEnd) || (consumed == 0 && produced == 0) {
            break;
        }
    }

    let mut msg = Vec::with_capacity(16 + compressed.len());
    msg.extend_from_slice(&[msg_type, 0, 0, 0]);
    msg.extend_from_slice(&session_id.to_be_bytes());
    msg.extend_from_slice(&(archive.len() as u32).to_be_bytes());
    msg.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    msg.extend_from_slice(&compressed);
    Ok(msg)
}

fn pack_pasteboard_archive(
    session_id: u32,
    archive: &[u8],
    level: Compression,
) -> Result<Vec<u8>, RfbError> {
    pack_scrap_message(cli_msg::PASTEBOARD_DATA, session_id, archive, level)
}

fn inflate_scrap_archive(declared_uncompressed: u32, compressed: &[u8]) -> Option<Vec<u8>> {
    let cap = (declared_uncompressed as usize).min(MAX_PASTEBOARD_ARCHIVE_BYTES);
    if cap == 0 {
        return None;
    }

    let mut stream = Decompress::new(true);
    let mut raw = Vec::with_capacity(cap.min(256 * 1024));
    let mut chunk = [0u8; 16 * 1024];
    let mut pos = 0usize;
    loop {
        let before_in = stream.total_in();
        let before_out = stream.total_out();
        let status = stream
            .decompress(&compressed[pos..], &mut chunk, FlushDecompress::Sync)
            .ok()?;
        let consumed = (stream.total_in() - before_in) as usize;
        let produced = (stream.total_out() - before_out) as usize;
        pos += consumed;
        if produced > 0 {
            if raw.len() + produced > MAX_PASTEBOARD_ARCHIVE_BYTES {
                return None;
            }
            raw.extend_from_slice(&chunk[..produced]);
        }
        if matches!(status, flate2::Status::StreamEnd) || (consumed == 0 && produced == 0) {
            break;
        }
    }
    Some(raw)
}

/// Encode a local filesystem path as an RFC 8089 `file:///...` URL suitable for
/// `public.file-url` pasteboard items inside Apple `0x20` (`DropEvent`).
pub fn path_to_file_url(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut out = String::with_capacity(8 + raw.len());
    out.push_str("file://");
    if !raw.starts_with('/') {
        out.push('/');
    }
    for &b in raw.as_bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if unreserved {
            out.push(b as char);
        } else {
            out.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Decode a `public.file-url` (`file://...` or `file://localhost/...`) into a POSIX path.
pub fn file_url_to_posix_path(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('\0');
    let rest = trimmed
        .strip_prefix("file://localhost")
        .or_else(|| trimmed.strip_prefix("file://"))?;
    if !rest.starts_with('/') {
        return None;
    }
    let bytes = rest.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            decoded.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    let mut path = String::from_utf8(decoded).ok()?;
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    if path.is_empty() || path.contains('\0') {
        return None;
    }
    Some(path)
}

/// Build an Apple `0x19` (`ModifySession`, v2) 18-byte control packet.
///
/// Note: Modern macOS `screensharingd` parses and drains this packet (`HandleModifySession`)
/// as a compatibility no-op stub.
pub fn modify_session_v2(flags: u32, property: u32, value: u32) -> [u8; 18] {
    let mut msg = [0u8; 18];
    msg[0] = cli_msg::MODIFY_SESSION;
    msg[2..4].copy_from_slice(&14u16.to_be_bytes());
    msg[4..6].copy_from_slice(&2u16.to_be_bytes());
    msg[6..10].copy_from_slice(&flags.to_be_bytes());
    msg[10..14].copy_from_slice(&property.to_be_bytes());
    msg[14..18].copy_from_slice(&value.to_be_bytes());
    msg
}

/// Build an Apple `0x26` (`HIDReport`) client message carrying a raw HID report payload
/// for a target display (`HandleHIDReport` -> `SSAgent_HIDReport_rpc`).
///
/// Wire layout (little-endian fields inside `HandleHIDReport`):
/// `[0] = 0x26`, `[1] = 0`, `[2..4] = u16 LE (16 + report.len())`, `[4..6] = u16 LE (1)`,
/// `[6..14] = u64 LE (0)`, `[14..18] = u32 LE display_id`, `[18..20] = u16 LE report.len()`,
/// `[20..20+len] = report`.
pub fn build_hid_report(display_id: u32, report: &[u8]) -> Result<Vec<u8>, RfbError> {
    if report.is_empty() || report.len() > 4096 {
        return Err(RfbError::Protocol(format!(
            "invalid HIDReport payload length ({} bytes)",
            report.len()
        )));
    }
    let report_len = report.len() as u16;
    let msg_size = 16u16 + report_len;
    let mut out = Vec::with_capacity(20 + report.len());
    out.push(cli_msg::HID_REPORT);
    out.push(0);
    out.extend_from_slice(&msg_size.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&display_id.to_le_bytes());
    out.extend_from_slice(&report_len.to_le_bytes());
    out.extend_from_slice(report);
    Ok(out)
}

/// Build an Apple `0x16` (`AssistCursor`) message for Observe-only mode.
///
/// Displays (`enabled = true`) or hides (`enabled = false`) macOS's visual pointer highlight
/// on the remote Mac at `(x, y)` without taking keyboard/mouse control.
pub fn assist_cursor(enabled: bool, x: u16, y: u16, flags: u32) -> [u8; 16] {
    let mut msg = [0u8; 16];
    msg[0] = cli_msg::ASSIST_CURSOR;
    msg[2..4].copy_from_slice(&12u16.to_be_bytes());
    msg[4..6].copy_from_slice(&1u16.to_be_bytes());
    msg[6] = u8::from(enabled);
    msg[8..10].copy_from_slice(&x.to_be_bytes());
    msg[10..12].copy_from_slice(&y.to_be_bytes());
    msg[12..16].copy_from_slice(&flags.to_be_bytes());
    msg
}

/// Build an Apple `0x0e` (`DragEvent`) query requesting the remote Mac's active drag
/// pasteboard (`SSAgent_GetDragInfo_rpc` -> server replies with `0x20` `ServerSentDrag`).
pub fn build_drag_event(session_id: u32) -> [u8; 8] {
    let mut msg = [0u8; 8];
    msg[0] = cli_msg::DRAG_EVENT;
    msg[4..8].copy_from_slice(&session_id.to_be_bytes());
    msg
}

/// Build an Apple `0x20` (`DropEvent`) cancellation (`compressed_len = 0` triggers
/// `SSAgent_CancelDrag_rpc` in `screensharingd`).
pub fn build_drop_event_cancel(session_id: u32) -> [u8; 16] {
    let mut msg = [0u8; 16];
    msg[0] = cli_msg::DROP_EVENT;
    msg[4..8].copy_from_slice(&session_id.to_be_bytes());
    msg
}

/// Build an Apple `0x20` (`DropEvent`) initiating a window-aware drag session on the remote Mac
/// for one or more local file URLs (`public.file-url`).
///
/// The remote `SSDragHelper` automatically converts each `public.file-url` item into a macOS
/// file-URL promise (`com.apple.pasteboard.promised-file-url`) and reports the drop target
/// folder back via `0x1e` (`FILE_DROP_DESTINATION`) when the pointer is released over Finder
/// or another drop-accepting application.
pub fn build_drop_event_file_urls(
    session_id: u32,
    file_urls: &[String],
) -> Result<Vec<u8>, RfbError> {
    if file_urls.is_empty() {
        return Err(RfbError::Protocol(
            "drop event requires at least one file URL".to_string(),
        ));
    }
    let mut archive = Vec::with_capacity(file_urls.len() * 96);
    for url in file_urls {
        let bytes = url.as_bytes();
        if bytes.is_empty() || bytes.len() > 8192 {
            return Err(RfbError::Protocol(
                "drop event file URL out of bounds".to_string(),
            ));
        }
        archive.extend_from_slice(&build_single_flavor_archive(FILE_URL_FLAVOR, bytes));
    }
    if archive.len() > MAX_PASTEBOARD_ARCHIVE_BYTES {
        return Err(RfbError::Protocol(
            "drop event archive exceeds maximum size".to_string(),
        ));
    }
    pack_scrap_message(cli_msg::DROP_EVENT, session_id, &archive, Compression::fast())
}

/// Parse an inbound Apple `0x20` (`ServerSentDrag`) message.
///
/// An empty payload (`compressed.is_empty()` or `declared_uncompressed == 0`) signals that
/// the remote drag session ended and returns a `RemoteDragPayload` with empty `file_paths`.
pub fn parse_server_sent_drag(
    session_id: u32,
    declared_uncompressed: u32,
    compressed: &[u8],
) -> Option<RemoteDragPayload> {
    if compressed.is_empty() || declared_uncompressed == 0 {
        return Some(RemoteDragPayload {
            session_id,
            file_paths: Vec::new(),
            text: None,
            icon_png: None,
        });
    }

    let raw = inflate_scrap_archive(declared_uncompressed, compressed)?;
    let mut idx = 0usize;
    let read_u32 = |buf: &[u8], off: &mut usize| -> Option<u32> {
        let s = buf.get(*off..*off + 4)?;
        *off += 4;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };

    let mut file_paths = Vec::new();
    let mut text: Option<String> = None;
    let mut icon_png: Option<Vec<u8>> = None;

    while idx < raw.len() {
        let flavor_count = read_u32(&raw, &mut idx)? as usize;
        for _ in 0..flavor_count {
            let name_len = read_u32(&raw, &mut idx)? as usize;
            let name = raw.get(idx..idx + name_len)?;
            idx += name_len;
            let _reserved = read_u32(&raw, &mut idx)?;
            let tag_count = read_u32(&raw, &mut idx)? as usize;
            for _ in 0..tag_count {
                let klen = read_u32(&raw, &mut idx)? as usize;
                idx = idx.checked_add(klen)?;
                let vlen = read_u32(&raw, &mut idx)? as usize;
                idx = idx.checked_add(vlen)?;
                if idx > raw.len() {
                    return None;
                }
            }
            let data_len = read_u32(&raw, &mut idx)? as usize;
            let data = raw.get(idx..idx + data_len)?;
            idx += data_len;

            if name == FILE_URL_FLAVOR {
                if let Ok(url) = std::str::from_utf8(data)
                    && let Some(path) = file_url_to_posix_path(url)
                    && !file_paths.contains(&path)
                {
                    file_paths.push(path);
                }
            } else if name == UTF8_FLAVOR && text.is_none() && data_len <= MAX_CLIPBOARD_TEXT_BYTES
            {
                if let Ok(s) = std::str::from_utf8(data) {
                    text = Some(s.to_string());
                }
            } else if (name == DRAG_IMAGE_PNG_FLAVOR || (name == PNG_FLAVOR && icon_png.is_none()))
                && !data.is_empty()
                && data_len <= MAX_CLIPBOARD_IMAGE_BYTES
                && is_valid_png(data)
            {
                icon_png = Some(data.to_vec());
            }
        }
    }

    Some(RemoteDragPayload {
        session_id,
        file_paths,
        text,
        icon_png,
    })
}

/// Parse the UTF-8 destination directory path from an inbound Apple `0x1e`
/// (`FILE_DROP_DESTINATION`) message sent when the remote Mac accepts a file-promise drop.
pub fn parse_file_drop_destination(path_bytes: &[u8]) -> Option<String> {
    if path_bytes.is_empty() || path_bytes.len() > MAX_DROP_DESTINATION_PATH_BYTES {
        return None;
    }
    let trimmed = match path_bytes.iter().position(|&b| b == 0) {
        Some(pos) => &path_bytes[..pos],
        None => path_bytes,
    };
    let s = std::str::from_utf8(trimmed).ok()?.trim();
    if s.is_empty() {
        return None;
    }
    Some(s.to_string())
}

/// Pack UTF-8 text or a PNG image into a zlib-compressed Apple `0x1f` pasteboard message.
pub fn build_pasteboard_content(
    session_id: u32,
    content: &ClipboardContent,
) -> Result<Vec<u8>, RfbError> {
    match content {
        ClipboardContent::Text(text) => build_pasteboard_text(session_id, text),
        ClipboardContent::ImagePng(png) => {
            if png.is_empty() || !is_valid_png(png) {
                return Err(RfbError::Protocol(
                    "clipboard image is not a valid PNG".to_string(),
                ));
            }
            if png.len() > MAX_CLIPBOARD_IMAGE_BYTES {
                return Err(RfbError::Protocol(
                    "clipboard image exceeds 20 MiB limit".to_string(),
                ));
            }
            let archive = build_single_flavor_archive(PNG_FLAVOR, png);
            // PNG data is already deflate-compressed; fast zlib framing avoids wasting CPU.
            pack_pasteboard_archive(session_id, &archive, Compression::fast())
        }
    }
}

/// Pack UTF-8 text into a zlib-compressed Apple `0x1f` pasteboard message.
pub fn build_pasteboard_text(session_id: u32, text: &str) -> Result<Vec<u8>, RfbError> {
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(RfbError::Protocol(
            "clipboard text exceeds 2 MiB limit".to_string(),
        ));
    }
    let archive = if text.is_empty() {
        0u32.to_be_bytes().to_vec()
    } else {
        build_single_flavor_archive(UTF8_FLAVOR, text.as_bytes())
    };
    let level = if archive.len() > 64 * 1024 {
        Compression::fast()
    } else {
        Compression::best()
    };
    pack_pasteboard_archive(session_id, &archive, level)
}

/// Inflate an inbound Apple `0x1f` pasteboard archive and extract the richest supported payload
/// (raster image as PNG when no `public.file-url` is present, otherwise `public.utf8-plain-text`).
pub fn parse_pasteboard_content(
    declared_uncompressed: u32,
    compressed: &[u8],
) -> Option<ClipboardContent> {
    let raw = inflate_scrap_archive(declared_uncompressed, compressed)?;

    let mut idx = 0usize;
    let read_u32 = |buf: &[u8], off: &mut usize| -> Option<u32> {
        let s = buf.get(*off..*off + 4)?;
        *off += 4;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };

    let mut has_file_url = false;
    let mut png_bytes: Option<&[u8]> = None;
    let mut jpeg_bytes: Option<&[u8]> = None;
    let mut tiff_bytes: Option<&[u8]> = None;
    let mut text_bytes: Option<&[u8]> = None;

    while idx < raw.len() {
        let flavor_count = read_u32(&raw, &mut idx)? as usize;
        for _ in 0..flavor_count {
            let name_len = read_u32(&raw, &mut idx)? as usize;
            let name = raw.get(idx..idx + name_len)?;
            idx += name_len;
            let _reserved = read_u32(&raw, &mut idx)?;
            let tag_count = read_u32(&raw, &mut idx)? as usize;
            for _ in 0..tag_count {
                let klen = read_u32(&raw, &mut idx)? as usize;
                idx = idx.checked_add(klen)?;
                let vlen = read_u32(&raw, &mut idx)? as usize;
                idx = idx.checked_add(vlen)?;
                if idx > raw.len() {
                    return None;
                }
            }
            let data_len = read_u32(&raw, &mut idx)? as usize;
            let data = raw.get(idx..idx + data_len)?;
            idx += data_len;

            if name == FILE_URL_FLAVOR {
                has_file_url = true;
            } else if name == PNG_FLAVOR
                && png_bytes.is_none()
                && !data.is_empty()
                && data_len <= MAX_CLIPBOARD_IMAGE_BYTES
            {
                png_bytes = Some(data);
            } else if name == JPEG_FLAVOR
                && jpeg_bytes.is_none()
                && !data.is_empty()
                && data_len <= MAX_CLIPBOARD_IMAGE_BYTES
            {
                jpeg_bytes = Some(data);
            } else if name == TIFF_FLAVOR
                && tiff_bytes.is_none()
                && !data.is_empty()
                && data_len <= MAX_CLIPBOARD_IMAGE_BYTES
            {
                tiff_bytes = Some(data);
            } else if name == UTF8_FLAVOR
                && text_bytes.is_none()
                && data_len <= MAX_CLIPBOARD_TEXT_BYTES
            {
                text_bytes = Some(data);
            }
        }
    }

    // When Finder copies a file it includes a small icon image alongside `public.file-url`
    // and the filename text. Skip icon images in that case so pasting keeps the text.
    if !has_file_url {
        if let Some(png) = png_bytes
            && let Some(valid) = transcode_image_to_png(png, ClipboardImageFormat::Png)
        {
            return Some(ClipboardContent::ImagePng(valid));
        }
        if let Some(jpeg) = jpeg_bytes
            && let Some(valid) = transcode_image_to_png(jpeg, ClipboardImageFormat::Jpeg)
        {
            return Some(ClipboardContent::ImagePng(valid));
        }
        if let Some(tiff) = tiff_bytes
            && let Some(valid) = transcode_image_to_png(tiff, ClipboardImageFormat::Tiff)
        {
            return Some(ClipboardContent::ImagePng(valid));
        }
    }

    text_bytes
        .and_then(|b| String::from_utf8(b.to_vec()).ok())
        .map(ClipboardContent::Text)
}

/// Inflate an inbound Apple `0x1f` pasteboard archive and extract the first
/// `public.utf8-plain-text` flavor, if present.
pub fn parse_pasteboard_text(declared_uncompressed: u32, compressed: &[u8]) -> Option<String> {
    match parse_pasteboard_content(declared_uncompressed, compressed) {
        Some(ClipboardContent::Text(s)) => Some(s),
        _ => None,
    }
}

/// Parsed fields of Apple's extended `ServerInit` name block (requested via ClientInit `0x81`).
#[derive(Debug, Clone)]
pub struct ExtendedServerInit {
    pub flags: u32,
    pub capabilities: [u8; 16],
    pub desktop_name: String,
}

impl ExtendedServerInit {
    /// Returns true if the remote Mac advertises support for client message `msg_type`.
    pub fn supports_client_msg(&self, msg_type: u8) -> bool {
        let byte_idx = (msg_type / 8) as usize;
        let bit_idx = 7 - (msg_type % 8);
        self.capabilities
            .get(byte_idx)
            .is_some_and(|&b| (b & (1 << bit_idx)) != 0)
    }
}

/// Parse the name bytes returned in Apple's extended `ServerInit`.
/// Layout: `[0..2] u16 zero, [2..6] u32 flags, [6..22] 16-byte capability bitmap, [22..] UTF-8 name`.
pub fn parse_extended_server_init(raw: &[u8]) -> ExtendedServerInit {
    if raw.len() >= 22 && raw[0] == 0 && raw[1] == 0 {
        let flags = u32::from_be_bytes([raw[2], raw[3], raw[4], raw[5]]);
        let mut capabilities = [0u8; 16];
        capabilities.copy_from_slice(&raw[6..22]);
        let name = String::from_utf8_lossy(&raw[22..])
            .trim_end_matches('\0')
            .to_string();
        ExtendedServerInit {
            flags,
            capabilities,
            desktop_name: name,
        }
    } else {
        ExtendedServerInit {
            flags: 0,
            capabilities: [0u8; 16],
            desktop_name: String::from_utf8_lossy(raw)
                .trim_end_matches('\0')
                .to_string(),
        }
    }
}

/// Build the 66-byte `ViewerInfo` (`0x21`) message sent in the cleartext setup prelude.
pub fn viewer_info() -> [u8; 66] {
    let mut msg = [0u8; 66];
    msg[0] = cli_msg::VIEWER_INFO;
    msg[2..4].copy_from_slice(&62u16.to_be_bytes());
    msg[4..6].copy_from_slice(&1u16.to_be_bytes()); // viewer class
    msg[6..10].copy_from_slice(&2u32.to_be_bytes()); // screen sharing app id
    msg[10..14].copy_from_slice(&6u32.to_be_bytes()); // app version major
    msg[14..18].copy_from_slice(&1u32.to_be_bytes()); // app version minor
    // OS version triple (>= 10.15 so modern key handling is active)
    msg[22..26].copy_from_slice(&26u32.to_be_bytes());
    msg[26..30].copy_from_slice(&6u32.to_be_bytes());
    msg[30..34].copy_from_slice(&2u32.to_be_bytes());
    // 32-byte server-message capability bitmap (enables MiscStatus, Pasteboard, FileCopy 0x22)
    msg[34] = 0xb0;
    msg[36] = 0x0c;
    msg[37] = 0x03;
    msg[38] = 0xb0;
    msg[44] = 0x40;
    msg
}

/// Build `SetMode` (`0x0a`): `0` = observe, `1` = control.
pub fn set_mode(observe_only: bool) -> [u8; 4] {
    [cli_msg::SET_MODE, 0, 0, if observe_only { 0 } else { 1 }]
}

/// Build `SetEncryption` command 1: request an AES-128 record-layer rekey (`0x44f`).
pub fn set_encryption_start() -> [u8; 12] {
    [
        cli_msg::SET_ENCRYPTION,
        0x00,
        0x00,
        0x01,
        0x00,
        0x01,
        0x00,
        0x01,
        0x00,
        0x00,
        0x00,
        0x01,
    ]
}

/// Build `SetEncryption` command 2: instruct the server to decrypt inbound client records.
pub fn set_encryption_enable_inbound() -> [u8; 8] {
    [
        cli_msg::SET_ENCRYPTION,
        0x00,
        0x00,
        0x02,
        0x00,
        0x01,
        0x00,
        0x00,
    ]
}

/// Build `AutoFrameBufferUpdate` (`0x09`) to arm continuous server-pushed framebuffer updates.
///
/// `interval_us = 0` pushes every display capture immediately; `u32::MAX` pauses pushes.
/// Must be re-sent after every `AppleDisplayLayout` (`0x451`) update.
pub fn auto_framebuffer_update(interval_us: u32, width: u16, height: u16) -> [u8; 16] {
    let mut msg = [0u8; 16];
    msg[0] = cli_msg::AUTO_FB_UPDATE;
    msg[1] = 0;
    msg[2..4].copy_from_slice(&1u16.to_be_bytes()); // version
    msg[4..8].copy_from_slice(&interval_us.to_be_bytes());
    msg[8..10].copy_from_slice(&0u16.to_be_bytes()); // x
    msg[10..12].copy_from_slice(&0u16.to_be_bytes()); // y
    msg[12..14].copy_from_slice(&width.to_be_bytes());
    msg[14..16].copy_from_slice(&height.to_be_bytes());
    msg
}

/// Maximum UTF-8 byte length accepted by macOS `screensharingd` for Curtain Mode lock text.
pub const MAX_CURTAIN_MESSAGE_BYTES: usize = 512;

/// Build a `ChangeSessionVisibility` (`0x0c`) message to engage (`hide = true`) or release
/// (`hide = false`) true server-side macOS Curtain Mode.
///
/// When `hide` is `true`, the remote Mac blanks its physical display(s) and shows the ARD
/// Curtain lock screen with optional UTF-8 `message` text (up to 512 bytes) while keeping the
/// remote session interactive. When `hide` is `false`, `message` is ignored and the physical
/// display is restored.
pub fn change_session_visibility(hide: bool, message: Option<&str>) -> Result<Vec<u8>, RfbError> {
    let msg_bytes = if hide {
        message.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("").as_bytes()
    } else {
        &[]
    };
    if msg_bytes.len() > MAX_CURTAIN_MESSAGE_BYTES {
        return Err(RfbError::Protocol(format!(
            "curtain message length {} exceeds {MAX_CURTAIN_MESSAGE_BYTES}-byte limit",
            msg_bytes.len()
        )));
    }
    let visibility: u16 = if hide { 0 } else { 1 };
    let mut out = Vec::with_capacity(6 + msg_bytes.len());
    out.push(cli_msg::CHANGE_SESSION_VISIBILITY);
    out.push(0);
    out.extend_from_slice(&visibility.to_be_bytes());
    out.extend_from_slice(&(msg_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(msg_bytes);
    Ok(out)
}

/// Build `SetDisplay` (`0x0d`): `None` selects all displays combined; `Some(id)` selects one.
pub fn set_display(display_id: Option<u32>) -> [u8; 8] {
    let mut msg = [0u8; 8];
    msg[0] = cli_msg::SET_DISPLAY;
    msg[1] = u8::from(display_id.is_none());
    msg[4..8].copy_from_slice(&display_id.unwrap_or(0).to_be_bytes());
    msg
}

/// Build `SetServerScaling` (`0x08`) with a scale factor in `(0.0, 1.0]`.
pub fn set_server_scaling(scale: f64) -> [u8; 10] {
    let clamped = scale.clamp(0.1, 1.0);
    let mut msg = [0u8; 10];
    msg[0] = cli_msg::SET_SERVER_SCALING;
    msg[1] = 0;
    msg[2..10].copy_from_slice(&clamped.to_be_bytes());
    msg
}

/// CoreGraphics `CGScrollPhase` bit values carried in `0x17` (`kind = 11`, offset `38..42`).
pub mod scroll_phase {
    pub const NONE: u32 = 0;
    pub const BEGAN: u32 = 1;
    pub const CHANGED: u32 = 2;
    pub const ENDED: u32 = 4;
    pub const CANCELLED: u32 = 8;
    pub const MAY_BEGIN: u32 = 128;
}

/// CoreGraphics `CGMomentumScrollPhase` values carried in `0x17` (`kind = 11`, offset `42..46`).
pub mod momentum_phase {
    pub const NONE: u32 = 0;
    pub const BEGIN: u32 = 1;
    pub const CONTINUE: u32 = 2;
    pub const END: u32 = 3;
}

/// AppKit / CoreGraphics gesture phase bit values carried in `0x17` (`version = 2`, `kind = 3`).
pub mod gesture_phase {
    pub const NONE: u64 = 0;
    pub const BEGAN: u64 = 1;
    pub const STATIONARY: u64 = 2;
    pub const CHANGED: u64 = 4;
    pub const ENDED: u64 = 8;
    pub const CANCELLED: u64 = 16;
}

/// Build a 58-byte macOS smooth scroll-wheel event (`0x17`, version 1, kind 11).
///
/// Positive `dx` scrolls left and positive `dy` scrolls up (matching `CGEvent` coordinates).
pub fn scroll_wheel_event(dx_points: i32, dy_points: i32, x: u16, y: u16, continuous: bool) -> [u8; 58] {
    scroll_wheel_event_with_phase(dx_points, dy_points, x, y, continuous, 0, 0, 0)
}

/// Build a 58-byte macOS smooth scroll-wheel event (`0x17`, version 1, kind 11) with full
/// CoreGraphics trackpad `scroll_phase` and `momentum_phase` metadata for native elastic
/// scrolling and inertia.
#[allow(clippy::too_many_arguments)]
pub fn scroll_wheel_event_with_phase(
    dx_points: i32,
    dy_points: i32,
    x: u16,
    y: u16,
    continuous: bool,
    scroll_phase: u32,
    momentum_phase: u32,
    scroll_count: i32,
) -> [u8; 58] {
    const POINTS_PER_LINE: i32 = 10;
    const FLAG_CONTINUOUS: u32 = 0x02;

    let axes = [dx_points, dy_points, 0];
    let mut msg = [0u8; 58];
    msg[0] = cli_msg::INPUT_EVENT_2;
    msg[1] = 0;
    msg[2..4].copy_from_slice(&54u16.to_be_bytes()); // remaining payload bytes
    msg[4..6].copy_from_slice(&1u16.to_be_bytes()); // version
    msg[6..8].copy_from_slice(&11u16.to_be_bytes()); // kind: scroll wheel

    // Line deltas (3 x i16)
    for (i, &pts) in axes.iter().enumerate() {
        let lines = (pts / POINTS_PER_LINE).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let off = 8 + i * 2;
        msg[off..off + 2].copy_from_slice(&lines.to_be_bytes());
    }
    // Fixed-point 16.16 line deltas (3 x i32)
    for (i, &pts) in axes.iter().enumerate() {
        let fixed = (i64::from(pts) * 65_536 / i64::from(POINTS_PER_LINE)) as i32;
        let off = 14 + i * 4;
        msg[off..off + 4].copy_from_slice(&fixed.to_be_bytes());
    }
    // Point deltas (3 x i32)
    for (i, &pts) in axes.iter().enumerate() {
        let off = 26 + i * 4;
        msg[off..off + 4].copy_from_slice(&pts.to_be_bytes());
    }
    msg[38..42].copy_from_slice(&scroll_phase.to_be_bytes());
    msg[42..46].copy_from_slice(&momentum_phase.to_be_bytes());
    msg[46..50].copy_from_slice(&scroll_count.to_be_bytes());
    let flags = if continuous { FLAG_CONTINUOUS } else { 0 };
    msg[50..54].copy_from_slice(&flags.to_be_bytes());
    msg[54..56].copy_from_slice(&x.to_be_bytes());
    msg[56..58].copy_from_slice(&y.to_be_bytes());
    msg
}

/// Build a 36-byte macOS trackpad pinch-to-zoom / magnify gesture event
/// (`0x17`, version 2, kind 3).
pub fn pinch_gesture_event(magnification: f64, x: u16, y: u16, phase: u64) -> [u8; 36] {
    const DEFAULT_MAGNIFY_MASK: u64 = 4;
    let mut msg = [0u8; 36];
    msg[0] = cli_msg::INPUT_EVENT_2;
    msg[1] = 0;
    msg[2..4].copy_from_slice(&32u16.to_be_bytes()); // remaining payload bytes
    msg[4..6].copy_from_slice(&2u16.to_be_bytes()); // version 2 (includes phase + mask)
    msg[6..8].copy_from_slice(&3u16.to_be_bytes()); // kind 3: magnify / pinch
    msg[8..16].copy_from_slice(&magnification.to_be_bytes());
    msg[16..18].copy_from_slice(&x.to_be_bytes());
    msg[18..20].copy_from_slice(&y.to_be_bytes());
    msg[20..28].copy_from_slice(&phase.to_be_bytes());
    msg[28..36].copy_from_slice(&DEFAULT_MAGNIFY_MASK.to_be_bytes());
    msg
}

/// Build a 26-byte Apple `0x17` (`kind = 12`) hardware key event carrying both a fallback X11
/// `keysym` (used by macOS inside Secure Input fields) and a native Carbon `CGKeyCode`.
///
/// The inner 16-byte key payload is AES-128-ECB encrypted under the active session AES key
/// (initial ARD DH MD5 key, updated after `0x44f` rekey).
pub fn v2_key_event(
    session_key: &[u8; 16],
    keysym: u32,
    cg_keycode: u16,
    keyboard_type: u16,
    down: bool,
) -> [u8; 26] {
    let mut plain = [0u8; 16];
    plain[0] = 0xff; // key event present
    plain[1] = u8::from(down);
    plain[2..6].copy_from_slice(&keysym.to_be_bytes());
    // plain[6..10] = 0 (reserved)
    plain[10] = 0x00; // no mouse event
    plain[11] = 0x00;
    plain[12..14].copy_from_slice(&keyboard_type.to_be_bytes());
    plain[14..16].copy_from_slice(&cg_keycode.to_be_bytes());

    let cipher = Aes128::new(GenericArray::from_slice(session_key));
    cipher.encrypt_block(GenericArray::from_mut_slice(&mut plain));

    let mut msg = [0u8; 26];
    msg[0] = cli_msg::INPUT_EVENT_2;
    msg[1] = 0; // no trailing timestamp
    msg[2..4].copy_from_slice(&22u16.to_be_bytes()); // remaining payload bytes
    msg[4..6].copy_from_slice(&1u16.to_be_bytes()); // version
    msg[6..8].copy_from_slice(&12u16.to_be_bytes()); // kind 12: V2 key/mouse event
    msg[8] = 0;
    msg[9] = 0x03; // bit 0: use_keycode | bit 1: modern keycode mode (OS >= 10.15)
    msg[10..26].copy_from_slice(&plain);
    msg
}

/// Parsed `0x455` (`APPLE_KEYBOARD_SOURCE`) rectangle sent by macOS when the active
/// keyboard input source is queried or changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardInputSource {
    pub flags: u32,
    pub input_source_id: String,
}

/// Parse the payload of an Apple `0x455` keyboard input source rectangle (bytes *after* the
/// leading `u16` length).
pub fn parse_keyboard_input_source(payload: &[u8]) -> Result<KeyboardInputSource, RfbError> {
    if payload.len() < 8 {
        return Err(RfbError::Protocol(format!(
            "Apple keyboard input source payload too short ({} bytes)",
            payload.len()
        )));
    }
    let _version = u16::from_be_bytes([payload[0], payload[1]]);
    let flags = u32::from_be_bytes([payload[2], payload[3], payload[4], payload[5]]);
    let str_len = u16::from_be_bytes([payload[6], payload[7]]) as usize;
    let raw = payload.get(8..8 + str_len).ok_or_else(|| {
        RfbError::Protocol(format!(
            "Apple keyboard input source string length {str_len} exceeds payload ({} bytes)",
            payload.len()
        ))
    })?;
    let input_source_id = String::from_utf8_lossy(raw)
        .trim_end_matches('\0')
        .to_string();
    Ok(KeyboardInputSource {
        flags,
        input_source_id,
    })
}

/// Build a `SetKeyboardInputSource` (`0x1a`) client message instructing the remote Mac to switch
/// its active TIS keyboard input source (e.g. `"com.apple.keylayout.Swedish-Pro"`).
pub fn set_keyboard_input_source(source_id: &str) -> Result<Vec<u8>, RfbError> {
    let bytes = source_id.as_bytes();
    if bytes.is_empty() || bytes.len() > 512 {
        return Err(RfbError::Protocol(format!(
            "invalid keyboard input source ID length ({} bytes)",
            bytes.len()
        )));
    }
    let body_len = (4 + bytes.len()) as u16;
    let mut msg = Vec::with_capacity(8 + bytes.len());
    msg.push(cli_msg::SET_KEYBOARD_INPUT_SOURCE);
    msg.push(0);
    msg.extend_from_slice(&body_len.to_be_bytes());
    msg.extend_from_slice(&1u16.to_be_bytes()); // version
    msg.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    msg.extend_from_slice(bytes);
    Ok(msg)
}

/// Swap RFB middle (bit 1) and right (bit 2) button bits for `RFB 003.889`,
/// which maps button bits directly to macOS `CGMouseButton` indices (0=left, 1=right, 2=center).
pub fn map_buttons_for_889(rfb_buttons: u8) -> u8 {
    let left = rfb_buttons & 0x01;
    let middle = (rfb_buttons >> 1) & 0x01;
    let right = (rfb_buttons >> 2) & 0x01;
    let rest = rfb_buttons & !0x07;
    left | (right << 1) | (middle << 2) | rest
}

/// Parsed `AppleDisplayLayout` (`0x451`) metadata.
#[derive(Debug, Clone)]
pub struct AppleDisplayLayout {
    pub fb_width: u32,
    pub fb_height: u32,
    pub current_screen: u32,
    pub flags: u32,
    /// Native backing-pixel density (`1.0` or `2.0`) of the primary/active display.
    pub density: f32,
    pub screens: Vec<RemoteScreen>,
}

impl AppleDisplayLayout {
    /// True when the layout flags indicate a virtual/headless display (bit 0 set).
    pub fn is_virtual_display(&self) -> bool {
        (self.flags & 0x01) != 0
    }
}

/// Parse the payload of an `AppleDisplayLayout` (`0x451`) rectangle (bytes *after* the leading `u16` length).
pub fn parse_display_layout(payload: &[u8]) -> Result<AppleDisplayLayout, RfbError> {
    if payload.len() < 0x14 {
        return Err(RfbError::Protocol(format!(
            "AppleDisplayLayout payload too short ({} bytes)",
            payload.len()
        )));
    }
    let fb_width = u16::from_be_bytes([payload[0x06], payload[0x07]]) as u32;
    let fb_height = u16::from_be_bytes([payload[0x08], payload[0x09]]) as u32;
    let current_screen = u32::from_be_bytes([
        payload[0x0a],
        payload[0x0b],
        payload[0x0c],
        payload[0x0d],
    ]);
    let flags = u32::from_be_bytes([
        payload[0x0e],
        payload[0x0f],
        payload[0x10],
        payload[0x11],
    ]);
    let count = u16::from_be_bytes([payload[0x12], payload[0x13]]) as usize;

    let mut screens = Vec::with_capacity(count.min(32));
    let mut primary_density = 1.0f32;
    for i in 0..count {
        let base = 0x14 + i * 0x38;
        if base + 0x38 > payload.len() {
            break;
        }
        let rec = &payload[base..base + 0x38];
        let raw_density = f64::from_be_bytes([
            rec[0], rec[1], rec[2], rec[3], rec[4], rec[5], rec[6], rec[7],
        ]);
        let id = u32::from_be_bytes([rec[0x10], rec[0x11], rec[0x12], rec[0x13]]);
        // Logical bounds: (top, left, bottom, right) u16 edges in points.
        let l_left = u16::from_be_bytes([rec[0x16], rec[0x17]]);
        let l_right = u16::from_be_bytes([rec[0x1a], rec[0x1b]]);
        let logical_w = l_right.saturating_sub(l_left);
        // Backing bounds: (top, left, bottom, right) u16 edges in framebuffer pixels.
        let top = u16::from_be_bytes([rec[0x1c], rec[0x1d]]);
        let left = u16::from_be_bytes([rec[0x1e], rec[0x1f]]);
        let bottom = u16::from_be_bytes([rec[0x20], rec[0x21]]);
        let right = u16::from_be_bytes([rec[0x22], rec[0x23]]);
        let backing_w = right.saturating_sub(left);
        let rec_flags = u32::from_be_bytes([rec[0x24], rec[0x25], rec[0x26], rec[0x27]]);

        if i == 0 || id == current_screen {
            primary_density = if raw_density >= 0.5 {
                raw_density as f32
            } else if logical_w > 0 && backing_w > 0 {
                (f32::from(backing_w) / f32::from(logical_w)).round().max(1.0)
            } else {
                1.0
            };
        }

        screens.push(RemoteScreen {
            id,
            x: left,
            y: top,
            width: backing_w,
            height: bottom.saturating_sub(top),
            flags: rec_flags,
        });
    }

    Ok(AppleDisplayLayout {
        fb_width,
        fb_height,
        current_screen,
        flags,
        density: primary_density,
        screens,
    })
}

/// Decompress an Apple `0x450` cached cursor payload (`w*h*4` BGRA + `w*h` alpha plane)
/// into a single `w*h*4` BGRA buffer with alpha applied.
pub fn decompress_apple_cursor(w: u32, h: u32, compressed: &[u8]) -> Result<Vec<u8>, RfbError> {
    let pixel_count = (w as usize)
        .checked_mul(h as usize)
        .ok_or_else(|| RfbError::Protocol("cursor dimensions overflow".to_string()))?;
    let expected = pixel_count
        .checked_mul(5)
        .ok_or_else(|| RfbError::Protocol("cursor byte length overflow".to_string()))?;
    if expected > 16 * 1024 * 1024 {
        return Err(RfbError::Protocol(format!(
            "Apple cursor too large ({w}x{h})"
        )));
    }

    let mut stream = Decompress::new(true);
    let mut raw = Vec::with_capacity(expected);
    let mut chunk = [0u8; 8192];
    let mut pos = 0usize;
    loop {
        let before_in = stream.total_in();
        let before_out = stream.total_out();
        let status = stream
            .decompress(&compressed[pos..], &mut chunk, FlushDecompress::Sync)
            .map_err(|e| RfbError::Protocol(format!("cursor zlib inflate failed: {e}")))?;
        let consumed = (stream.total_in() - before_in) as usize;
        let produced = (stream.total_out() - before_out) as usize;
        pos += consumed;
        if produced > 0 {
            if raw.len() + produced > expected + 4096 {
                return Err(RfbError::Protocol("cursor inflate exceeded size".to_string()));
            }
            raw.extend_from_slice(&chunk[..produced]);
        }
        if matches!(status, flate2::Status::StreamEnd) || (consumed == 0 && produced == 0) {
            break;
        }
    }

    let color_bytes = pixel_count * 4;
    if raw.len() < color_bytes {
        return Err(RfbError::Protocol("short Apple cursor payload".to_string()));
    }
    let mut bgra = raw[..color_bytes].to_vec();
    if raw.len() >= expected {
        let alpha_plane = &raw[color_bytes..color_bytes + pixel_count];
        for (px, &a) in bgra.as_chunks_mut::<4>().0.iter_mut().zip(alpha_plane.iter()) {
            px[3] = a;
        }
    } else {
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 0xff;
        }
    }
    Ok(bgra)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_server_init_parses_capabilities_and_name() {
        let mut raw = vec![0u8, 0u8];
        raw.extend_from_slice(&0x0000_0012u32.to_be_bytes());
        let mut caps = [0u8; 16];
        caps[0] = 0xbf;
        caps[2] = 0xe7; // bit for 0x17 is byte 2, bit 7-(23%8)=0 -> 0x01
        raw.extend_from_slice(&caps);
        raw.extend_from_slice(b"Alex's Mac mini\0");

        let parsed = parse_extended_server_init(&raw);
        assert_eq!(parsed.desktop_name, "Alex's Mac mini");
        assert_eq!(parsed.flags, 0x12);
        assert!(parsed.supports_client_msg(0x17));
        assert!(parsed.supports_client_msg(0x00));
    }

    #[test]
    fn button_swap_for_889_swaps_middle_and_right_only() {
        assert_eq!(map_buttons_for_889(0x01), 0x01); // left unchanged
        assert_eq!(map_buttons_for_889(0x02), 0x04); // middle -> bit 2
        assert_eq!(map_buttons_for_889(0x04), 0x02); // right -> bit 1
        assert_eq!(map_buttons_for_889(0x05), 0x03); // left + right -> bits 0 & 1
    }

    #[test]
    fn display_layout_parses_backing_edges_into_screens() {
        let mut payload = vec![0u8; 0x14 + 0x38];
        payload[0x00..0x02].copy_from_slice(&5u16.to_be_bytes());
        payload[0x06..0x08].copy_from_slice(&1920u16.to_be_bytes());
        payload[0x08..0x0a].copy_from_slice(&1080u16.to_be_bytes());
        payload[0x0a..0x0e].copy_from_slice(&0xffff_ffffu32.to_be_bytes());
        payload[0x0e..0x12].copy_from_slice(&4u32.to_be_bytes());
        payload[0x12..0x14].copy_from_slice(&1u16.to_be_bytes());

        let rec = &mut payload[0x14..0x14 + 0x38];
        rec[0x10..0x14].copy_from_slice(&42u32.to_be_bytes());
        rec[0x1c..0x1e].copy_from_slice(&0u16.to_be_bytes()); // top
        rec[0x1e..0x20].copy_from_slice(&0u16.to_be_bytes()); // left
        rec[0x20..0x22].copy_from_slice(&1080u16.to_be_bytes()); // bottom
        rec[0x22..0x24].copy_from_slice(&1920u16.to_be_bytes()); // right
        rec[0x24..0x28].copy_from_slice(&1u32.to_be_bytes());

        let layout = parse_display_layout(&payload).unwrap();
        assert_eq!((layout.fb_width, layout.fb_height), (1920, 1080));
        assert_eq!(layout.screens.len(), 1);
        assert_eq!(layout.screens[0].id, 42);
        assert_eq!((layout.screens[0].width, layout.screens[0].height), (1920, 1080));
    }

    #[test]
    fn pasteboard_text_roundtrips_through_zlib_archive() {
        let msg = build_pasteboard_text(7, "Hej från Blick 🚀").unwrap();
        assert_eq!(msg[0], cli_msg::PASTEBOARD_DATA);
        let uncomp = u32::from_be_bytes([msg[8], msg[9], msg[10], msg[11]]);
        let comp = u32::from_be_bytes([msg[12], msg[13], msg[14], msg[15]]) as usize;
        assert_eq!(msg.len(), 16 + comp);
        let decoded = parse_pasteboard_text(uncomp, &msg[16..]).unwrap();
        assert_eq!(decoded, "Hej från Blick 🚀");
    }

    fn sample_encoded_image(fmt: image::ImageFormat) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(4, 4, |x, y| {
            image::Rgba([(x * 60) as u8, (y * 60) as u8, 200, 255])
        });
        let dyn_img = if matches!(fmt, image::ImageFormat::Jpeg) {
            image::DynamicImage::ImageRgb8(image::DynamicImage::ImageRgba8(img).to_rgb8())
        } else {
            image::DynamicImage::ImageRgba8(img)
        };
        let mut buf = Vec::new();
        dyn_img
            .write_to(&mut std::io::Cursor::new(&mut buf), fmt)
            .unwrap();
        buf
    }

    fn build_multi_flavor_pasteboard(flavors: &[(&[u8], &[u8])]) -> (u32, Vec<u8>) {
        let mut archive = Vec::new();
        archive.extend_from_slice(&(flavors.len() as u32).to_be_bytes());
        for (name, data) in flavors {
            archive.extend_from_slice(&(name.len() as u32).to_be_bytes());
            archive.extend_from_slice(name);
            archive.extend_from_slice(&0u32.to_be_bytes());
            archive.extend_from_slice(&0u32.to_be_bytes());
            archive.extend_from_slice(&(data.len() as u32).to_be_bytes());
            archive.extend_from_slice(data);
        }
        let msg = pack_pasteboard_archive(1, &archive, Compression::fast()).unwrap();
        let uncomp = u32::from_be_bytes([msg[8], msg[9], msg[10], msg[11]]);
        (uncomp, msg[16..].to_vec())
    }

    #[test]
    fn pasteboard_png_roundtrips_without_reencoding() {
        let png = sample_encoded_image(image::ImageFormat::Png);
        let msg = build_pasteboard_content(3, &ClipboardContent::ImagePng(png.clone())).unwrap();
        assert_eq!(msg[0], cli_msg::PASTEBOARD_DATA);
        let uncomp = u32::from_be_bytes([msg[8], msg[9], msg[10], msg[11]]);
        let decoded = parse_pasteboard_content(uncomp, &msg[16..]).unwrap();
        assert_eq!(decoded, ClipboardContent::ImagePng(png));
    }

    #[test]
    fn pasteboard_tiff_jpeg_and_bmp_transcode_to_valid_png() {
        let tiff = sample_encoded_image(image::ImageFormat::Tiff);
        let (uncomp, comp) = build_multi_flavor_pasteboard(&[(TIFF_FLAVOR, &tiff)]);
        match parse_pasteboard_content(uncomp, &comp) {
            Some(ClipboardContent::ImagePng(png)) => {
                assert!(is_valid_png(&png));
                let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
                    .unwrap();
                assert_eq!((decoded.width(), decoded.height()), (4, 4));
            }
            other => panic!("expected ImagePng from TIFF, got {other:?}"),
        }

        let jpeg = sample_encoded_image(image::ImageFormat::Jpeg);
        let (uncomp, comp) = build_multi_flavor_pasteboard(&[(JPEG_FLAVOR, &jpeg)]);
        assert!(matches!(
            parse_pasteboard_content(uncomp, &comp),
            Some(ClipboardContent::ImagePng(ref p)) if is_valid_png(p)
        ));

        let bmp = sample_encoded_image(image::ImageFormat::Bmp);
        let png = transcode_image_to_png(&bmp, ClipboardImageFormat::Bmp).unwrap();
        assert!(is_valid_png(&png));
    }

    #[test]
    fn pasteboard_finder_file_url_prefers_text_over_icon_image() {
        let tiff = sample_encoded_image(image::ImageFormat::Tiff);
        let (uncomp, comp) = build_multi_flavor_pasteboard(&[
            (FILE_URL_FLAVOR, b"file:///Users/alex/report.pdf"),
            (TIFF_FLAVOR, &tiff),
            (UTF8_FLAVOR, b"report.pdf"),
        ]);
        assert_eq!(
            parse_pasteboard_content(uncomp, &comp),
            Some(ClipboardContent::Text("report.pdf".to_string()))
        );
    }

    #[test]
    fn pasteboard_rejects_invalid_and_oversized_images() {
        assert!(build_pasteboard_content(0, &ClipboardContent::ImagePng(b"not-a-png".to_vec())).is_err());
        assert!(transcode_image_to_png(&[], ClipboardImageFormat::Png).is_none());
        let oversized = vec![0u8; MAX_CLIPBOARD_IMAGE_BYTES + 1];
        assert!(transcode_image_to_png(&oversized, ClipboardImageFormat::Png).is_none());
    }

    #[test]
    fn virtual_display_config_matches_exact_descriptor_layout() {
        let mode = compute_virtual_display_mode(1512, 944, 2.0);
        assert_eq!(mode.pixels, (3024, 1888));
        assert_eq!(mode.scaled, (1512, 944));

        // Fractional Windows DPI: 125% stays 1x (no 2.56x oversampling); 150%+ engages 2x Retina.
        let mode_125 = compute_virtual_display_mode(1536, 864, 1.25);
        assert_eq!(mode_125.pixels, (1536, 864));
        assert_eq!(mode_125.scaled, (1536, 864));

        let mode_150 = compute_virtual_display_mode(1440, 900, 1.5);
        assert_eq!(mode_150.pixels, (2880, 1800));
        assert_eq!(mode_150.scaled, (1440, 900));

        let msg = set_display_configuration(mode, true);
        assert_eq!(msg[0], cli_msg::SET_DISPLAY_CONFIGURATION);
        let expected_desc = DESCRIPTOR_HEAD + 5 * MODE_ENTRY;
        assert_eq!(msg.len(), 4 + 8 + expected_desc);
    }

    #[test]
    fn scroll_wheel_phase_and_pinch_gesture_match_wire_layout() {
        let scroll = scroll_wheel_event_with_phase(
            -12,
            24,
            512,
            384,
            true,
            scroll_phase::BEGAN,
            momentum_phase::CONTINUE,
            3,
        );
        assert_eq!(scroll[0], cli_msg::INPUT_EVENT_2);
        assert_eq!(u16::from_be_bytes([scroll[2], scroll[3]]), 54);
        assert_eq!(u16::from_be_bytes([scroll[4], scroll[5]]), 1);
        assert_eq!(u16::from_be_bytes([scroll[6], scroll[7]]), 11);
        assert_eq!(i32::from_be_bytes(scroll[26..30].try_into().unwrap()), -12);
        assert_eq!(i32::from_be_bytes(scroll[30..34].try_into().unwrap()), 24);
        assert_eq!(u32::from_be_bytes(scroll[38..42].try_into().unwrap()), scroll_phase::BEGAN);
        assert_eq!(u32::from_be_bytes(scroll[42..46].try_into().unwrap()), momentum_phase::CONTINUE);
        assert_eq!(i32::from_be_bytes(scroll[46..50].try_into().unwrap()), 3);
        assert_eq!(u32::from_be_bytes(scroll[50..54].try_into().unwrap()), 0x02);
        assert_eq!(u16::from_be_bytes([scroll[54], scroll[55]]), 512);
        assert_eq!(u16::from_be_bytes([scroll[56], scroll[57]]), 384);

        let pinch = pinch_gesture_event(0.15, 640, 400, gesture_phase::CHANGED);
        assert_eq!(pinch[0], cli_msg::INPUT_EVENT_2);
        assert_eq!(u16::from_be_bytes([pinch[2], pinch[3]]), 32);
        assert_eq!(u16::from_be_bytes([pinch[4], pinch[5]]), 2);
        assert_eq!(u16::from_be_bytes([pinch[6], pinch[7]]), 3);
        let mag = f64::from_be_bytes(pinch[8..16].try_into().unwrap());
        assert!((mag - 0.15).abs() < 1e-12);
        assert_eq!(u16::from_be_bytes([pinch[16], pinch[17]]), 640);
        assert_eq!(u16::from_be_bytes([pinch[18], pinch[19]]), 400);
        assert_eq!(u64::from_be_bytes(pinch[20..28].try_into().unwrap()), gesture_phase::CHANGED);
        assert_eq!(u64::from_be_bytes(pinch[28..36].try_into().unwrap()), 4);
    }

    #[test]
    fn v2_key_event_encrypts_hardware_keycode_and_fallback_keysym() {
        use aes::cipher::BlockDecrypt;
        let session_key = [0x42u8; 16];
        let msg = v2_key_event(&session_key, 0x0063, 0x0008, 41, true);
        assert_eq!(msg[0], cli_msg::INPUT_EVENT_2);
        assert_eq!(msg[1], 0);
        assert_eq!(u16::from_be_bytes([msg[2], msg[3]]), 22);
        assert_eq!(u16::from_be_bytes([msg[4], msg[5]]), 1);
        assert_eq!(u16::from_be_bytes([msg[6], msg[7]]), 12);
        assert_eq!(msg[9], 0x03);

        let mut dec = [0u8; 16];
        dec.copy_from_slice(&msg[10..26]);
        let cipher = Aes128::new(GenericArray::from_slice(&session_key));
        cipher.decrypt_block(GenericArray::from_mut_slice(&mut dec));
        assert_eq!(dec[0], 0xff);
        assert_eq!(dec[1], 1);
        assert_eq!(u32::from_be_bytes(dec[2..6].try_into().unwrap()), 0x0063);
        assert_eq!(dec[10], 0x00);
        assert_eq!(u16::from_be_bytes([dec[12], dec[13]]), 41);
        assert_eq!(u16::from_be_bytes([dec[14], dec[15]]), 0x0008);
    }

    #[test]
    fn keyboard_input_source_parses_0x455_and_builds_0x1a() {
        let id = "com.apple.keylayout.Swedish-Pro";
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u16.to_be_bytes());
        payload.extend_from_slice(&0x0000_0005u32.to_be_bytes());
        payload.extend_from_slice(&(id.len() as u16).to_be_bytes());
        payload.extend_from_slice(id.as_bytes());
        let parsed = parse_keyboard_input_source(&payload).unwrap();
        assert_eq!(parsed.flags, 5);
        assert_eq!(parsed.input_source_id, id);

        let wire = set_keyboard_input_source(id).unwrap();
        assert_eq!(wire[0], cli_msg::SET_KEYBOARD_INPUT_SOURCE);
        assert_eq!(u16::from_be_bytes([wire[2], wire[3]]) as usize, 4 + id.len());
        assert_eq!(u16::from_be_bytes([wire[4], wire[5]]), 1);
        assert_eq!(u16::from_be_bytes([wire[6], wire[7]]) as usize, id.len());
        assert_eq!(&wire[8..], id.as_bytes());
        assert!(set_keyboard_input_source("").is_err());
    }

    #[test]
    fn change_session_visibility_encodes_curtain_hide_show_and_limits() {
        let hide_msg = change_session_visibility(true, Some("Underhåll pågår")).unwrap();
        let utf8 = "Underhåll pågår".as_bytes();
        assert_eq!(hide_msg[0], cli_msg::CHANGE_SESSION_VISIBILITY);
        assert_eq!(hide_msg[1], 0);
        assert_eq!(u16::from_be_bytes([hide_msg[2], hide_msg[3]]), 0);
        assert_eq!(
            u16::from_be_bytes([hide_msg[4], hide_msg[5]]) as usize,
            utf8.len()
        );
        assert_eq!(&hide_msg[6..], utf8);

        let show_msg = change_session_visibility(false, Some("ignored")).unwrap();
        assert_eq!(show_msg, [cli_msg::CHANGE_SESSION_VISIBILITY, 0, 0, 1, 0, 0]);

        let too_long = "x".repeat(MAX_CURTAIN_MESSAGE_BYTES + 1);
        assert!(change_session_visibility(true, Some(&too_long)).is_err());
    }

    #[test]
    fn set_display_configurations_encodes_dual_displays_and_hdr_flags() {
        let m1 = VirtualDisplayMode {
            pixels: (2880, 1800),
            scaled: (1440, 900),
        };
        let m2 = VirtualDisplayMode {
            pixels: (2560, 1440),
            scaled: (1280, 720),
        };
        let msg = set_display_configurations(
            &[
                VirtualDisplaySpec {
                    mode: m1,
                    hdr: true,
                },
                VirtualDisplaySpec {
                    mode: m2,
                    hdr: false,
                },
            ],
            true,
        );
        assert_eq!(msg[0], cli_msg::SET_DISPLAY_CONFIGURATION);
        let body_len = u16::from_be_bytes([msg[2], msg[3]]) as usize;
        assert_eq!(body_len, msg.len() - 4);
        assert_eq!(u16::from_be_bytes([msg[4], msg[5]]), 1); // version
        assert_eq!(u16::from_be_bytes([msg[6], msg[7]]), 2); // display_count = 2

        let desc_len = DESCRIPTOR_HEAD + 5 * MODE_ENTRY;
        assert_eq!(body_len, 8 + desc_len * 2);

        // Display 1: HDR flag bit 0 set in mode_flags (offset 0x18 inside first mode entry).
        let d1_start = 12;
        assert!(msg[d1_start + 2..d1_start + 0x7a].starts_with(b"Screen Sharing Virtual Display 1"));
        let d1_mode0_flags_off = d1_start + DESCRIPTOR_HEAD + 0x18;
        assert_eq!(
            u32::from_be_bytes(msg[d1_mode0_flags_off..d1_mode0_flags_off + 4].try_into().unwrap()),
            DISPLAY_MODE_FLAG_HDR
        );

        // Display 2: SDR mode_flags = 0.
        let d2_start = d1_start + desc_len;
        assert!(msg[d2_start + 2..d2_start + 0x7a].starts_with(b"Screen Sharing Virtual Display 2"));
        let d2_mode0_flags_off = d2_start + DESCRIPTOR_HEAD + 0x18;
        assert_eq!(
            u32::from_be_bytes(msg[d2_mode0_flags_off..d2_mode0_flags_off + 4].try_into().unwrap()),
            0
        );
    }

    #[test]
    fn modify_session_v2_encodes_exact_18_byte_wire_layout() {
        let pkt = modify_session_v2(0x1, 0x0000_0002, 42);
        assert_eq!(pkt[0], cli_msg::MODIFY_SESSION);
        assert_eq!(u16::from_be_bytes([pkt[2], pkt[3]]), 14);
        assert_eq!(u16::from_be_bytes([pkt[4], pkt[5]]), 2);
        assert_eq!(u32::from_be_bytes([pkt[6], pkt[7], pkt[8], pkt[9]]), 1);
        assert_eq!(u32::from_be_bytes([pkt[10], pkt[11], pkt[12], pkt[13]]), 2);
        assert_eq!(u32::from_be_bytes([pkt[14], pkt[15], pkt[16], pkt[17]]), 42);
    }

    #[test]
    fn hid_report_encodes_exact_little_endian_header_and_payload() {
        let report = [0x01u8, 0x02, 0x03, 0x04];
        let pkt = build_hid_report(7, &report).unwrap();
        assert_eq!(pkt.len(), 24);
        assert_eq!(pkt[0], cli_msg::HID_REPORT);
        assert_eq!(u16::from_le_bytes([pkt[2], pkt[3]]), 20);
        assert_eq!(u16::from_le_bytes([pkt[4], pkt[5]]), 1);
        assert_eq!(u32::from_le_bytes([pkt[14], pkt[15], pkt[16], pkt[17]]), 7);
        assert_eq!(u16::from_le_bytes([pkt[18], pkt[19]]), 4);
        assert_eq!(&pkt[20..], &report);
        assert!(build_hid_report(0, &[]).is_err());
    }

    #[test]
    fn assist_cursor_encodes_exact_16_byte_wire_layout() {
        let show = assist_cursor(true, 640, 360, 0);
        assert_eq!(show[0], cli_msg::ASSIST_CURSOR);
        assert_eq!(u16::from_be_bytes([show[2], show[3]]), 12);
        assert_eq!(u16::from_be_bytes([show[4], show[5]]), 1);
        assert_eq!(show[6], 1);
        assert_eq!(u16::from_be_bytes([show[8], show[9]]), 640);
        assert_eq!(u16::from_be_bytes([show[10], show[11]]), 360);
        assert_eq!(u32::from_be_bytes([show[12], show[13], show[14], show[15]]), 0);

        let hide = assist_cursor(false, 640, 360, 0);
        assert_eq!(hide[6], 0);
    }

    #[test]
    fn drag_and_drop_wire_messages_roundtrip_and_decode_urls() {
        assert_eq!(
            path_to_file_url(std::path::Path::new("/Users/alex/My Report #1.pdf")),
            "file:///Users/alex/My%20Report%20%231.pdf"
        );
        assert_eq!(
            path_to_file_url(std::path::Path::new(r"C:\Users\alex\Åäö file.txt")),
            "file:///C:/Users/alex/%C3%85%C3%A4%C3%B6%20file.txt"
        );
        assert_eq!(
            file_url_to_posix_path("file://localhost/Users/alex/My%20Folder/").as_deref(),
            Some("/Users/alex/My Folder")
        );
        assert_eq!(
            file_url_to_posix_path("file:///Users/alex/%C3%85%C3%A4%C3%B6.txt").as_deref(),
            Some("/Users/alex/Åäö.txt")
        );

        let query = build_drag_event(42);
        assert_eq!(query, [cli_msg::DRAG_EVENT, 0, 0, 0, 0, 0, 0, 42]);

        let cancel = build_drop_event_cancel(42);
        assert_eq!(cancel[0], cli_msg::DROP_EVENT);
        assert_eq!(u32::from_be_bytes(cancel[4..8].try_into().unwrap()), 42);
        assert_eq!(u32::from_be_bytes(cancel[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_be_bytes(cancel[12..16].try_into().unwrap()), 0);

        let urls = vec![
            "file:///Users/alex/First%20File.txt".to_string(),
            "file:///Users/alex/Folder/".to_string(),
        ];
        let drop_msg = build_drop_event_file_urls(7, &urls).unwrap();
        assert_eq!(drop_msg[0], cli_msg::DROP_EVENT);
        assert_eq!(u32::from_be_bytes(drop_msg[4..8].try_into().unwrap()), 7);
        let uncomp = u32::from_be_bytes(drop_msg[8..12].try_into().unwrap());
        let comp = u32::from_be_bytes(drop_msg[12..16].try_into().unwrap()) as usize;
        assert_eq!(drop_msg.len(), 16 + comp);

        // ServerSentDrag (0x20) uses the exact same archive layout.
        let parsed = parse_server_sent_drag(7, uncomp, &drop_msg[16..]).unwrap();
        assert_eq!(parsed.session_id, 7);
        assert_eq!(
            parsed.file_paths,
            vec!["/Users/alex/First File.txt", "/Users/alex/Folder"]
        );

        // Empty 0x20 signals drag ended.
        let ended = parse_server_sent_drag(7, 0, &[]).unwrap();
        assert!(ended.file_paths.is_empty());

        // 0x1e destination path parsing.
        assert_eq!(
            parse_file_drop_destination(b"/Users/alex/Documents\0").as_deref(),
            Some("/Users/alex/Documents")
        );
        assert!(parse_file_drop_destination(b"").is_none());
    }
}
