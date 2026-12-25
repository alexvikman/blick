//! Apple `RFB 003.889` protocol messages and metadata parsers:
//! - Extended `ServerInit` (capability bitmap + UTF-8 desktop name)
//! - Cleartext setup prelude (`ViewerInfo`, `SetMode`, `SetEncryption`)
//! - `AutoFrameBufferUpdate` (`0x09`) continuous push arming
//! - `SetDisplay` (`0x0d`) & `AppleDisplayLayout` (`0x451`) multi-display control
//! - `SetServerScaling` (`0x08`)
//! - Smooth scroll-wheel event (`0x17`, kind 11)
//! - Cached cursor shape decoding (`0x450`)

use flate2::{Decompress, FlushDecompress};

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
    pub const SET_DISPLAY: u8 = 0x0d;
    pub const SET_ENCRYPTION: u8 = 0x12;
    pub const AUTO_PASTEBOARD: u8 = 0x15;
    pub const INPUT_EVENT_2: u8 = 0x17;
    pub const VIEWER_INFO: u8 = 0x21;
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
    pub screens: Vec<RemoteScreen>,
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
    for i in 0..count {
        let base = 0x14 + i * 0x38;
        if base + 0x38 > payload.len() {
            break;
        }
        let rec = &payload[base..base + 0x38];
        let id = u32::from_be_bytes([rec[0x10], rec[0x11], rec[0x12], rec[0x13]]);
        // Backing bounds: (top, left, bottom, right) u16 edges in framebuffer pixels.
        let top = u16::from_be_bytes([rec[0x1c], rec[0x1d]]);
        let left = u16::from_be_bytes([rec[0x1e], rec[0x1f]]);
        let bottom = u16::from_be_bytes([rec[0x20], rec[0x21]]);
        let right = u16::from_be_bytes([rec[0x22], rec[0x23]]);
        let rec_flags = u32::from_be_bytes([rec[0x24], rec[0x25], rec[0x26], rec[0x27]]);

        screens.push(RemoteScreen {
            id,
            x: left,
            y: top,
            width: right.saturating_sub(left),
            height: bottom.saturating_sub(top),
            flags: rec_flags,
        });
    }

    Ok(AppleDisplayLayout {
        fb_width,
        fb_height,
        current_screen,
        flags,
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
}
