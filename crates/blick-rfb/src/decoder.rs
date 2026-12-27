//! RFB rectangle decoders: Raw, CopyRect, RRE, Hextile, Zlib, ZRLE, Tight (+JPEG),
//! 16-bit RGB565 fallback, Apple `0x3f3` Adaptive 8x8 DCT codec, Apple `0x3ea` RGB555 zlib,
//! Apple `0x450` cached cursors, Apple `0x451` display layouts, RichCursor, CursorWithAlpha,
//! DesktopSize, and ExtendedDesktopSize.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use flate2::{Decompress, FlushDecompress};
use image::ImageFormat;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt};
use tracing::debug;

use crate::RfbError;
use crate::apple_adaptive::AppleAdaptiveDecoder;
use crate::apple_proto::{
    KeyboardInputSource, decompress_apple_cursor, parse_display_layout, parse_keyboard_input_source,
};
use crate::framebuffer::{Framebuffer, RemoteScreen, rgb565_le_to_bgra};

/// RFB encoding identifiers (RFC 6143 + Tight + Apple `003.889` + Extended pseudo-encodings).
pub mod enc {
    pub const RAW: i32 = 0;
    pub const COPY_RECT: i32 = 1;
    pub const RRE: i32 = 2;
    pub const HEXTILE: i32 = 5;
    pub const ZLIB: i32 = 6;
    pub const TIGHT: i32 = 7;
    pub const ZRLE: i32 = 16;

    // Apple RFB 003.889 encodings & metadata rectangles
    pub const APPLE_ZLIB_1BIT: i32 = 0x3e8; // 1000
    pub const APPLE_ZLIB_4BIT_GRAY: i32 = 0x3e9; // 1001
    pub const APPLE_ZLIB_RGB555: i32 = 0x3ea; // 1002
    pub const APPLE_MEDIA_STREAM: i32 = 0x3f2; // 1010
    pub const APPLE_ADAPTIVE: i32 = 0x3f3; // 1011
    pub const APPLE_CURSOR_POS: i32 = 0x44c; // 1100
    pub const APPLE_DISPLAY_INFO: i32 = 0x44d; // 1101
    pub const APPLE_REKEY: i32 = 0x44f; // 1103
    pub const APPLE_CURSOR_CACHE: i32 = 0x450; // 1104
    pub const APPLE_DISPLAY_LAYOUT: i32 = 0x451; // 1105
    pub const APPLE_VENDOR_KEYSYMS: i32 = 0x453; // 1107
    pub const APPLE_KEYBOARD_SOURCE: i32 = 0x455; // 1109

    pub const JPEG_QUALITY_BASE: i32 = -32; // -32 (lowest) .. -23 (highest, level 9)
    pub const COMPRESSION_LEVEL_BASE: i32 = -256; // -256 (0) .. -247 (9)

    pub const RICH_CURSOR: i32 = -239;
    pub const LAST_RECT: i32 = -224;
    pub const DESKTOP_SIZE: i32 = -223;
    pub const QEMU_EXTENDED_KEY_EVENT: i32 = -258;
    pub const EXTENDED_CLIPBOARD: i32 = -307;
    pub const EXTENDED_DESKTOP_SIZE: i32 = -308;
    pub const FENCE: i32 = -312;
    pub const CONTINUOUS_UPDATES: i32 = -313;
    pub const CURSOR_WITH_ALPHA: i32 = -314;
}

/// Negotiated wire pixel format for standard RFB pixel encodings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PixelFormatMode {
    /// 32-bit little-endian BGRX (`[B, G, R, X]`).
    #[default]
    Bgrx32,
    /// 16-bit little-endian RGB565 (half the wire bandwidth on plain RFB 3.8).
    Rgb565Le16,
}

impl PixelFormatMode {
    #[inline]
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgrx32 => 4,
            Self::Rgb565Le16 => 2,
        }
    }
}

/// Decoded rectangle header from a `FramebufferUpdate` message.
#[derive(Debug, Clone, Copy)]
pub struct RectHeader {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
    pub encoding: i32,
}

/// Side effect returned from [`DecoderState::decode_rect`].
#[derive(Debug, Clone, PartialEq)]
pub enum RectOutcome {
    /// Normal rectangle decoded; continue processing remaining rectangles in this update.
    Continue,
    /// `LastRect` marker reached; stop processing this update immediately.
    StopRects,
    /// `AppleDisplayLayout` (`0x451`) updated display geometry; caller must re-arm `AutoFrameBufferUpdate`.
    DisplayLayout {
        fb_width: u32,
        fb_height: u32,
        current_screen: u32,
        is_virtual: bool,
        density: f32,
    },
    /// `AppleMediaStream` (`1010` / `0x3f2`) control reply for High Performance SRTP media.
    MediaReply(crate::apple_media::MediaReply),
    /// `AppleKeyboardSource` (`0x455`) reported the remote Mac's active TIS keyboard layout.
    KeyboardInputSource(KeyboardInputSource),
}

struct CachedAppleCursor {
    width: u32,
    height: u32,
    hotspot_x: u32,
    hotspot_y: u32,
    bgra: Vec<u8>,
}

/// Hard safety limit for a single compressed/uncompressed RFB rectangle payload (64 MiB).
const MAX_RECT_PAYLOAD: usize = 64 * 1024 * 1024;

/// Persistent decompression and codec state across framebuffer update rectangles in a single RFB session.
pub struct DecoderState {
    pixel_format: PixelFormatMode,
    zlib_stream: Decompress,
    zrle_stream: Decompress,
    apple_555_stream: Decompress,
    tight_streams: [Decompress; 4],
    apple_adaptive: AppleAdaptiveDecoder,
    cursor_cache: HashMap<u32, CachedAppleCursor>,
    scratch_in: Vec<u8>,
    scratch_out: Vec<u8>,
    last_wire_bytes: u64,
    last_detail: &'static str,
    last_wrote_pixels: bool,
    last_read_us: u64,
    last_decode_us: u64,
    last_blit_us: u64,
}

