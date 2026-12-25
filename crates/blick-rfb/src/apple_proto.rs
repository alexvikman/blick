//! Apple `RFB 003.889` protocol messages and metadata parsers:
//! - Extended `ServerInit` (capability bitmap + UTF-8 desktop name)
//! - Cleartext setup prelude (`ViewerInfo`, `SetMode`, `SetEncryption`)
//! - `AutoFrameBufferUpdate` (`0x09`) continuous push arming
//! - `SetDisplay` (`0x0d`) & `AppleDisplayLayout` (`0x451`) multi-display control
//! - `SetServerScaling` (`0x08`)
//! - Smooth scroll-wheel event (`0x17`, kind 11)
//! - Cached cursor shape decoding (`0x450`)

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress};

use crate::RfbError;
use crate::framebuffer::RemoteScreen;

/// Server message types specific to Apple `RFB 003.889`.
pub mod srv_msg {
    pub const MISC_STATUS: u8 = 0x14;
    pub const PASTEBOARD_DATA: u8 = 0x1f;
    pub const SERVER_SENT_DRAG: u8 = 0x20;
    pub const USER_REQUEST: u8 = 0x23;
}

/// Client message types specific to Apple `RFB 003.889`.
pub mod cli_msg {
    pub const SET_SERVER_SCALING: u8 = 0x08;
    pub const AUTO_FB_UPDATE: u8 = 0x09;
    pub const SET_MODE: u8 = 0x0a;
    pub const PASTEBOARD_FETCH: u8 = 0x0b;
    pub const SET_DISPLAY: u8 = 0x0d;
    pub const SET_ENCRYPTION: u8 = 0x12;
    pub const AUTO_PASTEBOARD: u8 = 0x15;
    pub const INPUT_EVENT_2: u8 = 0x17;
    pub const SET_DISPLAY_CONFIGURATION: u8 = 0x1d;
    pub const PASTEBOARD_DATA: u8 = 0x1f;
    pub const VIEWER_INFO: u8 = 0x21;
}

/// Virtual display mode requested via `SetDisplayConfiguration` (`0x1d`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDisplayMode {
    /// Backing framebuffer resolution in pixels (e.g. `2880x1800` at 2x).
    pub pixels: (u16, u16),
    /// Logical macOS desktop resolution in points (e.g. `1440x900`).
    pub scaled: (u16, u16),
}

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
/// minimum 800x600 points, even backing dimensions, and the 3840x2160 backing ceiling.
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

    let mut body = Vec::with_capacity(8 + descriptor_len);
    body.extend_from_slice(&1u16.to_be_bytes()); // version
    body.extend_from_slice(&1u16.to_be_bytes()); // display_count = 1
    body.extend_from_slice(&0u32.to_be_bytes()); // flags

    let mut desc = Vec::with_capacity(descriptor_len);
    desc.extend_from_slice(&(descriptor_len as u16).to_be_bytes());
    desc.extend_from_slice(b"Screen Sharing Virtual Display");
    desc.resize(0x7a, 0); // 120-byte NUL-padded UTF-8 display name
    desc.extend_from_slice(&u32::from(dynamic).to_be_bytes()); // display_flags (bit 0 = dynamic)
    desc.extend_from_slice(&0u32.to_be_bytes()); // display_type

    let all_modes = [mode, PRESETS[0], PRESETS[1], PRESETS[2], PRESETS[3]];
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

    for m in all_modes {
        for v in [m.pixels.0, m.pixels.1, m.scaled.0, m.scaled.1] {
            desc.extend_from_slice(&u32::from(v).to_be_bytes());
        }
        desc.extend_from_slice(&VIRTUAL_DISPLAY_HZ.to_be_bytes());
        desc.extend_from_slice(&0u32.to_be_bytes()); // mode flags
    }
    debug_assert_eq!(desc.len(), descriptor_len);
    body.extend_from_slice(&desc);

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
const MAX_CLIPBOARD_TEXT_BYTES: usize = 2 * 1024 * 1024;
const MAX_PASTEBOARD_ARCHIVE_BYTES: usize = 32 * 1024 * 1024;

