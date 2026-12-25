//! BGRA8888 framebuffer with 256x256 dirty-tile tracking for incremental GPU uploads.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Tile edge length in pixels for incremental GPU texture uploads (non-macOS tile renderer).
pub const TILE_SIZE: u32 = 256;

/// Maximum framebuffer dimension accepted from a remote server (16K guard).
pub const MAX_FB_DIMENSION: u32 = 16_384;

/// Remote display metadata reported by `ExtendedDesktopSize` (`-308`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteScreen {
    pub id: u32,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub flags: u32,
}

/// Cursor sprite received via `RichCursor` (`-239`) or `CursorWithAlpha` (`-314`).
#[derive(Debug, Clone)]
pub struct RemoteCursor {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: u32,
    pub hotspot_y: u32,
    /// BGRA8888 premultiplied/straight alpha pixels (`width * height * 4` bytes).
    pub bgra: Arc<Vec<u8>>,
    pub generation: u64,
}

/// Extracted dirty tile ready for upload to GPUI's `RenderImage`.
#[derive(Debug, Clone)]
pub struct DirtyTile {
    pub tile_x: u32,
    pub tile_y: u32,
    pub pixel_x: u32,
    pub pixel_y: u32,
    pub width: u32,
    pub height: u32,
    /// Tightly packed BGRA8888 pixels (`width * height * 4`).
    pub bgra: Vec<u8>,
}

/// Incremental update snapshot pulled by the GPUI renderer on each repaint.
#[derive(Debug)]
pub struct FrameDelta {
    pub generation: u64,
    pub fb_width: u32,
    pub fb_height: u32,
    pub tiles_x: u32,
    pub tiles_y: u32,
    /// True if framebuffer dimensions changed since the last pull (renderer must drop old tiles).
    pub resized: bool,
    pub dirty_tiles: Vec<DirtyTile>,
    pub cursor: Option<RemoteCursor>,
}

/// Pixel bounding box (`[x0, x1) x [y0, y1)`) accumulated per double-buffered surface slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl DirtyRect {
    #[inline]
    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
}

/// CPU-side BGRA8888 framebuffer with dirty-tile and dual-slot NV12 dirty-rect tracking.
pub struct Framebuffer {
    width: u32,
    height: u32,
    /// Tightly packed BGRA8888 (`width * height * 4` bytes).
    pixels: Vec<u8>,
    tiles_x: u32,
    tiles_y: u32,
    dirty_tiles: Vec<bool>,
    /// Independent dirty bounding boxes for double-buffered GPU surfaces (slots 0 and 1).
    surface_dirty: [Option<DirtyRect>; 2],
    generation: u64,
    shared_gen: Arc<AtomicU64>,
    last_pulled_width: u32,
    last_pulled_height: u32,
    cursor: Option<RemoteCursor>,
    cursor_generation: u64,
    screens: Vec<RemoteScreen>,
}

impl Framebuffer {
    pub fn new(width: u32, height: u32) -> Self {
        Self::with_shared_gen(width, height, Arc::new(AtomicU64::new(0)))
    }

    pub fn with_shared_gen(width: u32, height: u32, shared_gen: Arc<AtomicU64>) -> Self {
        let mut fb = Self {
            width: 0,
            height: 0,
            pixels: Vec::new(),
            tiles_x: 0,
            tiles_y: 0,
            dirty_tiles: Vec::new(),
            surface_dirty: [None, None],
            generation: 0,
            shared_gen,
            last_pulled_width: 0,
            last_pulled_height: 0,
            cursor: None,
            cursor_generation: 0,
            screens: Vec::new(),
        };
        fb.resize(width, height);
        fb
    }