impl Default for DecoderState {
    fn default() -> Self {
        Self::new(PixelFormatMode::Bgrx32)
    }
}

impl DecoderState {
    pub fn new(pixel_format: PixelFormatMode) -> Self {
        Self {
            pixel_format,
            zlib_stream: Decompress::new(true),
            zrle_stream: Decompress::new(true),
            apple_555_stream: Decompress::new(true),
            tight_streams: [
                Decompress::new(true),
                Decompress::new(true),
                Decompress::new(true),
                Decompress::new(true),
            ],
            apple_adaptive: AppleAdaptiveDecoder::new(),
            cursor_cache: HashMap::new(),
            scratch_in: Vec::new(),
            scratch_out: Vec::new(),
            last_wire_bytes: 0,
            last_detail: "",
            last_wrote_pixels: false,
            last_read_us: 0,
            last_decode_us: 0,
            last_blit_us: 0,
        }
    }

    /// Compressed/wire bytes consumed by the most recent [`Self::decode_rect`] call.
    pub fn last_wire_bytes(&self) -> u64 {
        self.last_wire_bytes
    }

    /// Sub-encoding detail string from the most recent [`Self::decode_rect`] call (e.g. `"full"`/`"partial"`).
    pub fn last_detail(&self) -> &'static str {
        self.last_detail
    }

    /// Whether the most recent [`Self::decode_rect`] call actually wrote pixels into the framebuffer.
    pub fn last_wrote_pixels(&self) -> bool {
        self.last_wrote_pixels
    }

    /// Split timing `(read_us, decode_us, blit_us)` from the most recent [`Self::decode_rect`] call.
    pub fn last_stage_us(&self) -> (u64, u64, u64) {
        (self.last_read_us, self.last_decode_us, self.last_blit_us)
    }

    /// Decode a single rectangle from `reader` into `fb`.
    /// Network reads happen completely lock-free; `fb` is locked only for synchronous blitting.
    pub async fn decode_rect<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        rect: RectHeader,
    ) -> Result<RectOutcome, RfbError> {
        self.last_wire_bytes = 0;
        self.last_detail = "";
        self.last_wrote_pixels = false;
        self.last_read_us = 0;
        self.last_decode_us = 0;
        self.last_blit_us = 0;
        let (x, y, w, h) = (rect.x, rect.y, rect.w, rect.h);
        match rect.encoding {
            enc::LAST_RECT => Ok(RectOutcome::StopRects),
            enc::RAW => {
                self.decode_raw(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                self.last_wrote_pixels = w > 0 && h > 0;
                Ok(RectOutcome::Continue)
            }
            enc::COPY_RECT => {
                let src_x = reader.read_u16().await? as u32;
                let src_y = reader.read_u16().await? as u32;
                fb.lock()
                    .copy_rect(src_x, src_y, x as u32, y as u32, w as u32, h as u32);
                self.last_wrote_pixels = w > 0 && h > 0;
                Ok(RectOutcome::Continue)
            }
            enc::RRE => {
                self.decode_rre(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                self.last_wrote_pixels = w > 0 && h > 0;
                Ok(RectOutcome::Continue)
            }
            enc::HEXTILE => {
                self.decode_hextile(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                self.last_wrote_pixels = w > 0 && h > 0;
                Ok(RectOutcome::Continue)
            }
            enc::ZLIB => {
                self.decode_zlib(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                self.last_wrote_pixels = w > 0 && h > 0;
                Ok(RectOutcome::Continue)
            }
            enc::ZRLE => {
                self.decode_zrle(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                self.last_wrote_pixels = w > 0 && h > 0;
                Ok(RectOutcome::Continue)
            }
            enc::TIGHT => {
                self.decode_tight(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                self.last_wrote_pixels = w > 0 && h > 0;
                Ok(RectOutcome::Continue)
            }
            enc::APPLE_MEDIA_STREAM => {
                let len = reader.read_u16().await? as usize;
                let mut payload = vec![0u8; len];
                reader.read_exact(&mut payload).await?;
                let reply = crate::apple_media::parse_media_reply(&payload)?;
                Ok(RectOutcome::MediaReply(reply))
            }
            enc::APPLE_ADAPTIVE => {
                self.decode_apple_adaptive(reader, fb, x, y, w, h).await?;
                Ok(RectOutcome::Continue)
            }
            enc::APPLE_ZLIB_RGB555 => {
                self.decode_apple_rgb555(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                self.last_wrote_pixels = w > 0 && h > 0;
                Ok(RectOutcome::Continue)
            }
            enc::APPLE_CURSOR_POS => Ok(RectOutcome::Continue),
            enc::APPLE_DISPLAY_INFO => {
                let mut hdr = [0u8; 10];
                reader.read_exact(&mut hdr).await?;
                let count = u16::from_be_bytes([hdr[2], hdr[3]]) as usize;
                let skip_len = count.checked_mul(0x1c).ok_or_else(|| {
                    RfbError::Protocol("Apple display info count overflow".to_string())
                })?;
                if skip_len > 64 * 1024 {
                    return Err(RfbError::Protocol(format!(
                        "Apple display info payload too large ({skip_len} bytes)"
                    )));
                }
                let mut skip = vec![0u8; skip_len];
                reader.read_exact(&mut skip).await?;
                Ok(RectOutcome::Continue)
            }
            enc::APPLE_CURSOR_CACHE => {
                self.decode_apple_cursor(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                Ok(RectOutcome::Continue)
            }
            enc::APPLE_DISPLAY_LAYOUT => {
                let payload_len = reader.read_u16().await? as usize;
                let mut payload = vec![0u8; payload_len];
                reader.read_exact(&mut payload).await?;
                let layout = parse_display_layout(&payload)?;
                let is_virtual = layout.is_virtual_display();
                let density = layout.density;
                let current_screen = layout.current_screen;
                let mut guard = fb.lock();
                if layout.fb_width > 0 && layout.fb_height > 0 {
                    guard.resize(layout.fb_width, layout.fb_height);
                }
                guard.set_screens(layout.screens);
                Ok(RectOutcome::DisplayLayout {
                    fb_width: guard.width(),
                    fb_height: guard.height(),
                    current_screen,
                    is_virtual,
                    density,
                })
            }
            enc::APPLE_VENDOR_KEYSYMS => {
                let len = reader.read_u16().await? as usize;
                let mut skip = vec![0u8; len];
                reader.read_exact(&mut skip).await?;
                Ok(RectOutcome::Continue)
            }
            enc::APPLE_KEYBOARD_SOURCE => {
                let len = reader.read_u16().await? as usize;
                let mut payload = vec![0u8; len];
                reader.read_exact(&mut payload).await?;
                let src = parse_keyboard_input_source(&payload)?;
                Ok(RectOutcome::KeyboardInputSource(src))
            }
            enc::APPLE_REKEY => Err(RfbError::Protocol(
                "unexpected mid-session 0x44f rekey".to_string(),
            )),
            enc::DESKTOP_SIZE => {
                fb.lock().resize(w as u32, h as u32);
                Ok(RectOutcome::Continue)
            }
            enc::EXTENDED_DESKTOP_SIZE => {
                self.decode_extended_desktop_size(reader, fb, w as u32, h as u32)
                    .await?;
                Ok(RectOutcome::Continue)
            }
            enc::RICH_CURSOR => {
                self.decode_rich_cursor(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                Ok(RectOutcome::Continue)
            }
            enc::CURSOR_WITH_ALPHA => {
                self.decode_cursor_with_alpha(reader, fb, x as u32, y as u32, w as u32, h as u32)
                    .await?;
                Ok(RectOutcome::Continue)
            }
            enc::QEMU_EXTENDED_KEY_EVENT
            | enc::EXTENDED_CLIPBOARD
            | enc::FENCE
            | enc::CONTINUOUS_UPDATES => Ok(RectOutcome::Continue),
            other => Err(RfbError::UnsupportedEncoding(other)),
        }
    }

    async fn decode_apple_adaptive<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
    ) -> Result<(), RfbError> {
        let t_read = Instant::now();
        let body_len = reader.read_u32().await? as usize;
        if body_len > MAX_RECT_PAYLOAD {
            return Err(RfbError::Protocol(format!(
                "0x3f3 adaptive rectangle too large ({body_len} bytes)"
            )));
        }
        self.scratch_in.resize(body_len, 0);
        reader.read_exact(&mut self.scratch_in).await?;
        self.last_read_us = t_read.elapsed().as_micros() as u64;
        self.last_wire_bytes = (body_len as u64) + 4;
        self.last_detail = match self.scratch_in.first().copied() {
            Some(0) => "full",
            Some(1) => "partial",
            Some(2) => "tables",
            _ => "other",
        };
        let (fb_w, fb_h) = {
            let guard = fb.lock();
            (guard.width() as usize, guard.height() as usize)
        };
        let t_dec = Instant::now();
        let blit = self
            .apple_adaptive
            .decode_lockfree(fb_w, fb_h, x, y, w, h, &self.scratch_in)?;
        self.last_decode_us = t_dec.elapsed().as_micros() as u64;
        self.last_wrote_pixels = blit.has_pixels();
        if self.last_wrote_pixels {
            let t_blit = Instant::now();
            let mut guard = fb.lock();
            self.apple_adaptive.blit_to_fb(&blit, &mut guard);
            self.last_blit_us = t_blit.elapsed().as_micros() as u64;
        }
        Ok(())
    }

    async fn decode_apple_rgb555<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<(), RfbError> {
        let comp_len = reader.read_u32().await? as usize;
        if comp_len > MAX_RECT_PAYLOAD {
            return Err(RfbError::Protocol(format!(
                "0x3ea RGB555 rectangle too large ({comp_len} bytes)"
            )));
        }
        let expected = checked_pixel_bytes(w, h, 2)?;
        self.scratch_in.resize(comp_len, 0);
        reader.read_exact(&mut self.scratch_in).await?;
        self.last_wire_bytes = (comp_len as u64) + 4;

        self.scratch_out.clear();
        inflate_exact(
            &mut self.apple_555_stream,
            &self.scratch_in,
            &mut self.scratch_out,
            Some(expected),
        )?;
        if self.scratch_out.len() < expected {
            return Err(RfbError::Protocol("short 0x3ea RGB555 zlib stream".to_string()));
        }
        fb.lock().blit_rgb555_be(x, y, w, h, &self.scratch_out[..expected]);
        Ok(())
    }

    async fn decode_apple_cursor<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        hot_x: u32,
        hot_y: u32,
        w: u32,
        h: u32,
    ) -> Result<(), RfbError> {
        let cursor_id = reader.read_u32().await?;
        let comp_len = reader.read_u32().await? as usize;
        if comp_len > 16 * 1024 * 1024 {
            return Err(RfbError::Protocol(format!(
                "Apple cursor payload too large ({comp_len} bytes)"
            )));
        }
        if comp_len > 0 {
            let mut compressed = vec![0u8; comp_len];
            reader.read_exact(&mut compressed).await?;
            if w == 0 || h == 0 {
                fb.lock().set_cursor(0, 0, 0, 0, Vec::new());
                return Ok(());
            }
            match decompress_apple_cursor(w, h, &compressed) {
                Ok(bgra) => {
                    if self.cursor_cache.len() > 256 {
                        self.cursor_cache.clear();
                    }
                    self.cursor_cache.insert(
                        cursor_id,
                        CachedAppleCursor {
                            width: w,
                            height: h,
                            hotspot_x: hot_x,
                            hotspot_y: hot_y,
                            bgra: bgra.clone(),
                        },
                    );
                    fb.lock().set_cursor(w, h, hot_x, hot_y, bgra);
                }
                Err(err) => {
                    debug!(cursor_id, error = %err, "Skipping malformed 0x450 cursor shape");
                }
            }
        } else if let Some(cached) = self.cursor_cache.get(&cursor_id) {
            fb.lock().set_cursor(
                cached.width,
                cached.height,
                cached.hotspot_x,
                cached.hotspot_y,
                cached.bgra.clone(),
            );
        }
        Ok(())
    }

    async fn decode_raw<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<(), RfbError> {
        let bpp = self.pixel_format.bytes_per_pixel();
        let byte_len = checked_pixel_bytes(w, h, bpp)?;
        self.scratch_in.resize(byte_len, 0);
        reader.read_exact(&mut self.scratch_in).await?;
        self.last_wire_bytes = byte_len as u64;
        match self.pixel_format {
            PixelFormatMode::Bgrx32 => fb.lock().blit_bgrx(x, y, w, h, &self.scratch_in),
            PixelFormatMode::Rgb565Le16 => fb.lock().blit_rgb565_le(x, y, w, h, &self.scratch_in),
        }
        Ok(())
    }

    async fn read_pixel<R: AsyncRead + Unpin>(&self, reader: &mut R) -> Result<[u8; 4], RfbError> {
        match self.pixel_format {
            PixelFormatMode::Bgrx32 => {
                let mut px = [0u8; 4];
                reader.read_exact(&mut px).await?;
                px[3] = 0xff;
                Ok(px)
            }
            PixelFormatMode::Rgb565Le16 => {
                let mut px = [0u8; 2];
                reader.read_exact(&mut px).await?;
                Ok(rgb565_le_to_bgra(px))
            }
        }
    }

    async fn decode_rre<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<(), RfbError> {
        let num_subrects = reader.read_u32().await?;
        let bg = self.read_pixel(reader).await?;
        let mut subrects = Vec::with_capacity((num_subrects as usize).min(65_536));

        for _ in 0..num_subrects {
            let px = self.read_pixel(reader).await?;
            let sx = reader.read_u16().await? as u32;
            let sy = reader.read_u16().await? as u32;
            let sw = reader.read_u16().await? as u32;
            let sh = reader.read_u16().await? as u32;
            subrects.push((px, sx, sy, sw, sh));
        }

        let mut guard = fb.lock();
        guard.fill_rect_nodirty(x, y, w, h, bg);
        for (px, sx, sy, sw, sh) in subrects {
            guard.fill_rect_nodirty(x + sx, y + sy, sw, sh, px);
        }
        guard.mark_dirty(x, y, w, h);
        Ok(())
    }

    async fn decode_hextile<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        rx: u32,
        ry: u32,
        rw: u32,
        rh: u32,
    ) -> Result<(), RfbError> {
        enum TileOp {
            Raw {
                tx: u32,
                ty: u32,
                tw: u32,
                th: u32,
                offset: usize,
                len: usize,
            },
            Solid {
                tx: u32,
                ty: u32,
                tw: u32,
                th: u32,
                bg: [u8; 4],
                sub_start: usize,
                sub_len: usize,
            },
        }

        let bpp = self.pixel_format.bytes_per_pixel();
        let mut bg = [0u8; 4];
        let mut fg = [0u8; 4];
        let mut raw_buf: Vec<u8> = Vec::new();
        let mut all_subrects: Vec<([u8; 4], u32, u32, u32, u32)> = Vec::new();
        let mut ops: Vec<TileOp> = Vec::new();

        let mut ty = 0u32;
        while ty < rh {
            let th = 16u32.min(rh - ty);
            let mut tx = 0u32;
            while tx < rw {
                let tw = 16u32.min(rw - tx);
                let sub = reader.read_u8().await?;

                if (sub & 0x01) != 0 {
                    let len = (tw as usize) * (th as usize) * bpp;
                    let offset = raw_buf.len();
                    raw_buf.resize(offset + len, 0);
                    reader.read_exact(&mut raw_buf[offset..offset + len]).await?;
                    ops.push(TileOp::Raw {
                        tx,
                        ty,
                        tw,
                        th,
                        offset,
                        len,
                    });
                } else {
                    if (sub & 0x02) != 0 {
                        bg = self.read_pixel(reader).await?;
                    }
                    if (sub & 0x04) != 0 {
                        fg = self.read_pixel(reader).await?;
                    }
                    let sub_start = all_subrects.len();
                    if (sub & 0x08) != 0 {
                        let count = reader.read_u8().await?;
                        let coloured = (sub & 0x10) != 0;
                        for _ in 0..count {
                            let color = if coloured {
                                self.read_pixel(reader).await?
                            } else {
                                fg
                            };
                            let xy = reader.read_u8().await?;
                            let wh = reader.read_u8().await?;
                            let sx = (xy >> 4) as u32;
                            let sy = (xy & 0x0f) as u32;
                            let sw = ((wh >> 4) as u32) + 1;
                            let sh = ((wh & 0x0f) as u32) + 1;
                            all_subrects.push((color, sx, sy, sw, sh));
                        }
                    }
                    let sub_len = all_subrects.len() - sub_start;
                    ops.push(TileOp::Solid {
                        tx,
                        ty,
                        tw,
                        th,
                        bg,
                        sub_start,
                        sub_len,
                    });
                }
                tx += 16;
            }
            ty += 16;
        }

        let mut guard = fb.lock();
        for op in ops {
            match op {
                TileOp::Raw {
                    tx,
                    ty,
                    tw,
                    th,
                    offset,
                    len,
                } => match self.pixel_format {
                    PixelFormatMode::Bgrx32 => {
                        guard.blit_bgrx_nodirty(
                            rx + tx,
                            ry + ty,
                            tw,
                            th,
                            &raw_buf[offset..offset + len],
                        );
                    }
                    PixelFormatMode::Rgb565Le16 => {
                        guard.blit_rgb565_le_nodirty(
                            rx + tx,
                            ry + ty,
                            tw,
                            th,
                            &raw_buf[offset..offset + len],
                        );
                    }
                },
                TileOp::Solid {
                    tx,
                    ty,
                    tw,
                    th,
                    bg,
                    sub_start,
                    sub_len,
                } => {
                    guard.fill_rect_nodirty(rx + tx, ry + ty, tw, th, bg);
                    for &(color, sx, sy, sw, sh) in &all_subrects[sub_start..sub_start + sub_len] {
                        guard.fill_rect_nodirty(rx + tx + sx, ry + ty + sy, sw, sh, color);
                    }
                }
            }
        }
        guard.mark_dirty(rx, ry, rw, rh);
        Ok(())
    }

    async fn decode_zlib<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
    ) -> Result<(), RfbError> {
        let comp_len = reader.read_u32().await? as usize;
        if comp_len > MAX_RECT_PAYLOAD {
            return Err(RfbError::Protocol(format!(
                "zlib rectangle too large ({comp_len} bytes)"
            )));
        }
        let bpp = self.pixel_format.bytes_per_pixel();
        let expected = checked_pixel_bytes(w, h, bpp)?;
        self.scratch_in.resize(comp_len, 0);
        reader.read_exact(&mut self.scratch_in).await?;
        self.last_wire_bytes = (comp_len as u64) + 4;

        self.scratch_out.clear();
        inflate_exact(
            &mut self.zlib_stream,
            &self.scratch_in,
            &mut self.scratch_out,
            Some(expected),
        )?;
        if self.scratch_out.len() < expected {
            return Err(RfbError::Protocol("short zlib pixel stream".to_string()));
        }
        match self.pixel_format {
            PixelFormatMode::Bgrx32 => fb.lock().blit_bgrx(x, y, w, h, &self.scratch_out[..expected]),
            PixelFormatMode::Rgb565Le16 => {
                fb.lock()
                    .blit_rgb565_le(x, y, w, h, &self.scratch_out[..expected])
            }
        }
        Ok(())
    }

    async fn decode_zrle<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        rx: u32,
        ry: u32,
        rw: u32,
        rh: u32,
    ) -> Result<(), RfbError> {
        let comp_len = reader.read_u32().await? as usize;
        if comp_len > MAX_RECT_PAYLOAD {
            return Err(RfbError::Protocol(format!(
                "ZRLE rectangle too large ({comp_len} bytes)"
            )));
        }
        self.scratch_in.resize(comp_len, 0);
        reader.read_exact(&mut self.scratch_in).await?;
        self.last_wire_bytes = (comp_len as u64) + 4;

        self.scratch_out.clear();
        inflate_exact(&mut self.zrle_stream, &self.scratch_in, &mut self.scratch_out, None)?;

        let mut guard = fb.lock();
        decode_zrle_tiles(&self.scratch_out, &mut guard, self.pixel_format, rx, ry, rw, rh)?;
        Ok(())
    }

    async fn decode_tight<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        rx: u32,
        ry: u32,
        rw: u32,
        rh: u32,
    ) -> Result<(), RfbError> {
        let ctl = reader.read_u8().await?;
        for (i, stream) in self.tight_streams.iter_mut().enumerate() {
            if (ctl & (1 << i)) != 0 {
                stream.reset(true);
            }
        }

        let tpixel_len = match self.pixel_format {
            PixelFormatMode::Bgrx32 => 3,
            PixelFormatMode::Rgb565Le16 => 2,
        };

        let mode = ctl >> 4;
        match mode {
            // Fill compression
            0x08 => {
                let mut raw = [0u8; 3];
                reader.read_exact(&mut raw[..tpixel_len]).await?;
                let color = tpixel_to_bgra(&raw[..tpixel_len], self.pixel_format);
                fb.lock().fill_rect(rx, ry, rw, rh, color);
                Ok(())
            }
            // JPEG compression
            0x09 => {
                let jpeg_len = read_compact_len(reader).await?;
                if jpeg_len > MAX_RECT_PAYLOAD {
                    return Err(RfbError::Protocol("Tight JPEG payload too large".to_string()));
                }
                self.scratch_in.resize(jpeg_len, 0);
                reader.read_exact(&mut self.scratch_in).await?;
                let img = image::load_from_memory_with_format(&self.scratch_in, ImageFormat::Jpeg)
                    .map_err(|e| RfbError::Protocol(format!("JPEG decode failed: {e}")))?;
                let rgb = img.to_rgb8();
                fb.lock().blit_rgb24(
                    rx,
                    ry,
                    rgb.width().min(rw),
                    rgb.height().min(rh),
                    rgb.as_raw(),
                );
                Ok(())
            }
            // Basic compression
            0x00..=0x07 => {
                let stream_id = (mode & 0x03) as usize;
                let has_filter = (mode & 0x04) != 0;
                let filter_id = if has_filter {
                    reader.read_u8().await?
                } else {
                    0
                };

                match filter_id {
                    0 => {
                        let expected = checked_pixel_bytes(rw, rh, tpixel_len)?;
                        self.read_tight_data(reader, stream_id, expected).await?;
                        match self.pixel_format {
                            PixelFormatMode::Bgrx32 => {
                                fb.lock().blit_rgb24(rx, ry, rw, rh, &self.scratch_out[..expected]);
                            }
                            PixelFormatMode::Rgb565Le16 => {
                                fb.lock()
                                    .blit_rgb565_le(rx, ry, rw, rh, &self.scratch_out[..expected]);
                            }
                        }
                        Ok(())
                    }
                    1 => {
                        let num_colors = (reader.read_u8().await? as usize) + 1;
                        let mut pal_bytes = vec![0u8; num_colors * tpixel_len];
                        reader.read_exact(&mut pal_bytes).await?;

                        if num_colors == 2 {
                            let row_bytes = (rw as usize).div_ceil(8);
                            let expected = row_bytes.saturating_mul(rh as usize);
                            self.read_tight_data(reader, stream_id, expected).await?;
                            let mut guard = fb.lock();
                            for row in 0..rh {
                                let row_off = (row as usize) * row_bytes;
                                for col in 0..rw {
                                    let byte = self.scratch_out[row_off + (col as usize / 8)];
                                    let bit = (byte >> (7 - (col & 7))) & 1;
                                    let p = (bit as usize) * tpixel_len;
                                    let c =
                                        tpixel_to_bgra(&pal_bytes[p..p + tpixel_len], self.pixel_format);
                                    guard.put_pixel_unchecked_dirty(rx + col, ry + row, c[0], c[1], c[2]);
                                }
                            }
                            guard.mark_dirty(rx, ry, rw, rh);
                        } else {
                            let expected = (rw as usize).saturating_mul(rh as usize);
                            self.read_tight_data(reader, stream_id, expected).await?;
                            let mut guard = fb.lock();
                            let mut idx = 0usize;
                            for row in 0..rh {
                                for col in 0..rw {
                                    let pal_idx = (self.scratch_out[idx] as usize)
                                        .min(num_colors.saturating_sub(1));
                                    idx += 1;
                                    let p = pal_idx * tpixel_len;
                                    let c =
                                        tpixel_to_bgra(&pal_bytes[p..p + tpixel_len], self.pixel_format);
                                    guard.put_pixel_unchecked_dirty(rx + col, ry + row, c[0], c[1], c[2]);
                                }
                            }
                            guard.mark_dirty(rx, ry, rw, rh);
                        }
                        Ok(())
                    }
                    2 => {
                        let expected = checked_pixel_bytes(rw, rh, 3)?;
                        self.read_tight_data(reader, stream_id, expected).await?;
                        let w_usize = rw as usize;
                        let mut prev_row = vec![[0i32; 3]; w_usize];
                        let mut cur_row = vec![[0i32; 3]; w_usize];
                        let mut guard = fb.lock();
                        for row in 0..rh as usize {
                            for col in 0..w_usize {
                                let off = (row * w_usize + col) * 3;
                                let mut rgb = [0u8; 3];
                                for c in 0..3 {
                                    let left = if col > 0 { cur_row[col - 1][c] } else { 0 };
                                    let up = if row > 0 { prev_row[col][c] } else { 0 };
                                    let up_left = if row > 0 && col > 0 {
                                        prev_row[col - 1][c]
                                    } else {
                                        0
                                    };
                                    let pred = (left + up - up_left).clamp(0, 255);
                                    let val = (pred + self.scratch_out[off + c] as i32) & 0xff;
                                    cur_row[col][c] = val;
                                    rgb[c] = val as u8;
                                }
                                guard.put_pixel_unchecked_dirty(
                                    rx + col as u32,
                                    ry + row as u32,
                                    rgb[2],
                                    rgb[1],
                                    rgb[0],
                                );
                            }
                            std::mem::swap(&mut prev_row, &mut cur_row);
                        }
                        guard.mark_dirty(rx, ry, rw, rh);
                        Ok(())
                    }
                    other => Err(RfbError::Protocol(format!(
                        "unsupported Tight filter id {other}"
                    ))),
                }
            }
            other => Err(RfbError::Protocol(format!(
                "unsupported Tight compression mode {other:#x}"
            ))),
        }
    }

    async fn read_tight_data<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        stream_id: usize,
        uncompressed_len: usize,
    ) -> Result<(), RfbError> {
        if uncompressed_len < 12 {
            self.scratch_out.resize(uncompressed_len, 0);
            reader.read_exact(&mut self.scratch_out).await?;
            return Ok(());
        }
        let comp_len = read_compact_len(reader).await?;
        if comp_len > MAX_RECT_PAYLOAD {
            return Err(RfbError::Protocol(
                "Tight compressed payload too large".to_string(),
            ));
        }
        self.scratch_in.resize(comp_len, 0);
        reader.read_exact(&mut self.scratch_in).await?;

        self.scratch_out.clear();
        inflate_exact(
            &mut self.tight_streams[stream_id],
            &self.scratch_in,
            &mut self.scratch_out,
            Some(uncompressed_len),
        )?;
        if self.scratch_out.len() < uncompressed_len {
            return Err(RfbError::Protocol("short Tight zlib stream".to_string()));
        }
        Ok(())
    }

    async fn decode_extended_desktop_size<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        w: u32,
        h: u32,
    ) -> Result<(), RfbError> {
        let num_screens = reader.read_u8().await? as usize;
        let mut pad = [0u8; 3];
        reader.read_exact(&mut pad).await?;
        let mut screens = Vec::with_capacity(num_screens);
        for _ in 0..num_screens {
            let id = reader.read_u32().await?;
            let sx = reader.read_u16().await?;
            let sy = reader.read_u16().await?;
            let sw = reader.read_u16().await?;
            let sh = reader.read_u16().await?;
            let flags = reader.read_u32().await?;
            screens.push(RemoteScreen {
                id,
                x: sx,
                y: sy,
                width: sw,
                height: sh,
                flags,
            });
        }
        let mut guard = fb.lock();
        guard.resize(w, h);
        guard.set_screens(screens);
        Ok(())
    }

    async fn decode_rich_cursor<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        hot_x: u32,
        hot_y: u32,
        w: u32,
        h: u32,
    ) -> Result<(), RfbError> {
        if w == 0 || h == 0 {
            fb.lock().set_cursor(0, 0, 0, 0, Vec::new());
            return Ok(());
        }
        let bpp = self.pixel_format.bytes_per_pixel();
        let raw_bytes = checked_pixel_bytes(w, h, bpp)?;
        let mask_stride = (w as usize).div_ceil(8);
        let mask_bytes = mask_stride.saturating_mul(h as usize);

        let mut raw_pixels = vec![0u8; raw_bytes];
        reader.read_exact(&mut raw_pixels).await?;
        let mut mask = vec![0u8; mask_bytes];
        reader.read_exact(&mut mask).await?;

        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        for row in 0..h as usize {
            for col in 0..w as usize {
                let mask_byte = mask[row * mask_stride + (col / 8)];
                let opaque = ((mask_byte >> (7 - (col & 7))) & 1) != 0;
                let px_idx = row * (w as usize) + col;
                let dst = px_idx * 4;
                if opaque {
                    let c = match self.pixel_format {
                        PixelFormatMode::Bgrx32 => [
                            raw_pixels[dst],
                            raw_pixels[dst + 1],
                            raw_pixels[dst + 2],
                            0xff,
                        ],
                        PixelFormatMode::Rgb565Le16 => {
                            let s = px_idx * 2;
                            rgb565_le_to_bgra([raw_pixels[s], raw_pixels[s + 1]])
                        }
                    };
                    pixels[dst..dst + 4].copy_from_slice(&c);
                }
            }
        }
        fb.lock().set_cursor(w, h, hot_x, hot_y, pixels);
        Ok(())
    }

    async fn decode_cursor_with_alpha<R: AsyncRead + Unpin>(
        &mut self,
        reader: &mut R,
        fb: &Arc<Mutex<Framebuffer>>,
        hot_x: u32,
        hot_y: u32,
        w: u32,
        h: u32,
    ) -> Result<(), RfbError> {
        let encoding_type = reader.read_i32().await?;
        if w == 0 || h == 0 {
            fb.lock().set_cursor(0, 0, 0, 0, Vec::new());
            return Ok(());
        }
        if encoding_type != 0 {
            return Err(RfbError::Protocol(format!(
                "unsupported CursorWithAlpha sub-encoding {encoding_type}"
            )));
        }
        let pixel_bytes = checked_pixel_bytes(w, h, 4)?;
        let mut pixels = vec![0u8; pixel_bytes];
        reader.read_exact(&mut pixels).await?;
        fb.lock().set_cursor(w, h, hot_x, hot_y, pixels);
        Ok(())
    }
}

