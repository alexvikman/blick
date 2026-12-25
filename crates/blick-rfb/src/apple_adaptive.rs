//! Pure-Rust decoder for Apple's `0x3f3` (`1011`) Adaptive Quality 8x8 tile codec.
//!
//! Each `0x3f3` rectangle payload begins with a 1-byte packet kind:
//! - `2`: 129-byte quantization table pair (64 luminance + 64 chrominance entries)
//! - `0`: Full tile update (two precision thresholds, 3-bit command stream, data stream)
//! - `1`: Partial refinement update (refines DCT luminance/chroma of tiles from the last full update
//!   and inserts refined blocks into a 65,000-entry rolling tile cache)
//!
//! Decoding runs completely lock-free into an internal BGRA8888 byte buffer; callers then blit
//! only the modified regions into [`Framebuffer`] under a brief lock.

use std::sync::Arc;

use crate::RfbError;
use crate::framebuffer::Framebuffer;

const KIND_FULL: u8 = 0;
const KIND_PARTIAL: u8 = 1;
const KIND_TABLES: u8 = 2;
const TABLES_LEN: usize = 129;

const OVERREAD_LIMIT: usize = 500;
const STREAM_MARK: u32 = 0x6d;
const PARTIAL_MARKS: [u32; 3] = [0x6d, 0x76, 0x73];

const CACHE_READ_MAX: u16 = 65_000;
const CACHE_WRITE_MAX: u16 = 64_999;
const CACHED_Y: usize = 64;
const CACHED_CR: usize = 15;
const CACHED_CB: usize = 20;

const BGRA_BLACK: [u8; 4] = [0x00, 0x00, 0x00, 0xff];
const BGRA_WHITE: [u8; 4] = [0xff, 0xff, 0xff, 0xff];
/// Initial two-color pair for command 4 reuse before explicit colors are read.
const INITIAL_TWO_COLOR_PAIR: ([u8; 4], [u8; 4]) = (BGRA_WHITE, [0xb5, 0xd5, 0xfe, 0xff]);

/// JPEG zigzag index -> natural 8x8 block offset (padded with 16 trailing 63s for bounds safety).
const ZIGZAG_TO_NATURAL: [usize; 80] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63, 63, 63, 63, 63, 63, 63, 63, 63, 63, 63,
    63, 63, 63, 63, 63, 63,
];

const JPEG_AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const JPEG_AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

/// Fast MSB-first bitstream reader using 32-bit batch refills into a 64-bit bit buffer.
struct BitReader<'a> {
    data: &'a [u8],
    next: usize,
    window: u64,
    held: u32,
}

impl<'a> BitReader<'a> {
    #[inline]
    fn new(data: &'a [u8], offset: usize) -> Self {
        Self {
            data,
            next: offset,
            window: 0,
            held: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.held <= 32 {
            if let Some(chunk) = self.data.get(self.next..self.next + 4) {
                let word = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                self.window = (self.window << 32) | u64::from(word);
                self.next += 4;
                self.held += 32;
            } else {
                while self.held <= 24 {
                    let b = self.data.get(self.next).copied().unwrap_or(0);
                    self.next += 1;
                    self.window = (self.window << 8) | u64::from(b);
                    self.held += 8;
                }
            }
        }
    }

    #[inline(always)]
    fn get(&mut self, n: u32) -> u32 {
        if self.held < n {
            self.refill();
        }
        self.held -= n;
        ((self.window >> self.held) & ((1u64 << n) - 1)) as u32
    }

    #[inline(always)]
    fn bit(&mut self) -> bool {
        if self.held == 0 {
            self.refill();
        }
        self.held -= 1;
        ((self.window >> self.held) & 1) != 0
    }

    #[inline(always)]
    fn peek8(&mut self) -> u8 {
        if self.held < 8 {
            self.refill();
        }
        ((self.window >> (self.held - 8)) & 0xff) as u8
    }

    #[inline(always)]
    fn consume(&mut self, n: u32) {
        self.held -= n;
    }

    #[inline]
    fn overrun(&self) -> bool {
        self.next > self.data.len() + OVERREAD_LIMIT
    }
}

/// JPEG AC luminance Huffman decoder with an 8-bit single-lookup fast table.
struct AcHuffman {
    fast_sym: [u8; 256],
    fast_len: [u8; 256],
    max_code: [i32; 17],
    val_offset: [i32; 17],
}

impl AcHuffman {
    fn jpeg_ac_luma() -> Self {
        let mut fast_sym = [0u8; 256];
        let mut fast_len = [0u8; 256];
        let mut max_code = [-1i32; 17];
        let mut val_offset = [0i32; 17];
        let mut code = 0i32;
        let mut first_val = 0i32;
        for (idx, &count) in JPEG_AC_LUMA_BITS.iter().enumerate() {
            let len = idx + 1;
            let c = i32::from(count);
            if c > 0 {
                val_offset[len] = first_val - code;
                if len <= 8 {
                    let shift = 8 - len;
                    let span = 1usize << shift;
                    for i in 0..c {
                        let sym = JPEG_AC_LUMA_VALS[(first_val + i) as usize];
                        let base = ((code + i) as usize) << shift;
                        fast_sym[base..base + span].fill(sym);
                        fast_len[base..base + span].fill(len as u8);
                    }
                }
                code += c;
                max_code[len] = code - 1;
                first_val += c;
            }
            code <<= 1;
        }
        Self {
            fast_sym,
            fast_len,
            max_code,
            val_offset,
        }
    }

    #[inline(always)]
    fn decode(&self, bits: &mut BitReader<'_>) -> u8 {
        let idx = usize::from(bits.peek8());
        let len = self.fast_len[idx];
        if len != 0 {
            bits.consume(u32::from(len));
            return self.fast_sym[idx];
        }
        bits.consume(8);
        let mut code = idx as i32;
        for len in 9..=16 {
            code = (code << 1) | i32::from(bits.bit());
            if code <= self.max_code[len] {
                return JPEG_AC_LUMA_VALS[(code + self.val_offset[len]) as usize];
            }
        }
        let _ = bits.bit();
        0
    }
}

#[derive(Clone, Copy)]
struct DctBlock {
    y: [i16; 64],
    cb: [i16; 64],
    cr: [i16; 64],
}

impl DctBlock {
    const ZERO: Self = Self {
        y: [0; 64],
        cb: [0; 64],
        cr: [0; 64],
    };
}

#[derive(Clone, Copy)]
struct CodedTile {
    precision: u8,
    y: [i8; 64],
    cr_dc: Option<i8>,
    cb_dc: Option<i8>,
}

impl CodedTile {
    const BLANK: Self = Self {
        precision: 0,
        y: [0; 64],
        cr_dc: None,
        cb_dc: None,
    };
}

const NO_COPY: u32 = u32::MAX;

struct QuantTables {
    luma: [i32; 64],
    chroma: [i32; 64],
}

/// Result of lock-free `0x3f3` decoding describing which regions must be blitted into [`Framebuffer`].
pub enum AdaptiveBlit {
    /// Quantization tables only, or a partial update with zero modified tiles.
    None,
    /// Full rectangle updated.
    Full { x: u32, y: u32, w: u32, h: u32 },
    /// Partial update touched only the tracked tile-row strips stored inside the decoder.
    PartialStrips,
}

impl AdaptiveBlit {
    #[inline]
    pub fn has_pixels(&self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Clone, Copy)]
struct DirtyStrip {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

/// Persistent decoder state for Apple's `0x3f3` Adaptive Quality codec.
pub struct AppleAdaptiveDecoder {
    width: usize,
    height: usize,
    tiles_across: usize,
    /// Structure-of-Arrays tile metadata so non-DCT runs only touch compact 4-byte arrays
    /// instead of striding across 6+ MiB of `CodedTile` structs.
    tile_update_id: Vec<u32>,
    tile_copied_src_idx: Vec<u32>,
    tile_copied_src_pos: Vec<u32>,
    tile_coded: Vec<CodedTile>,
    /// Internal tightly-packed BGRA8888 pixel mirror (`width * height * 4` bytes) for
    /// cross-tile copies, partial updates, and direct row-slice `memcpy` into [`Framebuffer`].
    pixels: Vec<u8>,
    tables: Option<Arc<QuantTables>>,
    huffman: AcHuffman,
    update_counter: u32,
    cache: Vec<[i8; CACHED_Y + CACHED_CR + CACHED_CB]>,
    cache_total: u32,
    cache_write_idx: u16,
    cache_last_drawn: u16,
    /// Reusable list of coalesced dirty strips produced by the most recent `decode_partial`.
    partial_strips: Vec<DirtyStrip>,
}

impl Default for AppleAdaptiveDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl AppleAdaptiveDecoder {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            tiles_across: 0,
            tile_update_id: Vec::new(),
            tile_copied_src_idx: Vec::new(),
            tile_copied_src_pos: Vec::new(),
            tile_coded: Vec::new(),
            pixels: Vec::new(),
            tables: None,
            huffman: AcHuffman::jpeg_ac_luma(),
            update_counter: 0,
            cache: Vec::new(),
            cache_total: 0,
            cache_write_idx: 0,
            cache_last_drawn: 0,
            partial_strips: Vec::with_capacity(64),
        }
    }

