//! BGRA8888 framebuffer with 256x256 dirty-tile tracking for incremental GPU uploads.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Tile edge length in pixels for incremental GPU texture uploads.
pub const TILE_SIZE: u32 = 128;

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

/// CPU-side BGRA8888 framebuffer with dirty-tile tracking.
pub struct Framebuffer {
    width: u32,
    height: u32,
    /// Tightly packed BGRA8888 (`width * height * 4` bytes).
    pixels: Vec<u8>,
    tiles_x: u32,
    tiles_y: u32,
    dirty_tiles: Vec<bool>,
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
        self.bump_gen();
    }

    /// Mark all tiles overlapping the given pixel rectangle as dirty.
    pub fn mark_dirty(&mut self, x: u32, y: u32, w: u32, h: u32) {
        if w == 0 || h == 0 || self.width == 0 || self.height == 0 {
            return;
        }
        let x0 = x.min(self.width - 1);
        let y0 = y.min(self.height - 1);
        let x1 = x.saturating_add(w).min(self.width).saturating_sub(1);
        let y1 = y.saturating_add(h).min(self.height).saturating_sub(1);

        let tx0 = x0 / TILE_SIZE;
        let ty0 = y0 / TILE_SIZE;
        let tx1 = x1 / TILE_SIZE;
        let ty1 = y1 / TILE_SIZE;

        for ty in ty0..=ty1 {
            let row_off = (ty * self.tiles_x) as usize;
            for tx in tx0..=tx1 {
                self.dirty_tiles[row_off + tx as usize] = true;
            }
        }
        self.bump_gen();
    }

    /// Force every tile to be re-uploaded on the next pull (e.g. after switching windows/tabs).
    pub fn mark_all_dirty(&mut self) {
        self.dirty_tiles.fill(true);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_tile_tracking_only_emits_touched_tiles() {
        let mut fb = Framebuffer::new(300, 200);
        // Initial pull drains all 3x2 = 6 tiles (128px tiles).
        let initial = fb.pull_delta();
        assert!(initial.resized);
        assert_eq!(initial.tiles_x, 3);
        assert_eq!(initial.tiles_y, 2);
        assert_eq!(initial.dirty_tiles.len(), 6);

        // Clean pull yields 0 dirty tiles.
        let clean = fb.pull_delta();
        assert!(!clean.resized);
        assert!(clean.dirty_tiles.is_empty());

        // Touch only tile (1, 0) at x=150, y=20.
        fb.fill_rect(150, 20, 10, 10, [10, 20, 30, 255]);
        let delta = fb.pull_delta();
        assert_eq!(delta.dirty_tiles.len(), 1);
        assert_eq!(delta.dirty_tiles[0].tile_x, 1);
        assert_eq!(delta.dirty_tiles[0].tile_y, 0);
        assert_eq!(fb.pixel_at(150, 20), [10, 20, 30, 255]);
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