fn tpixel_to_bgra(raw: &[u8], fmt: PixelFormatMode) -> [u8; 4] {
    match fmt {
        PixelFormatMode::Bgrx32 => [raw[2], raw[1], raw[0], 0xff],
        PixelFormatMode::Rgb565Le16 => rgb565_le_to_bgra([raw[0], raw[1]]),
    }
}

/// Decode uncompressed ZRLE 64x64 tiles (supports both 3-byte BGR CPIXEL and 2-byte LE RGB565 CPIXEL).
pub fn decode_zrle_tiles(
    data: &[u8],
    fb: &mut Framebuffer,
    pixel_format: PixelFormatMode,
    rx: u32,
    ry: u32,
    rw: u32,
    rh: u32,
) -> Result<(), RfbError> {
    let mut cur = ByteCursor::new(data, pixel_format);

    let mut ty = 0u32;
    while ty < rh {
        let th = 64u32.min(rh - ty);
        let mut tx = 0u32;
        while tx < rw {
            let tw = 64u32.min(rw - tx);
            let sub = cur.read_u8()?;

            match sub {
                0 => {
                    for row in 0..th {
                        for col in 0..tw {
                            let [b, g, r] = cur.read_cpixel()?;
                            fb.put_pixel_unchecked_dirty(rx + tx + col, ry + ty + row, b, g, r);
                        }
                    }
                }
                1 => {
                    let [b, g, r] = cur.read_cpixel()?;
                    fb.fill_rect_nodirty(rx + tx, ry + ty, tw, th, [b, g, r, 0xff]);
                }
                2..=16 => {
                    let pal_size = sub as usize;
                    let mut pal = [[0u8; 3]; 16];
                    for slot in pal.iter_mut().take(pal_size) {
                        *slot = cur.read_cpixel()?;
                    }
                    let bits: u8 = if pal_size == 2 {
                        1
                    } else if pal_size <= 4 {
                        2
                    } else {
                        4
                    };
                    let mask = (1u8 << bits) - 1;
                    for row in 0..th {
                        let mut byte = 0u8;
                        let mut bits_left = 0u8;
                        for col in 0..tw {
                            if bits_left == 0 {
                                byte = cur.read_u8()?;
                                bits_left = 8;
                            }
                            bits_left -= bits;
                            let idx = ((byte >> bits_left) & mask) as usize;
                            let [b, g, r] = pal[idx.min(pal_size - 1)];
                            fb.put_pixel_unchecked_dirty(rx + tx + col, ry + ty + row, b, g, r);
                        }
                    }
                }
                128 => {
                    let total = (tw * th) as usize;
                    let mut written = 0usize;
                    while written < total {
                        let [b, g, r] = cur.read_cpixel()?;
                        let run = read_rle_length(&mut cur)?;
                        for _ in 0..run {
                            if written >= total {
                                break;
                            }
                            let col = (written as u32) % tw;
                            let row = (written as u32) / tw;
                            fb.put_pixel_unchecked_dirty(rx + tx + col, ry + ty + row, b, g, r);
                            written += 1;
                        }
                    }
                }
                130..=255 => {
                    let pal_size = (sub - 128) as usize;
                    let mut pal = [[0u8; 3]; 128];
                    for slot in pal.iter_mut().take(pal_size) {
                        *slot = cur.read_cpixel()?;
                    }
                    let total = (tw * th) as usize;
                    let mut written = 0usize;
                    while written < total {
                        let index_byte = cur.read_u8()?;
                        let is_run = (index_byte & 0x80) != 0;
                        let idx = (index_byte & 0x7f) as usize;
                        let [b, g, r] = pal[idx.min(pal_size - 1)];
                        let run = if is_run {
                            read_rle_length(&mut cur)?
                        } else {
                            1
                        };
                        for _ in 0..run {
                            if written >= total {
                                break;
                            }
                            let col = (written as u32) % tw;
                            let row = (written as u32) / tw;
                            fb.put_pixel_unchecked_dirty(rx + tx + col, ry + ty + row, b, g, r);
                            written += 1;
                        }
                    }
                }
                other => {
                    return Err(RfbError::Protocol(format!(
                        "invalid ZRLE subencoding {other}"
                    )));
                }
            }
            tx += 64;
        }
        ty += 64;
    }

    fb.mark_dirty(rx, ry, rw, rh);
    Ok(())
}