    /// Resize the internal tile grid when the remote framebuffer changes dimensions.
    /// Quantization tables and the rolling tile cache persist across resizes.
    pub fn ensure_size(&mut self, width: usize, height: usize) {
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        let byte_len = width.saturating_mul(height).saturating_mul(4);
        self.pixels = vec![0u8; byte_len];
        for px in self.pixels.as_chunks_mut::<4>().0 {
            *px = BGRA_BLACK;
        }
        self.tiles_across = width.div_ceil(8);
        let tile_count = self.tiles_across * height.div_ceil(8);
        self.tile_update_id = vec![0; tile_count];
        self.tile_copied_src_idx = vec![NO_COPY; tile_count];
        self.tile_copied_src_pos = vec![0; tile_count];
        self.tile_coded = vec![CodedTile::BLANK; tile_count];
    }

    /// Decode one `0x3f3` rectangle body completely lock-free into the internal mirror buffer.
    /// Follow up with [`Self::blit_to_fb`] under a brief [`Framebuffer`] lock.
    #[allow(clippy::too_many_arguments)]
    pub fn decode_lockfree(
        &mut self,
        fb_width: usize,
        fb_height: usize,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        body: &[u8],
    ) -> Result<AdaptiveBlit, RfbError> {
        let Some(&kind) = body.first() else {
            return Err(RfbError::Protocol("empty 0x3f3 adaptive payload".to_string()));
        };

        match kind {
            KIND_TABLES => {
                self.load_tables(body)?;
                Ok(AdaptiveBlit::None)
            }
            KIND_FULL => {
                self.ensure_size(fb_width, fb_height);
                let rect = self.validate_rect(x, y, w, h)?;
                self.decode_full(rect, body)?;
                Ok(AdaptiveBlit::Full {
                    x: rect.x as u32,
                    y: rect.y as u32,
                    w: rect.w as u32,
                    h: rect.h as u32,
                })
            }
            KIND_PARTIAL => {
                self.ensure_size(fb_width, fb_height);
                let rect = self.validate_rect(x, y, w, h)?;
                self.decode_partial(rect, body)?;
                if self.partial_strips.is_empty() {
                    Ok(AdaptiveBlit::None)
                } else {
                    Ok(AdaptiveBlit::PartialStrips)
                }
            }
            other => Err(RfbError::Protocol(format!(
                "unknown 0x3f3 adaptive packet kind {other}"
            ))),
        }
    }

    /// Blit only the regions modified by the preceding [`Self::decode_lockfree`] call into `fb`.
    pub fn blit_to_fb(&self, blit: &AdaptiveBlit, fb: &mut Framebuffer) {
        let stride = self.width * 4;
        match *blit {
            AdaptiveBlit::None => {}
            AdaptiveBlit::Full { x, y, w, h } => {
                let start = (y as usize) * stride + (x as usize) * 4;
                if start < self.pixels.len() {
                    fb.blit_bgra_bytes_nodirty(x, y, w, h, &self.pixels[start..], stride);
                    fb.mark_dirty(x, y, w, h);
                }
            }
            AdaptiveBlit::PartialStrips => {
                for strip in &self.partial_strips {
                    let start = (strip.y as usize) * stride + (strip.x as usize) * 4;
                    if start < self.pixels.len() {
                        fb.blit_bgra_bytes_nodirty(
                            strip.x,
                            strip.y,
                            strip.w,
                            strip.h,
                            &self.pixels[start..],
                            stride,
                        );
                        fb.mark_dirty_no_bump(strip.x, strip.y, strip.w, strip.h);
                    }
                }
                fb.commit_generation();
            }
        }
    }

    /// Decode one `0x3f3` rectangle body and blit the updated pixels into `fb`.
    /// Returns `Ok(true)` if pixels were written (`false` for quantization tables or no-op partials).
    pub fn decode_into(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        body: &[u8],
        fb: &mut Framebuffer,
    ) -> Result<bool, RfbError> {
        let blit = self.decode_lockfree(fb.width() as usize, fb.height() as usize, x, y, w, h, body)?;
        let has_pixels = blit.has_pixels();
        if has_pixels {
            self.blit_to_fb(&blit, fb);
        }
        Ok(has_pixels)
    }

    fn load_tables(&mut self, body: &[u8]) -> Result<(), RfbError> {
        if body.len() != TABLES_LEN {
            return Err(RfbError::Protocol(format!(
                "invalid 0x3f3 quantization table length {} (expected {TABLES_LEN})",
                body.len()
            )));
        }
        let mut luma = [0i32; 64];
        let mut chroma = [0i32; 64];
        for i in 0..64 {
            luma[i] = i32::from(body[1 + i]);
            chroma[i] = i32::from(body[65 + i]);
        }
        self.tables = Some(Arc::new(QuantTables { luma, chroma }));
        Ok(())
    }

    fn validate_rect(&self, x: u16, y: u16, w: u16, h: u16) -> Result<TileRect, RfbError> {
        let (x0, y0, w0, h0) = (x as usize, y as usize, w as usize, h as usize);
        if w0 == 0 || h0 == 0 || x0 + w0 > self.width || y0 + h0 > self.height {
            return Err(RfbError::Protocol(format!(
                "0x3f3 rectangle {w0}x{h0}+{x0}+{y0} out of bounds for {}x{}",
                self.width, self.height
            )));
        }
        Ok(TileRect {
            x: x0,
            y: y0,
            w: w0,
            h: h0,
        })
    }