    fn bump_gen(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.shared_gen.store(self.generation, Ordering::Release);
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn screens(&self) -> &[RemoteScreen] {
        &self.screens
    }

    pub fn set_screens(&mut self, screens: Vec<RemoteScreen>) {
        self.screens = screens;
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        let w = width.clamp(1, MAX_FB_DIMENSION);
        let h = height.clamp(1, MAX_FB_DIMENSION);
        if self.width == w && self.height == h {
            return;
        }
        self.width = w;
        self.height = h;
        let len = (w as usize)
            .saturating_mul(h as usize)
            .saturating_mul(4);
        self.pixels = vec![0u8; len];
        // Initialize opaque dark background (BGRA: 12, 13, 16, 255).
        for px in self.pixels.as_chunks_mut::<4>().0 {
            px[0] = 16;
            px[1] = 13;
            px[2] = 12;
            px[3] = 255;
        }
        self.tiles_x = w.div_ceil(TILE_SIZE);
        self.tiles_y = h.div_ceil(TILE_SIZE);
        self.dirty_tiles = vec![true; (self.tiles_x * self.tiles_y) as usize];
        let full = DirtyRect {
            x0: 0,
            y0: 0,
            x1: w,
            y1: h,
        };
        self.surface_dirty = [Some(full), Some(full)];
        self.bump_gen();
    }

    /// Mark all tiles and both double-buffered surface slots overlapping `(x, y, w, h)` as dirty.
    pub fn mark_dirty(&mut self, x: u32, y: u32, w: u32, h: u32) {
        if w == 0 || h == 0 || self.width == 0 || self.height == 0 {
            return;
        }
        let x0 = x.min(self.width - 1);
        let y0 = y.min(self.height - 1);
        let x1_incl = x.saturating_add(w).min(self.width).saturating_sub(1);
        let y1_incl = y.saturating_add(h).min(self.height).saturating_sub(1);

        let tx0 = x0 / TILE_SIZE;
        let ty0 = y0 / TILE_SIZE;
        let tx1 = x1_incl / TILE_SIZE;
        let ty1 = y1_incl / TILE_SIZE;

        for ty in ty0..=ty1 {
            let row_off = (ty * self.tiles_x) as usize;
            for tx in tx0..=tx1 {
                self.dirty_tiles[row_off + tx as usize] = true;
            }
        }
        let rect = DirtyRect {
            x0,
            y0,
            x1: x1_incl + 1,
            y1: y1_incl + 1,
        };
        for slot in &mut self.surface_dirty {
            *slot = Some(match *slot {
                Some(prev) => prev.union(rect),
                None => rect,
            });
        }
        self.bump_gen();
    }

    /// Force every tile and both surface slots to be re-uploaded on the next pull.
    pub fn mark_all_dirty(&mut self) {
        self.dirty_tiles.fill(true);
        let full = DirtyRect {
            x0: 0,
            y0: 0,
            x1: self.width,
            y1: self.height,
        };
        self.surface_dirty = [Some(full), Some(full)];
        self.bump_gen();
    }

    /// Fill a rectangle with a single opaque BGRA pixel without marking dirty (caller marks dirty once).
    pub fn fill_rect_nodirty(&mut self, x: u32, y: u32, w: u32, h: u32, bgra: [u8; 4]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let cw = w.min(self.width - x);
        let ch = h.min(self.height - y);
        let pixel = [bgra[0], bgra[1], bgra[2], 0xff];
        let stride = (self.width as usize) * 4;
        for row in 0..ch as usize {
            let start = (y as usize + row) * stride + (x as usize) * 4;
            let row_slice = &mut self.pixels[start..start + (cw as usize) * 4];
            for px in row_slice.as_chunks_mut::<4>().0 {
                *px = pixel;
            }
        }
    }

    /// Fill a rectangle with a single opaque BGRA pixel `[b, g, r, 0xff]`.
    pub fn fill_rect(&mut self, x: u32, y: u32, w: u32, h: u32, bgra: [u8; 4]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let cw = w.min(self.width - x);
        let ch = h.min(self.height - y);
        self.fill_rect_nodirty(x, y, cw, ch, bgra);
        self.mark_dirty(x, y, cw, ch);
    }

    /// Blit tightly-packed BGRX/BGRA rows without marking dirty (caller marks dirty once).
    pub fn blit_bgrx_nodirty(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u8]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let cw = w.min(self.width - x) as usize;
        let ch = h.min(self.height - y) as usize;
        let src_stride = (w as usize) * 4;
        let dst_stride = (self.width as usize) * 4;

        for row in 0..ch {
            let s_off = row * src_stride;
            let d_off = (y as usize + row) * dst_stride + (x as usize) * 4;
            if s_off + cw * 4 > src.len() {
                break;
            }
            let s_row = &src[s_off..s_off + cw * 4];
            let d_row = &mut self.pixels[d_off..d_off + cw * 4];
            d_row.copy_from_slice(s_row);
            for px in d_row.as_chunks_mut::<4>().0 {
                px[3] = 0xff;
            }
        }
    }