fn read_rle_length(cur: &mut ByteCursor<'_>) -> Result<usize, RfbError> {
    let mut len = 1usize;
    loop {
        let b = cur.read_u8()?;
        len = len.saturating_add(b as usize);
        if b != 255 {
            return Ok(len);
        }
    }
}

async fn read_compact_len<R: AsyncRead + Unpin>(reader: &mut R) -> Result<usize, RfbError> {
    let b0 = reader.read_u8().await? as usize;
    let mut len = b0 & 0x7f;
    if (b0 & 0x80) != 0 {
        let b1 = reader.read_u8().await? as usize;
        len |= (b1 & 0x7f) << 7;
        if (b1 & 0x80) != 0 {
            let b2 = reader.read_u8().await? as usize;
            len |= b2 << 14;
        }
    }
    Ok(len)
}

fn checked_pixel_bytes(w: u32, h: u32, bpp: usize) -> Result<usize, RfbError> {
    let bytes = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(bpp))
        .ok_or_else(|| RfbError::Protocol("rectangle dimensions overflow".to_string()))?;
    if bytes > MAX_RECT_PAYLOAD {
        return Err(RfbError::Protocol(format!(
            "rectangle payload too large ({bytes} bytes)"
        )));
    }
    Ok(bytes)
}

fn inflate_exact(
    stream: &mut Decompress,
    input: &[u8],
    out: &mut Vec<u8>,
    expected_hint: Option<usize>,
) -> Result<(), RfbError> {
    if let Some(hint) = expected_hint {
        out.reserve(hint.min(MAX_RECT_PAYLOAD));
    }
    let mut in_pos = 0usize;
    let mut chunk = [0u8; 16 * 1024];

    loop {
        let before_in = stream.total_in();
        let before_out = stream.total_out();
        let status = stream
            .decompress(&input[in_pos..], &mut chunk, FlushDecompress::Sync)
            .map_err(|e| RfbError::Protocol(format!("zlib inflate error: {e}")))?;
        let consumed = (stream.total_in() - before_in) as usize;
        let produced = (stream.total_out() - before_out) as usize;
        in_pos += consumed;

        if produced > 0 {
            if out.len() + produced > MAX_RECT_PAYLOAD {
                return Err(RfbError::Protocol(
                    "decompressed RFB payload exceeded safety limit".to_string(),
                ));
            }
            out.extend_from_slice(&chunk[..produced]);
        }

        if in_pos >= input.len() && produced == 0 {
            break;
        }
        if matches!(status, flate2::Status::StreamEnd) {
            break;
        }
        if consumed == 0 && produced == 0 {
            break;
        }
    }
    Ok(())
}