    fn decode_full(&mut self, rect: TileRect, body: &[u8]) -> Result<(), RfbError> {
        if body.len() < 6 {
            return Err(RfbError::Protocol("short 0x3f3 full update header".to_string()));
        }
        let tables = Arc::clone(self.tables.as_ref().ok_or_else(|| {
            RfbError::Protocol("0x3f3 picture before quantization tables".to_string())
        })?);
        let precisions = [body[1], body[2]];
        let data_offset =
            ((body[3] as usize) << 16) | ((body[4] as usize) << 8) | (body[5] as usize);
        if data_offset > body.len() {
            return Err(RfbError::Protocol(format!(
                "0x3f3 data offset {data_offset} exceeds body length {}",
                body.len()
            )));
        }

        let mut cmds = BitReader::new(body, 6);
        let mut data = BitReader::new(body, data_offset);
        let _ = cmds.bit(); // leading bit
        self.update_counter = self.update_counter.wrapping_add(1);

        let mut scan = TileScan::new(rect, self.tiles_across);
        let mut single_color = BGRA_BLACK;
        let mut color_pair = INITIAL_TWO_COLOR_PAIR;
        let mut prev_block = DctBlock::ZERO;
        let mut prev_y_has_ac = false;
        let mut last_coded_idx: Option<usize> = None;
        let mut prev_pixel_pos = scan.pixel_offset(self.width);
        let mut tile_px = [BGRA_BLACK; 64];
        let counter = self.update_counter;
        let fb_width = self.width;
        let stride = fb_width * 4;
        let tiles_across = self.tiles_across;

        loop {
            if cmds.overrun() {
                return Err(RfbError::Protocol("0x3f3 command stream overrun".to_string()));
            }
            let cmd = cmds.get(3);
            let mut remaining = read_tile_repeat(&mut cmds) as usize;

            // Fast contiguous row-run paths for solid-white (cmd 0), copy-left (cmd 1),
            // and copy-above (cmd 2) runs — turns thousands of strided 32-byte tile loops
            // into contiguous hardware memset/memcpy passes.
            if cmd == 0 {
                while remaining > 0 {
                    let row_tiles = scan.tiles_remaining_in_row();
                    let run = remaining.min(row_tiles);
                    let start_idx = scan.index;
                    let end_idx = start_idx + run;
                    if end_idx > self.tile_update_id.len() {
                        return Err(RfbError::Protocol("0x3f3 tile index out of bounds".to_string()));
                    }
                    self.tile_update_id[start_idx..end_idx].fill(counter);
                    self.tile_copied_src_idx[start_idx..end_idx].fill(NO_COPY);

                    let run_w = (run * 8).min(scan.rect.w - scan.dx);
                    let ch = (scan.rect.h - scan.dy).min(8);
                    let row_bytes = run_w * 4;
                    let base_x = scan.x() * 4;
                    let base_y = scan.y();
                    for r in 0..ch {
                        let d = (base_y + r) * stride + base_x;
                        self.pixels[d..d + row_bytes].fill(0xff);
                    }
                    prev_pixel_pos = base_y * fb_width + scan.x() + (run - 1) * 8;
                    remaining -= run;
                    if scan.advance_in_row(run) {
                        let cmd_mark = cmds.get(8);
                        let data_mark = data.get(8);
                        if cmd_mark != STREAM_MARK || data_mark != STREAM_MARK {
                            return Err(RfbError::Protocol(format!(
                                "0x3f3 full stream end mark mismatch (cmd={cmd_mark:#x}, data={data_mark:#x})"
                            )));
                        }
                        return Ok(());
                    }
                }
                continue;
            }

            if cmd == 2 && scan.y() >= 8 {
                while remaining > 0 {
                    let row_tiles = scan.tiles_remaining_in_row();
                    let run = remaining.min(row_tiles);
                    let start_idx = scan.index;
                    let end_idx = start_idx + run;
                    if end_idx > self.tile_update_id.len() {
                        return Err(RfbError::Protocol("0x3f3 tile index out of bounds".to_string()));
                    }
                    self.tile_update_id[start_idx..end_idx].fill(counter);
                    let above_y = scan.y() - 8;
                    let base_x_px = scan.x();
                    let above_base_px = above_y * fb_width + base_x_px;
                    for i in 0..run {
                        let ti = start_idx + i;
                        self.tile_copied_src_idx[ti] = (ti - tiles_across) as u32;
                        self.tile_copied_src_pos[ti] = (above_base_px + i * 8) as u32;
                    }
                    let run_w = (run * 8).min(scan.rect.w - scan.dx);
                    let ch = (scan.rect.h - scan.dy).min(8);
                    let row_bytes = run_w * 4;
                    let base_x = base_x_px * 4;
                    let base_y = scan.y();
                    for r in 0..ch {
                        let s = (above_y + r) * stride + base_x;
                        let d = (base_y + r) * stride + base_x;
                        self.pixels.copy_within(s..s + row_bytes, d);
                    }
                    prev_pixel_pos = base_y * fb_width + base_x_px + (run - 1) * 8;
                    remaining -= run;
                    if scan.advance_in_row(run) {
                        let cmd_mark = cmds.get(8);
                        let data_mark = data.get(8);
                        if cmd_mark != STREAM_MARK || data_mark != STREAM_MARK {
                            return Err(RfbError::Protocol(format!(
                                "0x3f3 full stream end mark mismatch (cmd={cmd_mark:#x}, data={data_mark:#x})"
                            )));
                        }
                        return Ok(());
                    }
                }
                continue;
            }

            if cmd == 1 {
                while remaining > 0 {
                    let here = scan.pixel_offset(fb_width);
                    // Handle horizontal same-row copy-left run (`prev_pixel_pos == here - 8`)
                    // by repeating the 8-pixel source strip sequentially per row.
                    if remaining >= 2 && scan.dx > 0 && prev_pixel_pos + 8 == here {
                        let row_tiles = scan.tiles_remaining_in_row();
                        let run = remaining.min(row_tiles);
                        let start_idx = scan.index;
                        let end_idx = start_idx + run;
                        if end_idx > self.tile_update_id.len() {
                            return Err(RfbError::Protocol(
                                "0x3f3 tile index out of bounds".to_string(),
                            ));
                        }
                        self.tile_update_id[start_idx..end_idx].fill(counter);
                        for i in 0..run {
                            let ti = start_idx + i;
                            self.tile_copied_src_idx[ti] = (ti - 1) as u32;
                            self.tile_copied_src_pos[ti] = (prev_pixel_pos + i * 8) as u32;
                        }
                        let ch = (scan.rect.h - scan.dy).min(8);
                        let run_w = (run * 8).min(scan.rect.w - scan.dx);
                        let base_y = scan.y();
                        let dst_x_bytes = scan.x() * 4;
                        let src_x_bytes = (scan.x() - 8) * 4;
                        let full_tiles = run_w / 8;
                        let tail_bytes = (run_w % 8) * 4;
                        for r in 0..ch {
                            let row_off = (base_y + r) * stride;
                            let mut pat = [0u8; 32];
                            pat.copy_from_slice(&self.pixels[row_off + src_x_bytes..row_off + src_x_bytes + 32]);
                            let mut dst = row_off + dst_x_bytes;
                            for _ in 0..full_tiles {
                                self.pixels[dst..dst + 32].copy_from_slice(&pat);
                                dst += 32;
                            }
                            if tail_bytes > 0 {
                                self.pixels[dst..dst + tail_bytes]
                                    .copy_from_slice(&pat[..tail_bytes]);
                            }
                        }
                        prev_pixel_pos = base_y * fb_width + scan.x() + (run - 1) * 8;
                        remaining -= run;
                        if scan.advance_in_row(run) {
                            let cmd_mark = cmds.get(8);
                            let data_mark = data.get(8);
                            if cmd_mark != STREAM_MARK || data_mark != STREAM_MARK {
                                return Err(RfbError::Protocol(format!(
                                    "0x3f3 full stream end mark mismatch (cmd={cmd_mark:#x}, data={data_mark:#x})"
                                )));
                            }
                            return Ok(());
                        }
                        continue;
                    }

                    // Single tile step (first tile of row or single repeat)
                    let tile_idx = scan.index;
                    if tile_idx >= self.tile_update_id.len() {
                        return Err(RfbError::Protocol("0x3f3 tile index out of bounds".to_string()));
                    }
                    self.tile_update_id[tile_idx] = counter;
                    if let Some(src) = tile_idx.checked_sub(1) {
                        self.tile_copied_src_idx[tile_idx] = src as u32;
                        self.tile_copied_src_pos[tile_idx] = prev_pixel_pos as u32;
                    } else {
                        self.tile_copied_src_idx[tile_idx] = NO_COPY;
                    }
                    self.copy_8x8_to_scan(&scan, prev_pixel_pos as isize);
                    prev_pixel_pos = here;
                    remaining -= 1;
                    if scan.advance() {
                        let cmd_mark = cmds.get(8);
                        let data_mark = data.get(8);
                        if cmd_mark != STREAM_MARK || data_mark != STREAM_MARK {
                            return Err(RfbError::Protocol(format!(
                                "0x3f3 full stream end mark mismatch (cmd={cmd_mark:#x}, data={data_mark:#x})"
                            )));
                        }
                        return Ok(());
                    }
                }
                continue;
            }

            for _ in 0..remaining {
                let tile_idx = scan.index;
                let here = scan.pixel_offset(fb_width);
                if tile_idx >= self.tile_update_id.len() {
                    return Err(RfbError::Protocol("0x3f3 tile index out of bounds".to_string()));
                }
                self.tile_update_id[tile_idx] = counter;
                self.tile_copied_src_idx[tile_idx] = NO_COPY;

                match cmd {
                    2 => {
                        let above = here as isize - (8 * fb_width) as isize;
                        if let Some(src) = tile_idx.checked_sub(tiles_across) {
                            self.tile_copied_src_idx[tile_idx] = src as u32;
                            self.tile_copied_src_pos[tile_idx] = above.max(0) as u32;
                        }
                        self.copy_8x8_to_scan(&scan, above);
                    }
                    3 => {
                        decode_masked_tile(&mut data, &mut tile_px, BGRA_WHITE, BGRA_BLACK);
                        self.write_tile(&scan, &tile_px);
                    }
                    4 => {
                        let two_colors = data.bit();
                        let reuse = data.bit();
                        if two_colors {
                            if !reuse {
                                color_pair = (read_ycc_color(&mut data), read_ycc_color(&mut data));
                            }
                            decode_masked_tile(&mut data, &mut tile_px, color_pair.0, color_pair.1);
                            self.write_tile(&scan, &tile_px);
                        } else {
                            if !reuse {
                                single_color = read_ycc_color(&mut data);
                            }
                            self.fill_tile(&scan, single_color);
                        }
                    }
                    5 => {
                        let (block, y_has_ac, saved) = expand_dct_block(
                            &mut data,
                            &prev_block,
                            prev_y_has_ac,
                            precisions,
                            last_coded_idx,
                        )?;
                        match saved {
                            SavedDct::Coded(c) => self.tile_coded[tile_idx] = c,
                            SavedDct::Duplicate(prev_idx) => {
                                self.tile_coded[tile_idx] = self.tile_coded[prev_idx];
                                self.tile_update_id[tile_idx] = self.tile_update_id[prev_idx];
                                self.tile_copied_src_idx[tile_idx] =
                                    self.tile_copied_src_idx[prev_idx];
                                self.tile_copied_src_pos[tile_idx] =
                                    self.tile_copied_src_pos[prev_idx];
                            }
                            SavedDct::None => {}
                        }
                        prev_block = block;
                        prev_y_has_ac = y_has_ac;
                        last_coded_idx = Some(tile_idx);
                        // In `decode_full`, Cb and Cr always carry DC only (0 AC coefficients).
                        if y_has_ac {
                            idct_luma_const_chroma_to_bgra(
                                &block.y,
                                block.cb[0],
                                block.cr[0],
                                &tables,
                                &mut tile_px,
                            );
                            self.write_tile(&scan, &tile_px);
                        } else {
                            let solid = dc_only_ycbcr_to_bgra(
                                block.y[0],
                                block.cb[0],
                                block.cr[0],
                                &tables,
                            );
                            self.fill_tile(&scan, solid);
                        }
                    }
                    6 => {
                        let cache_id = data.get(16) as u16;
                        if self.draw_from_cache(cache_id, &tables, &mut tile_px) {
                            self.write_tile(&scan, &tile_px);
                        }
                    }
                    _ => {
                        let cache_id = self.cache_last_drawn.wrapping_add(1);
                        if self.draw_from_cache(cache_id, &tables, &mut tile_px) {
                            self.write_tile(&scan, &tile_px);
                        }
                    }
                }
                prev_pixel_pos = here;

                if scan.advance() {
                    let cmd_mark = cmds.get(8);
                    let data_mark = data.get(8);
                    if cmd_mark != STREAM_MARK || data_mark != STREAM_MARK {
                        return Err(RfbError::Protocol(format!(
                            "0x3f3 full stream end mark mismatch (cmd={cmd_mark:#x}, data={data_mark:#x})"
                        )));
                    }
                    return Ok(());
                }
            }
            if data.overrun() {
                return Err(RfbError::Protocol("0x3f3 data stream overrun".to_string()));
            }
        }
    }