    /// Blit a single row of BGRA8888 pixels without marking dirty (caller marks dirty once).
    pub fn blit_bgra_row_nodirty(&mut self, x: u32, y: u32, row_pixels: &[[u8; 4]]) {
        if y >= self.height || x >= self.width || row_pixels.is_empty() {
            return;
        }
        let cw = row_pixels.len().min((self.width - x) as usize);
        let d_off = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        let dst = &mut self.pixels[d_off..d_off + cw * 4];
        for (d_px, s_px) in dst.as_chunks_mut::<4>().0.iter_mut().zip(&row_pixels[..cw]) {
            *d_px = *s_px;
        }
    }

    /// Blit tightly-packed little-endian 16-bit RGB565 rows without marking dirty.
    pub fn blit_rgb565_le_nodirty(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u8]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let cw = w.min(self.width - x) as usize;
        let ch = h.min(self.height - y) as usize;
        let src_stride = (w as usize) * 2;
        let dst_stride = (self.width as usize) * 4;

        for row in 0..ch {
            let s_off = row * src_stride;
            if s_off + cw * 2 > src.len() {
                break;
            }
            let d_off = (y as usize + row) * dst_stride + (x as usize) * 4;
            let s_row = &src[s_off..s_off + cw * 2];
            let d_row = &mut self.pixels[d_off..d_off + cw * 4];
            for (d_px, s_px) in d_row.as_chunks_mut::<4>().0.iter_mut().zip(s_row.as_chunks::<2>().0) {
                *d_px = rgb565_le_to_bgra(*s_px);
            }
        }
    }

    /// Blit tightly-packed little-endian 16-bit RGB565 rows and mark the region dirty.
    pub fn blit_rgb565_le(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u8]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let cw = w.min(self.width - x);
        let ch = h.min(self.height - y);
        self.blit_rgb565_le_nodirty(x, y, w, h, src);
        self.mark_dirty(x, y, cw, ch);
    }

    /// Blit tightly-packed big-endian 16-bit RGB555 rows (Apple `0x3ea`) and mark dirty.
    pub fn blit_rgb555_be(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u8]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let cw = w.min(self.width - x) as usize;
        let ch = h.min(self.height - y) as usize;
        let src_stride = (w as usize) * 2;
        let dst_stride = (self.width as usize) * 4;

        for row in 0..ch {
            let s_off = row * src_stride;
            if s_off + cw * 2 > src.len() {
                break;
            }
            let d_off = (y as usize + row) * dst_stride + (x as usize) * 4;
            let s_row = &src[s_off..s_off + cw * 2];
            let d_row = &mut self.pixels[d_off..d_off + cw * 4];
            for (d_px, s_px) in d_row.as_chunks_mut::<4>().0.iter_mut().zip(s_row.as_chunks::<2>().0) {
                *d_px = rgb555_be_to_bgra(*s_px);
            }
        }
        self.mark_dirty(x, y, cw as u32, ch as u32);
    }

    /// Incrementally convert ONLY the dirty sub-rectangle for double-buffer `slot_idx` (`0` or `1`)
    /// (or the full crop when `force_full` is true) into ITU-R BT.601 Full-Range NV12 planes.
    ///
    /// Returns the number of pixels converted (`0` when `slot_idx` has no pending pixel changes).
    #[allow(clippy::too_many_arguments)]
    pub fn copy_dirty_crop_to_nv12(
        &mut self,
        slot_idx: usize,
        force_full: bool,
        src_x: u32,
        src_y: u32,
        dst_w: u32,
        dst_h: u32,
        y_plane: &mut [u8],
        y_stride: usize,
        uv_plane: &mut [u8],
        uv_stride: usize,
    ) -> u64 {
        let slot = slot_idx & 1;
        let dirty = self.surface_dirty[slot].take();
        if dst_w == 0 || dst_h == 0 || self.width == 0 || self.height == 0 {
            return 0;
        }
        let fb_w = self.width as usize;
        let fb_h = self.height as usize;
        let sx = (src_x as usize).min(fb_w.saturating_sub(1));
        let sy = (src_y as usize).min(fb_h.saturating_sub(1));
        let w = (dst_w as usize).min(fb_w - sx);
        let h = (dst_h as usize).min(fb_h - sy);

        let (rx0, ry0, rx1, ry1) = if force_full {
            (0usize, 0usize, w, h)
        } else {
            let Some(rect) = dirty else {
                return 0;
            };
            let cx0 = (rect.x0 as usize).max(sx).min(sx + w) - sx;
            let cy0 = (rect.y0 as usize).max(sy).min(sy + h) - sy;
            let cx1 = (rect.x1 as usize).max(sx).min(sx + w) - sx;
            let cy1 = (rect.y1 as usize).max(sy).min(sy + h) - sy;
            if cx0 >= cx1 || cy0 >= cy1 {
                return 0;
            }
            // Align outward to even 2x2 NV12 chroma boundaries.
            let ax0 = cx0 & !1;
            let ay0 = cy0 & !1;
            let ax1 = (cx1.saturating_add(1) & !1).min(w);
            let ay1 = (cy1.saturating_add(1) & !1).min(h);
            (ax0, ay0, ax1, ay1)
        };

        self.convert_subrect_to_nv12(
            sx, sy, rx0, ry0, rx1, ry1, y_plane, y_stride, uv_plane, uv_stride,
        );
        ((rx1 - rx0) as u64) * ((ry1 - ry0) as u64)
    }

    /// Convert a rectangular crop `(src_x, src_y, dst_w, dst_h)` of the BGRA8888 framebuffer into
    /// ITU-R BT.601 Full-Range NV12 (`kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`) planes.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_crop_to_nv12(
        &self,
        src_x: u32,
        src_y: u32,
        dst_w: u32,
        dst_h: u32,
        y_plane: &mut [u8],
        y_stride: usize,
        uv_plane: &mut [u8],
        uv_stride: usize,
    ) {
        if dst_w == 0 || dst_h == 0 || self.width == 0 || self.height == 0 {
            return;
        }
        let fb_w = self.width as usize;
        let fb_h = self.height as usize;
        let sx = (src_x as usize).min(fb_w.saturating_sub(1));
        let sy = (src_y as usize).min(fb_h.saturating_sub(1));
        let w = (dst_w as usize).min(fb_w - sx);
        let h = (dst_h as usize).min(fb_h - sy);
        self.convert_subrect_to_nv12(sx, sy, 0, 0, w, h, y_plane, y_stride, uv_plane, uv_stride);
    }

    #[allow(clippy::too_many_arguments)]
    fn convert_subrect_to_nv12(
        &self,
        sx: usize,
        sy: usize,
        rx0: usize,
        ry0: usize,
        rx1: usize,
        ry1: usize,
        y_plane: &mut [u8],
        y_stride: usize,
        uv_plane: &mut [u8],
        uv_stride: usize,
    ) {
        let fb_stride = (self.width as usize) * 4;
        let even_x1 = rx1 & !1;
        let even_y1 = ry1 & !1;

        let mut row = ry0;
        while row < even_y1 {
            let s_row0 = (sy + row) * fb_stride + sx * 4;
            let s_row1 = (sy + row + 1) * fb_stride + sx * 4;
            let y_row0 = row * y_stride;
            let uv_row = (row >> 1) * uv_stride;

            let src0 = &self.pixels[s_row0..s_row0 + rx1 * 4];
            let src1 = &self.pixels[s_row1..s_row1 + rx1 * 4];
            let (y_slice0, y_slice1) =
                y_plane[y_row0..y_row0 + y_stride + rx1].split_at_mut(y_stride);
            let dst_y0 = &mut y_slice0[..rx1];
            let dst_y1 = &mut y_slice1[..rx1];
            let dst_uv = &mut uv_plane[uv_row..uv_row + even_x1];

            let mut col = rx0;
            while col < even_x1 {
                let o0 = col * 4;
                let o1 = o0 + 4;

                let b00 = i32::from(src0[o0]);
                let g00 = i32::from(src0[o0 + 1]);
                let r00 = i32::from(src0[o0 + 2]);

                let b01 = i32::from(src0[o1]);
                let g01 = i32::from(src0[o1 + 1]);
                let r01 = i32::from(src0[o1 + 2]);

                let b10 = i32::from(src1[o0]);
                let g10 = i32::from(src1[o0 + 1]);
                let r10 = i32::from(src1[o0 + 2]);

                let b11 = i32::from(src1[o1]);
                let g11 = i32::from(src1[o1 + 1]);
                let r11 = i32::from(src1[o1 + 2]);

                dst_y0[col] = ((77 * r00 + 150 * g00 + 29 * b00 + 128) >> 8) as u8;
                dst_y0[col + 1] = ((77 * r01 + 150 * g01 + 29 * b01 + 128) >> 8) as u8;
                dst_y1[col] = ((77 * r10 + 150 * g10 + 29 * b10 + 128) >> 8) as u8;
                dst_y1[col + 1] = ((77 * r11 + 150 * g11 + 29 * b11 + 128) >> 8) as u8;

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

                let cb = (((-43 * r_avg - 85 * g_avg + 128 * b_avg + 128) >> 8) + 128).clamp(0, 255)
                    as u8;
                let cr = (((128 * r_avg - 107 * g_avg - 21 * b_avg + 128) >> 8) + 128).clamp(0, 255)
                    as u8;

                dst_uv[col] = cb;
                dst_uv[col + 1] = cr;
                col += 2;
            }

            if rx1 > even_x1 {
                let o = even_x1 * 4;
                dst_y0[even_x1] = ((77 * i32::from(src0[o + 2])
                    + 150 * i32::from(src0[o + 1])
                    + 29 * i32::from(src0[o])
                    + 128)
                    >> 8) as u8;
                dst_y1[even_x1] = ((77 * i32::from(src1[o + 2])
                    + 150 * i32::from(src1[o + 1])
                    + 29 * i32::from(src1[o])
                    + 128)
                    >> 8) as u8;
            }
            row += 2;
        }

        if ry1 > even_y1 {
            let s_row = (sy + even_y1) * fb_stride + sx * 4;
            let y_row = even_y1 * y_stride;
            let src = &self.pixels[s_row..s_row + rx1 * 4];
            let dst_y = &mut y_plane[y_row..y_row + rx1];
            for (col, y_slot) in dst_y.iter_mut().enumerate().take(rx1).skip(rx0) {
                let o = col * 4;
                *y_slot = ((77 * i32::from(src[o + 2])
                    + 150 * i32::from(src[o + 1])
                    + 29 * i32::from(src[o])
                    + 128)
                    >> 8) as u8;
            }
        }
    }

    /// Write a single opaque BGRA pixel without immediately marking dirty (caller calls `mark_dirty`).
    #[inline]
    pub fn put_pixel_unchecked_dirty(&mut self, x: u32, y: u32, b: u8, g: u8, r: u8) {
        if x < self.width && y < self.height {
            let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
            self.pixels[idx] = b;
            self.pixels[idx + 1] = g;
            self.pixels[idx + 2] = r;
            self.pixels[idx + 3] = 0xff;
        }
    }

    /// Blit tightly-packed BGRX/BGRA rows (`w * h * 4` bytes) into `(x, y, w, h)`, forcing alpha = `0xff`.
    pub fn blit_bgrx(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u8]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let cw = w.min(self.width - x) as usize;
        let ch = h.min(self.height - y) as usize;
        let src_stride = (w as usize) * 4;
        let dst_stride = (self.width as usize) * 4;

        for row in 0..ch {
            let s_off = row * src_stride;
            let d_off = (y as usize + row) * dst_stride + (x as usize) * 4;
            if s_off + cw * 4 > src.len() {
                break;
            }
            let s_row = &src[s_off..s_off + cw * 4];
            let d_row = &mut self.pixels[d_off..d_off + cw * 4];
            d_row.copy_from_slice(s_row);
            for px in d_row.as_chunks_mut::<4>().0 {
                px[3] = 0xff;
            }
        }
        self.mark_dirty(x, y, cw as u32, ch as u32);
    }

    /// Blit tightly-packed 24-bit RGB rows (`w * h * 3` bytes, e.g. decoded JPEG) into BGRA framebuffer.
    pub fn blit_rgb24(&mut self, x: u32, y: u32, w: u32, h: u32, src: &[u8]) {
        if w == 0 || h == 0 || x >= self.width || y >= self.height {
            return;
        }
        let cw = w.min(self.width - x) as usize;
        let ch = h.min(self.height - y) as usize;
        let src_stride = (w as usize) * 3;
        let dst_stride = (self.width as usize) * 4;

        for row in 0..ch {
            let s_off = row * src_stride;
            let d_off = (y as usize + row) * dst_stride + (x as usize) * 4;
            if s_off + cw * 3 > src.len() {
                break;
            }
            let s_row = &src[s_off..s_off + cw * 3];
            let d_row = &mut self.pixels[d_off..d_off + cw * 4];
            for col in 0..cw {
                d_row[col * 4] = s_row[col * 3 + 2]; // B
                d_row[col * 4 + 1] = s_row[col * 3 + 1]; // G
                d_row[col * 4 + 2] = s_row[col * 3]; // R
                d_row[col * 4 + 3] = 0xff;
            }
        }
        self.mark_dirty(x, y, cw as u32, ch as u32);
    }

    /// Execute RFB `CopyRect`: copy `(src_x, src_y, w, h)` to `(dst_x, dst_y, w, h)` safely even on overlap.
    pub fn copy_rect(&mut self, src_x: u32, src_y: u32, dst_x: u32, dst_y: u32, w: u32, h: u32) {
        if w == 0
            || h == 0
            || src_x >= self.width
            || src_y >= self.height
            || dst_x >= self.width
            || dst_y >= self.height
        {
            return;
        }
        let cw = w.min(self.width - src_x).min(self.width - dst_x) as usize;
        let ch = h.min(self.height - src_y).min(self.height - dst_y) as usize;
        let row_bytes = cw * 4;
        let stride = (self.width as usize) * 4;

        // Copy through a compact temp buffer to guarantee correctness for any overlap direction.
        let mut temp = vec![0u8; row_bytes * ch];
        for row in 0..ch {
            let s_off = (src_y as usize + row) * stride + (src_x as usize) * 4;
            temp[row * row_bytes..(row + 1) * row_bytes]
                .copy_from_slice(&self.pixels[s_off..s_off + row_bytes]);
        }
        for row in 0..ch {
            let d_off = (dst_y as usize + row) * stride + (dst_x as usize) * 4;
            self.pixels[d_off..d_off + row_bytes]
                .copy_from_slice(&temp[row * row_bytes..(row + 1) * row_bytes]);
        }
        self.mark_dirty(dst_x, dst_y, cw as u32, ch as u32);
    }

    /// Update the remote cursor bitmap.
    pub fn set_cursor(&mut self, width: u32, height: u32, hotspot_x: u32, hotspot_y: u32, bgra: Vec<u8>) {
        self.cursor_generation = self.cursor_generation.wrapping_add(1);
        if width == 0 || height == 0 {
            self.cursor = None;
        } else {
            self.cursor = Some(RemoteCursor {
                width,
                height,
                hotspot_x: hotspot_x.min(width.saturating_sub(1)),
                hotspot_y: hotspot_y.min(height.saturating_sub(1)),
                bgra: Arc::new(bgra),
                generation: self.cursor_generation,
            });
        }
        self.bump_gen();
    }

    pub fn cursor(&self) -> Option<RemoteCursor> {
        self.cursor.clone()
    }

    /// Pull all dirty tiles since the last pull and clear their dirty flags.
    pub fn pull_delta(&mut self) -> FrameDelta {
        let resized =
            self.width != self.last_pulled_width || self.height != self.last_pulled_height;
        self.last_pulled_width = self.width;
        self.last_pulled_height = self.height;

        let mut out = Vec::new();
        let stride = (self.width as usize) * 4;

        for ty in 0..self.tiles_y {
            for tx in 0..self.tiles_x {
                let idx = (ty * self.tiles_x + tx) as usize;
                if !self.dirty_tiles[idx] {
                    continue;
                }
                self.dirty_tiles[idx] = false;

                let px = tx * TILE_SIZE;
                let py = ty * TILE_SIZE;
                let tw = TILE_SIZE.min(self.width - px);
                let th = TILE_SIZE.min(self.height - py);
                let row_bytes = (tw as usize) * 4;

                let mut buf = vec![0u8; row_bytes * (th as usize)];
                for row in 0..th as usize {
                    let s_off = (py as usize + row) * stride + (px as usize) * 4;
                    let d_off = row * row_bytes;
                    buf[d_off..d_off + row_bytes]
                        .copy_from_slice(&self.pixels[s_off..s_off + row_bytes]);
                }

                out.push(DirtyTile {
                    tile_x: tx,
                    tile_y: ty,
                    pixel_x: px,
                    pixel_y: py,
                    width: tw,
                    height: th,
                    bgra: buf,
                });
            }
        }

        FrameDelta {
            generation: self.generation,
            fb_width: self.width,
            fb_height: self.height,
            tiles_x: self.tiles_x,
            tiles_y: self.tiles_y,
            resized,
            dirty_tiles: out,
            cursor: self.cursor.clone(),
        }
    }

    /// Produce a compact downscaled BGRA8888 thumbnail (`<= max_w x max_h`) for the live Observe grid.
    /// Returns `(thumb_width, thumb_height, bgra_bytes, generation)`.
    pub fn thumbnail_bgra(&self, max_w: u32, max_h: u32) -> Option<(u32, u32, Vec<u8>, u64)> {
        if self.width <= 1 || self.height <= 1 || max_w == 0 || max_h == 0 {
            return None;
        }
        let scale = (max_w as f32 / self.width as f32)
            .min(max_h as f32 / self.height as f32)
            .min(1.0);
        let tw = ((self.width as f32 * scale).round() as u32).max(1);
        let th = ((self.height as f32 * scale).round() as u32).max(1);

        let mut out = vec![0u8; (tw as usize) * (th as usize) * 4];
        let src_w = self.width as usize;
        for ty in 0..th as usize {
            let sy = (ty * (self.height as usize)) / (th as usize);
            let src_row = sy * src_w * 4;
            let dst_row = ty * (tw as usize) * 4;
            for tx in 0..tw as usize {
                let sx = (tx * src_w) / (tw as usize);
                let s = src_row + sx * 4;
                let d = dst_row + tx * 4;
                out[d..d + 4].copy_from_slice(&self.pixels[s..s + 4]);
            }
        }
        Some((tw, th, out, self.generation))
    }

    #[cfg(test)]
    pub fn pixel_at(&self, x: u32, y: u32) -> [u8; 4] {
        let idx = ((y as usize) * (self.width as usize) + (x as usize)) * 4;
        [
            self.pixels[idx],
            self.pixels[idx + 1],
            self.pixels[idx + 2],
            self.pixels[idx + 3],
        ]
    }
}