struct ByteCursor<'a> {
    buf: &'a [u8],
    pos: usize,
    pixel_format: PixelFormatMode,
}

impl<'a> ByteCursor<'a> {
    fn new(buf: &'a [u8], pixel_format: PixelFormatMode) -> Self {
        Self {
            buf,
            pos: 0,
            pixel_format,
        }
    }

    fn read_u8(&mut self) -> Result<u8, RfbError> {
        let b = *self
            .buf
            .get(self.pos)
            .ok_or_else(|| RfbError::Protocol("unexpected EOF in ZRLE tile".to_string()))?;
        self.pos += 1;
        Ok(b)
    }

    fn read_cpixel(&mut self) -> Result<[u8; 3], RfbError> {
        match self.pixel_format {
            PixelFormatMode::Bgrx32 => {
                if self.pos + 3 > self.buf.len() {
                    return Err(RfbError::Protocol(
                        "unexpected EOF reading ZRLE CPIXEL".to_string(),
                    ));
                }
                let out = [
                    self.buf[self.pos],
                    self.buf[self.pos + 1],
                    self.buf[self.pos + 2],
                ];
                self.pos += 3;
                Ok(out)
            }
            PixelFormatMode::Rgb565Le16 => {
                if self.pos + 2 > self.buf.len() {
                    return Err(RfbError::Protocol(
                        "unexpected EOF reading 16-bit ZRLE CPIXEL".to_string(),
                    ));
                }
                let bgra = rgb565_le_to_bgra([self.buf[self.pos], self.buf[self.pos + 1]]);
                self.pos += 2;
                Ok([bgra[0], bgra[1], bgra[2]])
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zrle_solid_and_palette_tiles_decode_into_bgra() {
        let mut fb = Framebuffer::new(10, 10);
        let solid_data = [1u8, 0x11, 0x22, 0x33];
        decode_zrle_tiles(&solid_data, &mut fb, PixelFormatMode::Bgrx32, 0, 0, 10, 10).unwrap();
        assert_eq!(fb.pixel_at(5, 5), [0x11, 0x22, 0x33, 0xff]);

        let pal_data = [2u8, 0x01, 0x02, 0x03, 0xf1, 0xf2, 0xf3, 0b0100_0000];
        decode_zrle_tiles(&pal_data, &mut fb, PixelFormatMode::Bgrx32, 2, 2, 2, 1).unwrap();
        assert_eq!(fb.pixel_at(2, 2), [0x01, 0x02, 0x03, 0xff]);
        assert_eq!(fb.pixel_at(3, 2), [0xf1, 0xf2, 0xf3, 0xff]);
    }

    #[test]
    fn zrle_16bit_rgb565_solid_tile_decodes_cleanly() {
        let mut fb = Framebuffer::new(8, 8);
        // Pure red in RGB565 LE = 0xf800 -> [0x00, 0xf8]
        let data = [1u8, 0x00, 0xf8];
        decode_zrle_tiles(&data, &mut fb, PixelFormatMode::Rgb565Le16, 0, 0, 8, 8).unwrap();
        assert_eq!(fb.pixel_at(0, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn zrle_plain_rle_decodes_runs() {
        let mut fb = Framebuffer::new(4, 1);
        let data = [128u8, 0x10, 0x20, 0x30, 1, 0xaa, 0xbb, 0xcc, 1];
        decode_zrle_tiles(&data, &mut fb, PixelFormatMode::Bgrx32, 0, 0, 4, 1).unwrap();
        assert_eq!(fb.pixel_at(0, 0), [0x10, 0x20, 0x30, 0xff]);
        assert_eq!(fb.pixel_at(1, 0), [0x10, 0x20, 0x30, 0xff]);
        assert_eq!(fb.pixel_at(2, 0), [0xaa, 0xbb, 0xcc, 0xff]);
        assert_eq!(fb.pixel_at(3, 0), [0xaa, 0xbb, 0xcc, 0xff]);
    }
}