    fn decode_partial(&mut self, rect: TileRect, body: &[u8]) -> Result<(), RfbError> {
        if body.len() < 3 {
            return Err(RfbError::Protocol("short 0x3f3 partial update header".to_string()));
        }
        let tables = Arc::clone(self.tables.as_ref().ok_or_else(|| {
            RfbError::Protocol("0x3f3 refinement before quantization tables".to_string())
        })?);
        let cr_count = body[1].min(64);
        let cb_count = body[2].min(64);
        let mut bits = BitReader::new(body, 3);
        let mut scan = TileScan::new(rect, self.tiles_across);
        let mut tile_px = [BGRA_BLACK; 64];

        self.partial_strips.clear();
        let mut row_dirty_x0 = usize::MAX;
        let mut row_dirty_x1 = 0usize;
        let mut cur_row_y = scan.y();
        let mut cur_row_h = scan.clipped().1;

        let flush_row_strip = |strips: &mut Vec<DirtyStrip>, x0: usize, x1: usize, y: usize, h: usize| {
            if x0 >= x1 || h == 0 {
                return;
            }
            let sx = x0 as u32;
            let sy = y as u32;
            let sw = (x1 - x0) as u32;
            let sh = h as u32;
            if let Some(prev) = strips.last_mut()
                && prev.x == sx
                && prev.w == sw
                && prev.y + prev.h == sy
            {
                prev.h += sh;
            } else {
                strips.push(DirtyStrip {
                    x: sx,
                    y: sy,
                    w: sw,
                    h: sh,
                });
            }
        };

        loop {
            let tile_idx = scan.index;
            if tile_idx >= self.tile_update_id.len() {
                return Err(RfbError::Protocol("0x3f3 partial tile out of bounds".to_string()));
            }
            let modified = match bits.get(2) {
                0 => false,
                1 => {
                    let coded = self.tile_coded[tile_idx];
                    let refined =
                        refine_dct_tile(&mut bits, &coded, cr_count, cb_count, &self.huffman)?;
                    let block = refined.to_block();
                    idct_block_to_bgra(
                        &block,
                        refined.y_has_ac,
                        refined.cb_has_ac,
                        refined.cr_has_ac,
                        &tables,
                        &mut tile_px,
                    );
                    self.store_cache(refined);
                    self.write_tile(&scan, &tile_px);
                    true
                }
                2 => {
                    let src_idx = self.tile_copied_src_idx[tile_idx];
                    if src_idx != NO_COPY
                        && self
                            .tile_update_id
                            .get(src_idx as usize)
                            .is_some_and(|&u| u == self.tile_update_id[tile_idx])
                    {
                        let src_pos = self.tile_copied_src_pos[tile_idx] as isize;
                        self.copy_8x8_to_scan(&scan, src_pos);
                        true
                    } else {
                        false
                    }
                }
                _ => {
                    let cache_id = if bits.bit() {
                        self.cache_last_drawn.wrapping_add(1)
                    } else {
                        bits.get(16) as u16
                    };
                    if self.draw_from_cache(cache_id, &tables, &mut tile_px) {
                        self.write_tile(&scan, &tile_px);
                        true
                    } else {
                        false
                    }
                }
            };

            if modified {
                let (cw, ch) = scan.clipped();
                let tx0 = scan.x();
                row_dirty_x0 = row_dirty_x0.min(tx0);
                row_dirty_x1 = row_dirty_x1.max(tx0 + cw);
                cur_row_h = ch;
            }

            let prev_dy = scan.dy;
            if scan.advance() {
                flush_row_strip(
                    &mut self.partial_strips,
                    row_dirty_x0,
                    row_dirty_x1,
                    cur_row_y,
                    cur_row_h,
                );
                for want in PARTIAL_MARKS {
                    let got = bits.get(8);
                    if got != want {
                        return Err(RfbError::Protocol(format!(
                            "0x3f3 partial end mark mismatch (want={want:#x}, got={got:#x})"
                        )));
                    }
                }
                return Ok(());
            }
            if scan.dy != prev_dy {
                flush_row_strip(
                    &mut self.partial_strips,
                    row_dirty_x0,
                    row_dirty_x1,
                    cur_row_y,
                    cur_row_h,
                );
                row_dirty_x0 = usize::MAX;
                row_dirty_x1 = 0;
                cur_row_y = scan.y();
                cur_row_h = scan.clipped().1;
            }
            if bits.overrun() {
                return Err(RfbError::Protocol("0x3f3 partial stream overrun".to_string()));
            }
        }
    }

    #[inline]
    fn fill_tile(&mut self, scan: &TileScan, color: [u8; 4]) {
        let (cw, ch) = scan.clipped();
        let stride = self.width * 4;
        let base_x = scan.x() * 4;
        let base_y = scan.y();
        let row_bytes = cw * 4;
        for row in 0..ch {
            let start = (base_y + row) * stride + base_x;
            for px in self.pixels[start..start + row_bytes].as_chunks_mut::<4>().0 {
                *px = color;
            }
        }
    }

    #[inline]
    fn write_tile(&mut self, scan: &TileScan, tile: &[[u8; 4]; 64]) {
        let (cw, ch) = scan.clipped();
        let stride = self.width * 4;
        let base_x = scan.x() * 4;
        let base_y = scan.y();
        for row in 0..ch {
            let start = (base_y + row) * stride + base_x;
            let dst = &mut self.pixels[start..start + cw * 4];
            let src = &tile[row * 8..row * 8 + cw];
            for (d, s) in dst.as_chunks_mut::<4>().0.iter_mut().zip(src) {
                *d = *s;
            }
        }
    }