/// Convert a little-endian 16-bit RGB565 pixel to opaque BGRA8888.
#[inline]
pub fn rgb565_le_to_bgra(bytes: [u8; 2]) -> [u8; 4] {
    let v = u16::from_le_bytes(bytes);
    let r5 = ((v >> 11) & 0x1f) as u8;
    let g6 = ((v >> 5) & 0x3f) as u8;
    let b5 = (v & 0x1f) as u8;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g6 << 2) | (g6 >> 4);
    let b = (b5 << 3) | (b5 >> 2);
    [b, g, r, 0xff]
}

/// Convert a big-endian 16-bit RGB555 pixel (Apple `0x3ea`) to opaque BGRA8888.
#[inline]
pub fn rgb555_be_to_bgra(bytes: [u8; 2]) -> [u8; 4] {
    let v = u16::from_be_bytes(bytes);
    let r5 = ((v >> 10) & 0x1f) as u8;
    let g5 = ((v >> 5) & 0x1f) as u8;
    let b5 = (v & 0x1f) as u8;
    let r = (r5 << 3) | (r5 >> 2);
    let g = (g5 << 3) | (g5 >> 2);
    let b = (b5 << 3) | (b5 >> 2);
    [b, g, r, 0xff]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_tile_tracking_only_emits_touched_tiles() {
        let mut fb = Framebuffer::new(600, 400);
        // Initial pull drains all 3x2 = 6 tiles (256px tiles).
        let initial = fb.pull_delta();
        assert!(initial.resized);
        assert_eq!(initial.tiles_x, 3);
        assert_eq!(initial.tiles_y, 2);
        assert_eq!(initial.dirty_tiles.len(), 6);

        // Clean pull yields 0 dirty tiles.
        let clean = fb.pull_delta();
        assert!(!clean.resized);
        assert!(clean.dirty_tiles.is_empty());

        // Touch only tile (1, 0) at x=300, y=20.
        fb.fill_rect(300, 20, 10, 10, [10, 20, 30, 255]);
        let delta = fb.pull_delta();
        assert_eq!(delta.dirty_tiles.len(), 1);
        assert_eq!(delta.dirty_tiles[0].tile_x, 1);
        assert_eq!(delta.dirty_tiles[0].tile_y, 0);
        assert_eq!(fb.pixel_at(300, 20), [10, 20, 30, 255]);
    }

    #[test]
    fn rgb565_and_nv12_conversion_preserve_colors() {
        let mut fb = Framebuffer::new(4, 4);
        // Pure white RGB565 LE = 0xffff
        fb.blit_rgb565_le(0, 0, 2, 2, &[0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(fb.pixel_at(0, 0), [255, 255, 255, 255]);

        let mut y_plane = vec![0u8; 16];
        let mut uv_plane = vec![0u8; 8];
        fb.copy_crop_to_nv12(0, 0, 4, 4, &mut y_plane, 4, &mut uv_plane, 4);
        assert_eq!(y_plane[0], 255);
        assert_eq!(uv_plane[0], 128);
        assert_eq!(uv_plane[1], 128);

        // Dual-slot dirty-rect NV12 conversion only converts touched pixels per slot.
        let mut y0 = vec![0u8; 16];
        let mut uv0 = vec![0u8; 8];
        let mut y1 = vec![0u8; 16];
        let mut uv1 = vec![0u8; 8];
        // Initial full drain on both slots
        assert_eq!(fb.copy_dirty_crop_to_nv12(0, true, 0, 0, 4, 4, &mut y0, 4, &mut uv0, 4), 16);
        assert_eq!(fb.copy_dirty_crop_to_nv12(1, true, 0, 0, 4, 4, &mut y1, 4, &mut uv1, 4), 16);
        // Clean slots convert 0 pixels
        assert_eq!(fb.copy_dirty_crop_to_nv12(0, false, 0, 0, 4, 4, &mut y0, 4, &mut uv0, 4), 0);
        // Touch a 2x2 rect at (2, 2): both slots must convert exactly 4 pixels
        fb.fill_rect(2, 2, 2, 2, [255, 255, 255, 255]);
        assert_eq!(fb.copy_dirty_crop_to_nv12(0, false, 0, 0, 4, 4, &mut y0, 4, &mut uv0, 4), 4);
        assert_eq!(fb.copy_dirty_crop_to_nv12(1, false, 0, 0, 4, 4, &mut y1, 4, &mut uv1, 4), 4);
        assert_eq!(y0[2 * 4 + 2], 255);
        assert_eq!(y1[2 * 4 + 2], 255);
    }

    #[test]
    fn copy_rect_handles_overlapping_move() {
        let mut fb = Framebuffer::new(32, 32);
        fb.fill_rect(2, 2, 4, 4, [0xaa, 0xbb, 0xcc, 0xff]);
        fb.copy_rect(2, 2, 4, 4, 4, 4);
        assert_eq!(fb.pixel_at(4, 4), [0xaa, 0xbb, 0xcc, 0xff]);
        assert_eq!(fb.pixel_at(7, 7), [0xaa, 0xbb, 0xcc, 0xff]);
    }

    #[test]
    fn thumbnail_downscales_preserving_aspect_and_color() {
        let mut fb = Framebuffer::new(640, 320);
        fb.fill_rect(0, 0, 640, 320, [0x10, 0x20, 0x30, 0xff]);
        let (tw, th, bytes, _gen) = fb.thumbnail_bgra(160, 160).unwrap();
        assert_eq!((tw, th), (160, 80));
        assert_eq!(bytes.len(), 160 * 80 * 4);
        assert_eq!(&bytes[0..4], &[0x10, 0x20, 0x30, 0xff]);
    }
}