/// Pack UTF-8 text into a zlib-compressed Apple `0x1f` pasteboard message.
pub fn build_pasteboard_text(session_id: u32, text: &str) -> Result<Vec<u8>, RfbError> {
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(RfbError::Protocol("clipboard text exceeds 2 MiB limit".to_string()));
    }
    let archive = if text.is_empty() {
        0u32.to_be_bytes().to_vec()
    } else {
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(24 + UTF8_FLAVOR.len() + bytes.len());
        out.extend_from_slice(&1u32.to_be_bytes()); // flavor_count
        out.extend_from_slice(&(UTF8_FLAVOR.len() as u32).to_be_bytes());
        out.extend_from_slice(UTF8_FLAVOR);
        out.extend_from_slice(&0u32.to_be_bytes()); // reserved
        out.extend_from_slice(&0u32.to_be_bytes()); // tag_count
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
        out
    };

    let mut comp = Compress::new(Compression::best(), true);
    let mut compressed = Vec::with_capacity(archive.len().min(64 * 1024) + 64);
    let mut chunk = [0u8; 8192];
    let mut in_pos = 0usize;
    loop {
        let before_in = comp.total_in();
        let before_out = comp.total_out();
        let status = comp
            .compress(&archive[in_pos..], &mut chunk, FlushCompress::Sync)
            .map_err(|e| RfbError::Protocol(format!("pasteboard deflate failed: {e}")))?;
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
    msg.extend_from_slice(&[cli_msg::PASTEBOARD_DATA, 0, 0, 0]);
    msg.extend_from_slice(&session_id.to_be_bytes());
    msg.extend_from_slice(&(archive.len() as u32).to_be_bytes());
    msg.extend_from_slice(&(compressed.len() as u32).to_be_bytes());
    msg.extend_from_slice(&compressed);
    Ok(msg)
}

/// Inflate an inbound Apple `0x1f` pasteboard archive and extract the first
/// `public.utf8-plain-text` flavor, if present.
pub fn parse_pasteboard_text(declared_uncompressed: u32, compressed: &[u8]) -> Option<String> {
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

    let mut idx = 0usize;
    let read_u32 = |buf: &[u8], off: &mut usize| -> Option<u32> {
        let s = buf.get(*off..*off + 4)?;
        *off += 4;
        Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    };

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
            if name == UTF8_FLAVOR && data_len <= MAX_CLIPBOARD_TEXT_BYTES {
                return String::from_utf8(data.to_vec()).ok();
            }
        }
    }
    None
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
    // 32-byte server-message capability bitmap (enables MiscStatus & standard notifications)
    msg[34] = 0xb0;
    msg[36] = 0x0c;
    msg[37] = 0x03;
    msg[38] = 0x90;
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

/// Build a 58-byte macOS smooth scroll-wheel event (`0x17`, version 1, kind 11).
///
/// Positive `dx` scrolls left and positive `dy` scrolls up (matching `CGEvent` coordinates).
pub fn scroll_wheel_event(dx_points: i32, dy_points: i32, x: u16, y: u16, continuous: bool) -> [u8; 58] {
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
    // scroll phase (38..42), momentum phase (42..46), scroll count (46..50) = 0
    let flags = if continuous { FLAG_CONTINUOUS } else { 0 };
    msg[50..54].copy_from_slice(&flags.to_be_bytes());
    msg[54..56].copy_from_slice(&x.to_be_bytes());
    msg[56..58].copy_from_slice(&y.to_be_bytes());
    msg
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

    #[test]
    fn virtual_display_config_matches_exact_descriptor_layout() {
        let mode = compute_virtual_display_mode(1512, 944, 2.0);
        assert_eq!(mode.pixels, (3024, 1888));
        assert_eq!(mode.scaled, (1512, 944));

        let msg = set_display_configuration(mode, true);
        assert_eq!(msg[0], cli_msg::SET_DISPLAY_CONFIGURATION);
        let expected_desc = DESCRIPTOR_HEAD + 5 * MODE_ENTRY;
        assert_eq!(msg.len(), 4 + 8 + expected_desc);
    }
}