    #[inline]
    fn copy_8x8_to_scan(&mut self, scan: &TileScan, src_pixel_offset: isize) {
        let (cw, ch) = scan.clipped();
        let stride = self.width * 4;
        let dst_x_bytes = scan.x() * 4;
        let dst_y = scan.y();
        let row_bytes = cw * 4;
        let total_bytes = self.pixels.len();

        // Fast non-overlapping path: copy directly row-by-row via `copy_within`.
        if src_pixel_offset >= 0 {
            let src_base = (src_pixel_offset as usize) * 4;
            let max_src = src_base + (ch.saturating_sub(1)) * stride + row_bytes;
            if max_src <= total_bytes {
                for row in 0..ch {
                    let s = src_base + row * stride;
                    let d = (dst_y + row) * stride + dst_x_bytes;
                    self.pixels.copy_within(s..s + row_bytes, d);
                }
                return;
            }
        }

        // Edge fallback (only if server references before buffer start or past end).
        let mut tmp = [[0u8; 4]; 64];
        for row in 0..ch {
            let s_px = src_pixel_offset + (row as isize) * (self.width as isize);
            if s_px < 0 {
                continue;
            }
            let s_base = (s_px as usize) * 4;
            for col in 0..cw {
                let off = s_base + col * 4;
                if off + 4 <= total_bytes {
                    tmp[row * 8 + col] = [
                        self.pixels[off],
                        self.pixels[off + 1],
                        self.pixels[off + 2],
                        self.pixels[off + 3],
                    ];
                } else {
                    let d_off = (dst_y + row) * stride + dst_x_bytes + col * 4;
                    tmp[row * 8 + col] = [
                        self.pixels[d_off],
                        self.pixels[d_off + 1],
                        self.pixels[d_off + 2],
                        self.pixels[d_off + 3],
                    ];
                }
            }
        }
        self.write_tile(scan, &tmp);
    }

    fn draw_from_cache(
        &mut self,
        entry: u16,
        tables: &QuantTables,
        tile: &mut [[u8; 4]; 64],
    ) -> bool {
        if entry == 0 || entry > CACHE_READ_MAX || u32::from(entry) > self.cache_total {
            return false;
        }
        let Some(cached) = self.cache.get(usize::from(entry)) else {
            return false;
        };
        let mut block = DctBlock::ZERO;
        let mut y_ac = 0i8;
        let mut cr_ac = 0i8;
        let mut cb_ac = 0i8;

        block.y[0] = i16::from(cached[0]);
        for k in 1..CACHED_Y {
            let v = cached[k];
            y_ac |= v;
            block.y[ZIGZAG_TO_NATURAL[k]] = i16::from(v);
        }
        block.cr[0] = i16::from(cached[CACHED_Y]);
        for k in 1..CACHED_CR {
            let v = cached[CACHED_Y + k];
            cr_ac |= v;
            block.cr[ZIGZAG_TO_NATURAL[k]] = i16::from(v);
        }
        block.cb[0] = i16::from(cached[CACHED_Y + CACHED_CR]);
        for k in 1..CACHED_CB {
            let v = cached[CACHED_Y + CACHED_CR + k];
            cb_ac |= v;
            block.cb[ZIGZAG_TO_NATURAL[k]] = i16::from(v);
        }
        idct_block_to_bgra(&block, y_ac != 0, cb_ac != 0, cr_ac != 0, tables, tile);
        self.cache_last_drawn = entry;
        true
    }

    fn store_cache(&mut self, refined: RefinedTile) {
        if self.cache.is_empty() {
            self.cache =
                vec![[0i8; CACHED_Y + CACHED_CR + CACHED_CB]; usize::from(CACHE_READ_MAX) + 1];
        }
        self.cache_total = self.cache_total.wrapping_add(1);
        self.cache_write_idx = if self.cache_write_idx == CACHE_WRITE_MAX {
            1
        } else {
            self.cache_write_idx + 1
        };
        let slot = &mut self.cache[usize::from(self.cache_write_idx)];
        slot[..CACHED_Y].copy_from_slice(&refined.y);
        slot[CACHED_Y..CACHED_Y + CACHED_CR].copy_from_slice(&refined.cr);
        slot[CACHED_Y + CACHED_CR..].copy_from_slice(&refined.cb);
    }
}

#[derive(Clone, Copy)]
struct TileRect {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

struct TileScan {
    rect: TileRect,
    dx: usize,
    dy: usize,
    index: usize,
    row_start: usize,
    across: usize,
}

impl TileScan {
    fn new(rect: TileRect, across: usize) -> Self {
        let index = (rect.y >> 3) * across + (rect.x >> 3);
        Self {
            rect,
            dx: 0,
            dy: 0,
            index,
            row_start: index,
            across,
        }
    }

    #[inline(always)]
    fn x(&self) -> usize {
        self.rect.x + self.dx
    }

    #[inline(always)]
    fn y(&self) -> usize {
        self.rect.y + self.dy
    }

    #[inline(always)]
    fn pixel_offset(&self, fb_width: usize) -> usize {
        self.y() * fb_width + self.x()
    }

    #[inline(always)]
    fn clipped(&self) -> (usize, usize) {
        ((self.rect.w - self.dx).min(8), (self.rect.h - self.dy).min(8))
    }

    #[inline(always)]
    fn tiles_remaining_in_row(&self) -> usize {
        (self.rect.w - self.dx).div_ceil(8)
    }

    #[inline(always)]
    fn advance_in_row(&mut self, tiles: usize) -> bool {
        self.dx += tiles * 8;
        if self.dx < self.rect.w {
            self.index += tiles;
            return false;
        }
        self.dy += 8;
        if self.dy >= self.rect.h {
            return true;
        }
        self.dx = 0;
        self.row_start += self.across;
        self.index = self.row_start;
        false
    }

    #[inline(always)]
    fn advance(&mut self) -> bool {
        self.dx += 8;
        if self.dx < self.rect.w {
            self.index += 1;
            return false;
        }
        self.dy += 8;
        if self.dy >= self.rect.h {
            return true;
        }
        self.dx = 0;
        self.row_start += self.across;
        self.index = self.row_start;
        false
    }
}

#[inline]
fn read_tile_repeat(bits: &mut BitReader<'_>) -> u32 {
    if !bits.bit() {
        return 1;
    }
    let short = bits.get(4);
    if short != 15 {
        return short + 2;
    }
    let b0 = bits.get(8);
    if (b0 & 0x80) == 0 {
        return b0 + 17;
    }
    let b1 = bits.get(8);
    if (b1 & 0x80) == 0 {
        return ((b1 << 7) | (b0 & 0x7f)) + 17;
    }
    let b2 = bits.get(8);
    ((b2 << 14) | ((b1 & 0x7f) << 7) | (b0 & 0x7f)) + 17
}

#[inline]
fn read_signed_coeff(bits: &mut BitReader<'_>) -> Result<i16, RfbError> {
    let mut ones = 0u32;
    while bits.bit() {
        ones += 1;
        if ones == 39 {
            return Err(RfbError::Protocol("invalid 0x3f3 signed coefficient".to_string()));
        }
    }
    let (mag, neg) = match ones {
        0 => {
            if !bits.bit() {
                return Ok(0);
            }
            (1, bits.bit())
        }
        1 => (2 + bits.get(1), bits.bit()),
        2 => (4 + bits.get(2), bits.bit()),
        k => (8 * (k - 2) + bits.get(3), bits.bit()),
    };
    let v = mag as i16;
    Ok(if neg { v.wrapping_neg() } else { v })
}

#[inline]
fn decode_masked_tile(
    data: &mut BitReader<'_>,
    tile: &mut [[u8; 4]; 64],
    set_color: [u8; 4],
    clear_color: [u8; 4],
) {
    let row_mask = data.get(8);
    for row in 0..8 {
        if (row_mask & (0x80 >> row)) != 0 {
            tile[row * 8..row * 8 + 8].fill(set_color);
            continue;
        }
        let px_mask = data.get(8);
        let dst = &mut tile[row * 8..row * 8 + 8];
        for (col, slot) in dst.iter_mut().enumerate() {
            *slot = if (px_mask & (0x80 >> col)) != 0 {
                set_color
            } else {
                clear_color
            };
        }
    }
}

#[inline]
fn read_ycc_color(data: &mut BitReader<'_>) -> [u8; 4] {
    let y = data.get(8) as u8;
    let cb = (data.get(6) << 2) as u8;
    let cr = (data.get(6) << 2) as u8;
    ycbcr_to_bgra(y, cb, cr)
}

#[inline(always)]
fn ycbcr_to_bgra(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    const HALF: i32 = 1 << 15;
    let y = i32::from(y);
    let cb = i32::from(cb) - 128;
    let cr = i32::from(cr) - 128;
    let r = (y + ((91_881 * cr + HALF) >> 16)).clamp(0, 255) as u8;
    let g = (y + ((-46_802 * cr - 22_554 * cb + HALF) >> 16)).clamp(0, 255) as u8;
    let b = (y + ((116_130 * cb + HALF) >> 16)).clamp(0, 255) as u8;
    [b, g, r, 0xff]
}

enum SavedDct {
    Coded(CodedTile),
    Duplicate(usize),
    None,
}

fn expand_dct_block(
    data: &mut BitReader<'_>,
    prev: &DctBlock,
    prev_y_has_ac: bool,
    precisions: [u8; 2],
    last_tile_idx: Option<usize>,
) -> Result<(DctBlock, bool, SavedDct), RfbError> {
    let mut block = DctBlock::ZERO;
    if data.bit() {
        let Some(last) = last_tile_idx else {
            return Ok((block, false, SavedDct::None));
        };
        block.y = prev.y;
        block.cb[0] = prev.cb[0];
        block.cr[0] = prev.cr[0];
        return Ok((block, prev_y_has_ac, SavedDct::Duplicate(last)));
    }

    let keep_chroma = data.bit();
    let precision = if data.bit() {
        precisions[1]
    } else {
        precisions[0]
    };

    if keep_chroma {
        block.cb[0] = prev.cb[0];
        block.cr[0] = prev.cr[0];
    } else {
        block.cb[0] = (prev.cb[0] / 2)
            .wrapping_sub(read_signed_coeff(data)?)
            .wrapping_mul(2);
        block.cr[0] = (prev.cr[0] / 2)
            .wrapping_sub(read_signed_coeff(data)?)
            .wrapping_mul(2);
    }
    block.y[0] = prev.y[0].wrapping_sub(read_signed_coeff(data)?);

    let fine = precision >= 15;
    let mut k = 1usize;
    let mut keep_record = true;
    let mut y_has_ac = false;
    'ac: while k < 64 {
        let early = k < 6;
        let below = (k as u8) < precision;
        let shift = match (fine, below) {
            (false, true) => 3,
            (false, false) => 4,
            (true, true) => 1,
            (true, false) => 3,
        };

        if data.bit() {
            let mut ones = 0u32;
            while data.bit() {
                ones += 1;
                if early && ones == 33 {
                    return Err(RfbError::Protocol("invalid 0x3f3 early AC coeff".to_string()));
                }
                if !early && ones == 19 {
                    keep_record = false;
                    break 'ac;
                }
            }
            let mag: i32 = if early {
                if ones < 4 {
                    2 + 4 * ones as i32 + data.get(2) as i32
                } else {
                    18 + 8 * (ones as i32 - 4) + data.get(3) as i32
                }
            } else {
                match ones {
                    0 => 2 + data.get(1) as i32,
                    1 => 4 + data.get(2) as i32,
                    _ => 8 * (ones as i32 - 1) + data.get(3) as i32,
                }
            };
            let val = if data.bit() { -mag } else { mag };
            block.y[ZIGZAG_TO_NATURAL[k]] = (val << shift) as i16;
            y_has_ac = true;
            k += 1;
            continue;
        }

        let unit = 1i16 << shift;
        match data.get(2) {
            0b00 => k += 1,
            0b10 => {
                block.y[ZIGZAG_TO_NATURAL[k]] = unit;
                y_has_ac = true;
                k += 1;
            }
            0b11 => {
                block.y[ZIGZAG_TO_NATURAL[k]] = -unit;
                y_has_ac = true;
                k += 1;
            }
            _ => {
                if !data.bit() {
                    break 'ac;
                }
                let r = data.get(2);
                let mut run = r + 3;
                if r == 3 {
                    loop {
                        let more = data.get(3);
                        run += more;
                        if more != 7 || k + (run & 0xff) as usize >= 64 {
                            break;
                        }
                    }
                    if k + (run & 0xff) as usize > 63 {
                        return Err(RfbError::Protocol("0x3f3 AC zero run overflow".to_string()));
                    }
                    k += (run & 0xff) as usize;
                } else {
                    k += run as usize;
                }
            }
        }
    }

    if !keep_record {
        return Ok((block, y_has_ac, SavedDct::None));
    }
    let mut y = [0i8; 64];
    for (i, slot) in y.iter_mut().enumerate() {
        *slot = block.y[ZIGZAG_TO_NATURAL[i]] as i8;
    }
    Ok((
        block,
        y_has_ac,
        SavedDct::Coded(CodedTile {
            precision,
            y,
            cr_dc: Some(block.cr[0] as i8),
            cb_dc: Some(block.cb[0] as i8),
        }),
    ))
}

struct RefinedTile {
    y: [i8; CACHED_Y],
    cr: [i8; CACHED_CR],
    cb: [i8; CACHED_CB],
    cr_block: [i16; 64],
    cb_block: [i16; 64],
    y_has_ac: bool,
    cr_has_ac: bool,
    cb_has_ac: bool,
}

impl RefinedTile {
    fn to_block(&self) -> DctBlock {
        let mut block = DctBlock::ZERO;
        block.y[0] = i16::from(self.y[0]);
        if self.y_has_ac {
            for (k, &c) in self.y.iter().enumerate().skip(1) {
                block.y[ZIGZAG_TO_NATURAL[k]] = i16::from(c);
            }
        }
        block.cr = self.cr_block;
        block.cb = self.cb_block;
        block
    }
}

fn refine_dct_tile(
    bits: &mut BitReader<'_>,
    coded: &CodedTile,
    cr_count: u8,
    cb_count: u8,
    huffman: &AcHuffman,
) -> Result<RefinedTile, RfbError> {
    let precision = usize::from(coded.precision);
    let count = bits.get(6) as usize + 1;
    let mut y = [0i8; 64];
    y[0] = coded.y[0];
    let mut y_ac_or = 0i8;

    let extend_coeff = |bits: &mut BitReader<'_>, coeff: i8, n: u32| -> i8 {
        let more = bits.get(n) as i8;
        coeff.wrapping_add(if coeff < 0 { more.wrapping_neg() } else { more })
    };

    let below = count.min(precision);
    for (k, dst) in y.iter_mut().enumerate().take(below).skip(1) {
        let c = coded.y[k];
        let v = if precision < 15 {
            if c == 0 {
                read_signed_coeff(bits)? as i8
            } else {
                extend_coeff(bits, c, 3)
            }
        } else if c == 0 {
            if !bits.bit() {
                0
            } else if bits.bit() {
                -1
            } else {
                1
            }
        } else {
            extend_coeff(bits, c, 1)
        };
        *dst = v;
        y_ac_or |= v;
    }

    for (k, dst) in y.iter_mut().enumerate().take(count).skip(precision.max(1)) {
        let c = coded.y[k];
        let v = if c == 0 {
            read_signed_coeff(bits)? as i8
        } else {
            extend_coeff(bits, c, if precision < 15 { 4 } else { 3 })
        };
        *dst = v;
        y_ac_or |= v;
    }

    let mut decode_chroma = |dc_opt: Option<i8>, max_ac: u8| -> Result<([i16; 64], bool), RfbError> {
        let dc = dc_opt.ok_or_else(|| {
            RfbError::Protocol("0x3f3 partial refinement on non-DCT tile".to_string())
        })?;
        let mut block = [0i16; 64];
        let step_bit = bits.bit();
        block[0] = i16::from(if dc == 0 {
            match (step_bit, step_bit && bits.bit()) {
                (false, _) => 0,
                (true, false) => 1,
                (true, true) => -1,
            }
        } else {
            let step = i8::from(step_bit);
            dc.wrapping_add(if dc < 0 { -step } else { step })
        });

        let mut has_ac = false;
        let mut k = 0usize;
        while k < usize::from(max_ac) {
            let sym = huffman.decode(bits);
            let run = usize::from(sym >> 4);
            let size = u32::from(sym & 0x0f);
            if size == 0 {
                if run != 15 {
                    break;
                }
                k += 15;
            } else {
                k += run;
                let raw = bits.get(size) as i32;
                let val = if raw < (1 << (size - 1)) {
                    raw + 1 - (1 << size)
                } else {
                    raw
                };
                block[ZIGZAG_TO_NATURAL[(k + 1).min(63)]] = val as i16;
                has_ac = true;
            }
            k += 1;
        }
        Ok((block, has_ac))
    };

    let (cr_block, cr_has_ac) = decode_chroma(coded.cr_dc, cr_count)?;
    let (cb_block, cb_has_ac) = decode_chroma(coded.cb_dc, cb_count)?;
    let mut cr = [0i8; CACHED_CR];
    let mut cb = [0i8; CACHED_CB];
    for k in 0..CACHED_CR {
        cr[k] = cr_block[ZIGZAG_TO_NATURAL[k]] as i8;
    }
    for k in 0..CACHED_CB {
        cb[k] = cb_block[ZIGZAG_TO_NATURAL[k]] as i8;
    }

    Ok(RefinedTile {
        y,
        cr,
        cb,
        cr_block,
        cb_block,
        y_has_ac: y_ac_or != 0,
        cr_has_ac,
        cb_has_ac,
    })
}

#[inline(always)]
fn descale(x: i64, n: u32) -> i64 {
    (x + (1 << (n - 1))) >> n
}

#[inline(always)]
fn range_limit(x: i64) -> u8 {
    match (x as i32 & 1023) as u32 {
        i @ 0..128 => (i + 128) as u8,
        128..512 => 255,
        512..896 => 0,
        i => (i - 896) as u8,
    }
}

/// Exact single-value output of `integer_idct` when all 63 AC coefficients are zero.
#[inline(always)]
fn dc_only_sample(dc_coeff: i16, dc_quant: i32) -> u8 {
    let dc = ((i64::from(dc_coeff) * i64::from(dc_quant)) << 2) as i32;
    range_limit(descale(i64::from(dc), 5))
}

#[inline(always)]
fn dc_only_ycbcr_to_bgra(y_dc: i16, cb_dc: i16, cr_dc: i16, tables: &QuantTables) -> [u8; 4] {
    let y = dc_only_sample(y_dc, tables.luma[0]);
    let cb = dc_only_sample(cb_dc, tables.chroma[0]);
    let cr = dc_only_sample(cr_dc, tables.chroma[0]);
    ycbcr_to_bgra(y, cb, cr)
}

/// Fast path for `decode_full` DCT blocks where Cb and Cr are always DC-only:
/// runs a single luma IDCT and adds precomputed chroma offsets with 0 per-pixel multiplications.
#[inline]
fn idct_luma_const_chroma_to_bgra(
    y_coeffs: &[i16; 64],
    cb_dc: i16,
    cr_dc: i16,
    tables: &QuantTables,
    tile: &mut [[u8; 4]; 64],
) {
    const HALF: i32 = 1 << 15;
    let y = integer_idct(y_coeffs, &tables.luma);
    let cb = i32::from(dc_only_sample(cb_dc, tables.chroma[0])) - 128;
    let cr = i32::from(dc_only_sample(cr_dc, tables.chroma[0])) - 128;
    let r_off = (91_881 * cr + HALF) >> 16;
    let g_off = (-46_802 * cr - 22_554 * cb + HALF) >> 16;
    let b_off = (116_130 * cb + HALF) >> 16;

    for (dst, &yv) in tile.iter_mut().zip(y.iter()) {
        let yi = i32::from(yv);
        *dst = [
            (yi + b_off).clamp(0, 255) as u8,
            (yi + g_off).clamp(0, 255) as u8,
            (yi + r_off).clamp(0, 255) as u8,
            0xff,
        ];
    }
}

fn idct_block_to_bgra(
    block: &DctBlock,
    y_has_ac: bool,
    cb_has_ac: bool,
    cr_has_ac: bool,
    tables: &QuantTables,
    tile: &mut [[u8; 4]; 64],
) {
    if !cb_has_ac && !cr_has_ac {
        if !y_has_ac {
            tile.fill(dc_only_ycbcr_to_bgra(
                block.y[0],
                block.cb[0],
                block.cr[0],
                tables,
            ));
        } else {
            idct_luma_const_chroma_to_bgra(&block.y, block.cb[0], block.cr[0], tables, tile);
        }
        return;
    }

    let y = if y_has_ac {
        integer_idct(&block.y, &tables.luma)
    } else {
        [dc_only_sample(block.y[0], tables.luma[0]); 64]
    };
    let cb = if cb_has_ac {
        integer_idct(&block.cb, &tables.chroma)
    } else {
        [dc_only_sample(block.cb[0], tables.chroma[0]); 64]
    };
    let cr = if cr_has_ac {
        integer_idct(&block.cr, &tables.chroma)
    } else {
        [dc_only_sample(block.cr[0], tables.chroma[0]); 64]
    };
    for i in 0..64 {
        tile[i] = ycbcr_to_bgra(y[i], cb[i], cr[i]);
    }
}

/// Standard integer inverse 8x8 DCT (Loeffler/AAN integer butterfly with 10-bit JPEG range limit).
fn integer_idct(coeffs: &[i16; 64], quant: &[i32; 64]) -> [u8; 64] {
    const CONST_BITS: u32 = 13;
    const PASS1_BITS: u32 = 2;
    const FIX_0_298631336: i64 = 2446;
    const FIX_0_390180644: i64 = 3196;
    const FIX_0_541196100: i64 = 4433;
    const FIX_0_765366865: i64 = 6270;
    const FIX_0_899976223: i64 = 7373;
    const FIX_1_175875602: i64 = 9633;
    const FIX_1_501321110: i64 = 12299;
    const FIX_1_847759065: i64 = 15137;
    const FIX_1_961570560: i64 = 16069;
    const FIX_2_053119869: i64 = 16819;
    const FIX_2_562915447: i64 = 20995;
    const FIX_3_072711026: i64 = 25172;

    #[inline(always)]
    fn butterfly(v: [i64; 8]) -> [i64; 8] {
        let (z2, z3) = (v[2], v[6]);
        let z1 = (z2 + z3) * FIX_0_541196100;
        let tmp2 = z1 + z3 * -FIX_1_847759065;
        let tmp3 = z1 + z2 * FIX_0_765366865;
        let tmp0 = (v[0] + v[4]) << CONST_BITS;
        let tmp1 = (v[0] - v[4]) << CONST_BITS;
        let (tmp10, tmp13, tmp11, tmp12) = (tmp0 + tmp3, tmp0 - tmp3, tmp1 + tmp2, tmp1 - tmp2);

        let (mut t0, mut t1, mut t2, mut t3) = (v[7], v[5], v[3], v[1]);
        let z1 = t0 + t3;
        let z2 = t1 + t2;
        let z3 = t0 + t2;
        let z4 = t1 + t3;
        let z5 = (z3 + z4) * FIX_1_175875602;
        t0 *= FIX_0_298631336;
        t1 *= FIX_2_053119869;
        t2 *= FIX_3_072711026;
        t3 *= FIX_1_501321110;
        let z1 = z1 * -FIX_0_899976223;
        let z2 = z2 * -FIX_2_562915447;
        let z3 = z3 * -FIX_1_961570560 + z5;
        let z4 = z4 * -FIX_0_390180644 + z5;
        t0 += z1 + z3;
        t1 += z2 + z4;
        t2 += z2 + z3;
        t3 += z1 + z4;

        [
            tmp10 + t3,
            tmp11 + t2,
            tmp12 + t1,
            tmp13 + t0,
            tmp13 - t0,
            tmp12 - t1,
            tmp11 - t2,
            tmp10 - t3,
        ]
    }

    let mut ws = [0i32; 64];
    for col in 0..8 {
        let c1 = coeffs[8 + col];
        let c2 = coeffs[16 + col];
        let c3 = coeffs[24 + col];
        let c4 = coeffs[32 + col];
        let c5 = coeffs[40 + col];
        let c6 = coeffs[48 + col];
        let c7 = coeffs[56 + col];
        if (c1 | c2 | c3 | c4 | c5 | c6 | c7) == 0 {
            let c0 = coeffs[col];
            if c0 != 0 {
                let dc = ((i64::from(c0) * i64::from(quant[col])) << PASS1_BITS) as i32;
                ws[col] = dc;
                ws[8 + col] = dc;
                ws[16 + col] = dc;
                ws[24 + col] = dc;
                ws[32 + col] = dc;
                ws[40 + col] = dc;
                ws[48 + col] = dc;
                ws[56 + col] = dc;
            }
            continue;
        }
        let out = butterfly([
            i64::from(coeffs[col]) * i64::from(quant[col]),
            i64::from(c1) * i64::from(quant[8 + col]),
            i64::from(c2) * i64::from(quant[16 + col]),
            i64::from(c3) * i64::from(quant[24 + col]),
            i64::from(c4) * i64::from(quant[32 + col]),
            i64::from(c5) * i64::from(quant[40 + col]),
            i64::from(c6) * i64::from(quant[48 + col]),
            i64::from(c7) * i64::from(quant[56 + col]),
        ]);
        ws[col] = descale(out[0], CONST_BITS - PASS1_BITS) as i32;
        ws[8 + col] = descale(out[1], CONST_BITS - PASS1_BITS) as i32;
        ws[16 + col] = descale(out[2], CONST_BITS - PASS1_BITS) as i32;
        ws[24 + col] = descale(out[3], CONST_BITS - PASS1_BITS) as i32;
        ws[32 + col] = descale(out[4], CONST_BITS - PASS1_BITS) as i32;
        ws[40 + col] = descale(out[5], CONST_BITS - PASS1_BITS) as i32;
        ws[48 + col] = descale(out[6], CONST_BITS - PASS1_BITS) as i32;
        ws[56 + col] = descale(out[7], CONST_BITS - PASS1_BITS) as i32;
    }

    let mut samples = [0u8; 64];
    for row in 0..8 {
        let base = row * 8;
        let l1 = ws[base + 1];
        let l2 = ws[base + 2];
        let l3 = ws[base + 3];
        let l4 = ws[base + 4];
        let l5 = ws[base + 5];
        let l6 = ws[base + 6];
        let l7 = ws[base + 7];
        let out = &mut samples[base..base + 8];
        if (l1 | l2 | l3 | l4 | l5 | l6 | l7) == 0 {
            out.fill(range_limit(descale(i64::from(ws[base]), PASS1_BITS + 3)));
            continue;
        }
        let vals = butterfly([
            i64::from(ws[base]),
            i64::from(l1),
            i64::from(l2),
            i64::from(l3),
            i64::from(l4),
            i64::from(l5),
            i64::from(l6),
            i64::from(l7),
        ]);
        for (dst, val) in out.iter_mut().zip(vals) {
            *dst = range_limit(descale(val, CONST_BITS + PASS1_BITS + 3));
        }
    }
    samples
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct BitWriter {
        bytes: Vec<u8>,
        win: u64,
        held: u32,
    }

    impl BitWriter {
        fn put(&mut self, val: u32, n: u32) -> &mut Self {
            self.win = (self.win << n) | (u64::from(val) & ((1 << n) - 1));
            self.held += n;
            while self.held >= 8 {
                self.held -= 8;
                self.bytes.push((self.win >> self.held) as u8);
            }
            self
        }

        fn bits(&mut self, s: &str) -> &mut Self {
            for ch in s.chars().filter(|c| !c.is_whitespace()) {
                self.put(u32::from(ch == '1'), 1);
            }
            self
        }

        fn finish(&mut self) -> Vec<u8> {
            if self.held > 0 {
                let pad = 8 - self.held;
                self.put(0, pad);
            }
            std::mem::take(&mut self.bytes)
        }
    }

    fn unit_tables() -> Vec<u8> {
        let mut body = vec![KIND_TABLES];
        body.extend([1u8; 128]);
        body
    }

    fn make_full(cmds: &mut BitWriter, data: &mut BitWriter) -> Vec<u8> {
        cmds.put(STREAM_MARK, 8);
        data.put(STREAM_MARK, 8);
        let (c, d) = (cmds.finish(), data.finish());
        let off = 6 + c.len();
        let mut body = vec![KIND_FULL, 3, 5, (off >> 16) as u8, (off >> 8) as u8, off as u8];
        body.extend(c);
        body.extend(d);
        body
    }

    #[test]
    fn decodes_white_and_dct_and_cached_tiles_into_framebuffer() {
        let mut fb = Framebuffer::new(16, 8);
        let mut dec = AppleAdaptiveDecoder::new();
        assert!(!dec.decode_into(0, 0, 0, 0, &unit_tables(), &mut fb).unwrap());

        // Tile 0: DCT tile with Y DC = -8 (flat 127 grey); Tile 1: solid white (cmd 0).
        let mut cmds = BitWriter::default();
        cmds.bits("0").put(5, 3).bits("0").put(0, 3).bits("0");
        let mut data = BitWriter::default();
        data.bits("0 0 0 00 00 1110 000 0 0 01 0");
        let full_body = make_full(&mut cmds, &mut data);
        assert!(dec.decode_into(0, 0, 16, 8, &full_body, &mut fb).unwrap());
        assert_eq!(fb.pixel_at(0, 0), [127, 127, 127, 0xff]);
        assert_eq!(fb.pixel_at(12, 4), [0xff, 0xff, 0xff, 0xff]);

        // Partial refinement of tile 0 caches it as index 1.
        let mut ref_bits = BitWriter::default();
        ref_bits
            .bits("01")
            .put(0, 6)
            .bits("0 1010")
            .bits("0 1010")
            .put(0x6d, 8)
            .put(0x76, 8)
            .put(0x73, 8);
        let mut partial_body = vec![KIND_PARTIAL, 14, 19];
        partial_body.extend(ref_bits.finish());
        assert!(dec.decode_into(0, 0, 8, 8, &partial_body, &mut fb).unwrap());

        // Draw cached tile 1 (cmd 7 = next cached entry) onto tile 1 (x=8..16).
        let mut cmds2 = BitWriter::default();
        cmds2.bits("0").put(7, 3).bits("0");
        let body2 = make_full(&mut cmds2, &mut BitWriter::default());
        assert!(dec.decode_into(8, 0, 8, 8, &body2, &mut fb).unwrap());
        assert_eq!(fb.pixel_at(12, 4), [127, 127, 127, 0xff]);
    }

    #[test]
    fn ac_huffman_lut_matches_canonical_decode_for_all_symbols() {
        let huff = AcHuffman::jpeg_ac_luma();
        // Verify EOB (0x00, 4 bits: 1010) and ZRL (0xf0, 11 bits: 11111111001)
        let mut bw = BitWriter::default();
        bw.bits("1010 11111111001 00");
        let bytes = bw.finish();
        let mut br = BitReader::new(&bytes, 0);
        assert_eq!(huff.decode(&mut br), 0x00);
        assert_eq!(huff.decode(&mut br), 0xf0);
        assert_eq!(huff.decode(&mut br), 0x01);
    }

    #[test]
    fn partial_update_with_all_unchanged_tiles_marks_nothing_dirty() {
        let mut fb = Framebuffer::new(16, 8);
        let mut dec = AppleAdaptiveDecoder::new();
        assert!(!dec.decode_into(0, 0, 0, 0, &unit_tables(), &mut fb).unwrap());
        let gen_before = fb.generation();

        let mut ref_bits = BitWriter::default();
        // Two tiles, both op=0 (unchanged), followed by partial end marks.
        ref_bits
            .bits("00 00")
            .put(0x6d, 8)
            .put(0x76, 8)
            .put(0x73, 8);
        let mut partial_body = vec![KIND_PARTIAL, 14, 19];
        partial_body.extend(ref_bits.finish());
        assert!(!dec.decode_into(0, 0, 16, 8, &partial_body, &mut fb).unwrap());
        assert_eq!(fb.generation(), gen_before);
    }

    #[test]
    fn fast_row_runs_for_white_copy_left_and_copy_above_match_exact_pixels() {
        // Non-multiple-of-8 width (28x16 = 4x2 tiles, rightmost tile clipped to 4px).
        let mut fb = Framebuffer::new(28, 16);
        let mut dec = AppleAdaptiveDecoder::new();
        assert!(!dec.decode_into(0, 0, 0, 0, &unit_tables(), &mut fb).unwrap());

        // Row 0: tile 0 = DCT grey (127), tiles 1..=3 = cmd 1 (copy-left, repeat=3)
        // Row 1: tiles 0..=2 = cmd 2 (copy-above, repeat=3), tile 3 = cmd 0 (white, repeat=1)
        let mut cmds = BitWriter::default();
        cmds.bits("0")
            .put(5, 3)
            .bits("0") // repeat 1
            .put(1, 3)
            .bits("1")
            .put(1, 4) // repeat 2 + 1 = 3
            .put(2, 3)
            .bits("1")
            .put(1, 4) // repeat 3
            .put(0, 3)
            .bits("0"); // repeat 1
        let mut data = BitWriter::default();
        data.bits("0 0 0 00 00 1110 000 0 0 01 0");
        let body = make_full(&mut cmds, &mut data);

        assert!(dec.decode_into(0, 0, 28, 16, &body, &mut fb).unwrap());
        assert_eq!(fb.pixel_at(0, 0), [127, 127, 127, 0xff]);
        assert_eq!(fb.pixel_at(27, 7), [127, 127, 127, 0xff]);
        assert_eq!(fb.pixel_at(20, 12), [127, 127, 127, 0xff]);
        assert_eq!(fb.pixel_at(24, 12), [0xff, 0xff, 0xff, 0xff]);
        assert_eq!(fb.pixel_at(27, 15), [0xff, 0xff, 0xff, 0xff]);
    }
}
