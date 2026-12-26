//! Zero-copy macOS Metal surface presenter backed by double-buffered `CVPixelBuffer`s
//! (`kCVPixelFormatType_420YpCbCr8BiPlanarFullRange`), painted in a single GPU pass via
//! GPUI's `window.paint_surface` without touching the sprite texture atlas.

#![allow(unsafe_code)]

use std::ptr::{self, NonNull};
use std::time::Instant;

use blick_rfb::{RemoteCursor, RfbSession};
use objc2_core_foundation::{CFDictionary, CFRetained, CFString, CFType, kCFBooleanTrue};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane,
    CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeightOfPlane,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, kCVReturnSuccess,
};
use tracing::warn;

/// Double-buffered `IOSurface`-backed NV12 `CVPixelBuffer` pair for tear-free Metal presentation.
pub struct MetalSurface {
    buffers: [Option<CFRetained<CVPixelBuffer>>; 2],
    slot_initialized: [bool; 2],
    current_idx: usize,
    width: u32,
    height: u32,
    last_src_origin: (u32, u32),
    has_frame: bool,
}

impl Default for MetalSurface {
    fn default() -> Self {
        Self::new()
    }
}

impl MetalSurface {
    pub fn new() -> Self {
        Self {
            buffers: [None, None],
            slot_initialized: [false, false],
            current_idx: 0,
            width: 0,
            height: 0,
            last_src_origin: (0, 0),
            has_frame: false,
        }
    }

    /// Release both CoreVideo buffers (e.g. when closing a tab).
    pub fn clear(&mut self) {
        self.buffers = [None, None];
        self.slot_initialized = [false, false];
        self.width = 0;
        self.height = 0;
        self.has_frame = false;
    }

    /// Return the most recently filled `CVPixelBuffer` for `window.paint_surface`.
    pub fn current(&self) -> Option<CFRetained<CVPixelBuffer>> {
        if !self.has_frame {
            return None;
        }
        self.buffers[self.current_idx].clone()
    }

    /// Incrementally convert ONLY the dirty sub-rectangle for the back `CVPixelBuffer` slot,
    /// swap it to the front, and return `(fb_width, fb_height, cursor, nv12_us)`.
    pub fn update_from_session(
        &mut self,
        session: &RfbSession,
        src_x: u32,
        src_y: u32,
        src_w: u32,
        src_h: u32,
    ) -> (u32, u32, Option<RemoteCursor>, u64) {
        let t0 = Instant::now();
        let target_w = src_w.max(2);
        let target_h = src_h.max(2);

        if self.width != target_w || self.height != target_h || self.buffers[0].is_none() {
            self.reallocate(target_w, target_h);
        }
        if self.last_src_origin != (src_x, src_y) {
            self.last_src_origin = (src_x, src_y);
            self.slot_initialized = [false, false];
        }

        let write_idx = self.current_idx ^ 1;
        let force_full = !self.slot_initialized[write_idx];
        let Some(ref pixel_buf) = self.buffers[write_idx] else {
            let (fw, fh) = session.dimensions();
            return (fw, fh, session.cursor(), t0.elapsed().as_micros() as u64);
        };

        unsafe {
            let lock_status = CVPixelBufferLockBaseAddress(pixel_buf, CVPixelBufferLockFlags(0));
            if lock_status != kCVReturnSuccess {
                warn!(lock_status, "CVPixelBufferLockBaseAddress failed");
                let (fw, fh) = session.dimensions();
                return (fw, fh, session.cursor(), t0.elapsed().as_micros() as u64);
            }

            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 0) as *mut u8;
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 0);
            let y_height = CVPixelBufferGetHeightOfPlane(pixel_buf, 0);

            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pixel_buf, 1) as *mut u8;
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pixel_buf, 1);
            let uv_height = CVPixelBufferGetHeightOfPlane(pixel_buf, 1);

            let (fw, fh, cur) = if !y_ptr.is_null()
                && !uv_ptr.is_null()
                && y_height > 0
                && uv_height > 0
                && let Some(y_len) = y_stride.checked_mul(y_height)
                && let Some(uv_len) = uv_stride.checked_mul(uv_height)
                && y_len > 0
                && uv_len > 0
            {
                let y_plane = std::slice::from_raw_parts_mut(y_ptr, y_len);
                let uv_plane = std::slice::from_raw_parts_mut(uv_ptr, uv_len);
                let (fw, fh, cur, converted_px) = convert_session_dirty_bands(
                    session, write_idx, force_full, src_x, src_y, target_w, target_h, y_plane,
                    y_stride, uv_plane, uv_stride,
                );
                if converted_px > 0 || force_full {
                    self.slot_initialized[write_idx] = true;
                    self.current_idx = write_idx;
                    self.has_frame = true;
                }
                (fw, fh, cur)
            } else {
                let (fw, fh) = session.dimensions();
                (fw, fh, session.cursor())
            };

            CVPixelBufferUnlockBaseAddress(pixel_buf, CVPixelBufferLockFlags(0));
            (fw, fh, cur, t0.elapsed().as_micros() as u64)
        }
    }

    fn reallocate(&mut self, width: u32, height: u32) {
        self.buffers = [
            create_nv12_pixel_buffer(width as usize, height as usize),
            create_nv12_pixel_buffer(width as usize, height as usize),
        ];
        self.slot_initialized = [false, false];
        self.width = width;
        self.height = height;
        self.current_idx = 0;
        self.has_frame = false;
    }
}

fn create_nv12_pixel_buffer(width: usize, height: usize) -> Option<CFRetained<CVPixelBuffer>> {
    unsafe {
        let empty_iosurface_props: CFRetained<CFDictionary<CFString, CFType>> =
            CFDictionary::empty();
        let metal_true = kCFBooleanTrue?;

        let keys: [&CFString; 2] = [
            kCVPixelBufferIOSurfacePropertiesKey,
            kCVPixelBufferMetalCompatibilityKey,
        ];
        let vals: [&CFType; 2] = [empty_iosurface_props.as_ref(), metal_true.as_ref()];
        let attrs = CFDictionary::<CFString, CFType>::from_slices(&keys, &vals);

        let mut raw_buf: *mut CVPixelBuffer = ptr::null_mut();
        let status = CVPixelBufferCreate(
            None,
            width,
            height,
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            Some(attrs.as_opaque()),
            NonNull::from(&mut raw_buf),
        );
        if status != kCVReturnSuccess {
            warn!(status, width, height, "CVPixelBufferCreate failed");
            return None;
        }
        NonNull::new(raw_buf).map(|ptr| CFRetained::from_raw(ptr))
    }
}

/// Convert the session's dirty 64-band strips into BT.601 Full-Range NV12 planes.
/// Uses ARM64 NEON SIMD (`vld4q_u8`, 32 pixels/iteration) on Apple Silicon and falls back
/// to the safe scalar converter on x86_64 macOS.
#[allow(clippy::too_many_arguments)]
fn convert_session_dirty_bands(
    session: &RfbSession,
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
) -> (u32, u32, Option<RemoteCursor>, u64) {
    #[cfg(target_arch = "aarch64")]
    {
        session.with_dirty_crop_bgra(
            slot_idx,
            force_full,
            src_x,
            src_y,
            dst_w,
            dst_h,
            |pixels, fb_w, sx, sy, rects| {
                let mut total_px = 0u64;
                for rect in rects {
                    let (rx0, ry0, rx1, ry1) = (
                        rect.x0 as usize,
                        rect.y0 as usize,
                        rect.x1 as usize,
                        rect.y1 as usize,
                    );
                    convert_subrect_bgra_to_nv12_neon(
                        pixels, fb_w, sx, sy, rx0, ry0, rx1, ry1, y_plane, y_stride, uv_plane,
                        uv_stride,
                    );
                    total_px += ((rx1 - rx0) as u64) * ((ry1 - ry0) as u64);
                }
                total_px
            },
        )
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        session.copy_dirty_crop_to_nv12(
            slot_idx, force_full, src_x, src_y, dst_w, dst_h, y_plane, y_stride, uv_plane,
            uv_stride,
        )
    }
}

/// ARM64 NEON ITU-R BT.601 Full-Range BGRA8888 -> NV12 sub-rectangle converter.
///
/// Processes 2 rows x 16 pixels (32 pixels) per iteration via `vld4q_u8` de-interleaving
/// and exact rounding shifts matching `Framebuffer::copy_crop_to_nv12` bit-for-bit.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
fn convert_subrect_bgra_to_nv12_neon(
    pixels: &[u8],
    fb_w: usize,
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
    use std::arch::aarch64::*;

    let rx0 = rx0 & !1;
    let ry0 = ry0 & !1;
    if rx0 >= rx1 || ry0 >= ry1 {
        return;
    }
    let fb_stride = fb_w * 4;
    let even_x1 = rx1 & !1;
    let even_y1 = ry1 & !1;
    let simd_end = rx0 + ((even_x1.saturating_sub(rx0)) & !15);

    unsafe {
        let w_r = vdup_n_u8(77);
        let w_g = vdup_n_u8(150);
        let w_b = vdup_n_u8(29);
        let c_128 = vdupq_n_s16(128);

        let mut row = ry0;
        while row < even_y1 {
            let s_row0 = (sy + row) * fb_stride + sx * 4;
            let s_row1 = (sy + row + 1) * fb_stride + sx * 4;
            let y_row0 = row * y_stride;
            let uv_row = (row >> 1) * uv_stride;

            let src0 = &pixels[s_row0..s_row0 + rx1 * 4];
            let src1 = &pixels[s_row1..s_row1 + rx1 * 4];
            let (y_slice0, y_slice1) =
                y_plane[y_row0..y_row0 + y_stride + rx1].split_at_mut(y_stride);
            let dst_y0 = &mut y_slice0[..rx1];
            let dst_y1 = &mut y_slice1[..rx1];
            let dst_uv = &mut uv_plane[uv_row..uv_row + even_x1];

            let mut col = rx0;
            while col < simd_end {
                let p0 = vld4q_u8(src0.as_ptr().add(col * 4));
                let p1 = vld4q_u8(src1.as_ptr().add(col * 4));

                let (b0, g0, r0) = (p0.0, p0.1, p0.2);
                let (b1, g1, r1) = (p1.0, p1.1, p1.2);

                // Row 0 luma: Y = (77*R + 150*G + 29*B + 128) >> 8
                let y0_lo = vrshrn_n_u16::<8>(vmlal_u8(
                    vmlal_u8(vmull_u8(vget_low_u8(r0), w_r), vget_low_u8(g0), w_g),
                    vget_low_u8(b0),
                    w_b,
                ));
                let y0_hi = vrshrn_n_u16::<8>(vmlal_u8(
                    vmlal_u8(vmull_u8(vget_high_u8(r0), w_r), vget_high_u8(g0), w_g),
                    vget_high_u8(b0),
                    w_b,
                ));
                vst1q_u8(dst_y0.as_mut_ptr().add(col), vcombine_u8(y0_lo, y0_hi));

                // Row 1 luma
                let y1_lo = vrshrn_n_u16::<8>(vmlal_u8(
                    vmlal_u8(vmull_u8(vget_low_u8(r1), w_r), vget_low_u8(g1), w_g),
                    vget_low_u8(b1),
                    w_b,
                ));
                let y1_hi = vrshrn_n_u16::<8>(vmlal_u8(
                    vmlal_u8(vmull_u8(vget_high_u8(r1), w_r), vget_high_u8(g1), w_g),
                    vget_high_u8(b1),
                    w_b,
                ));
                vst1q_u8(dst_y1.as_mut_ptr().add(col), vcombine_u8(y1_lo, y1_hi));

                // 2x2 averaged R, G, B -> 8 lanes in [0, 255]
                let r_avg = vreinterpretq_s16_u16(vrshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(r0), r1)));
                let g_avg = vreinterpretq_s16_u16(vrshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(g0), g1)));
                let b_avg = vreinterpretq_s16_u16(vrshrq_n_u16::<2>(vpadalq_u8(vpaddlq_u8(b0), b1)));

                // Cb = (((128*B - 43*R - 85*G + 128) >> 8) + 128).clamp(0, 255)
                let cb_num = vmlsq_n_s16(
                    vmlsq_n_s16(vshlq_n_s16::<7>(b_avg), r_avg, 43),
                    g_avg,
                    85,
                );
                let cb_u8 = vqmovun_s16(vaddq_s16(vrshrq_n_s16::<8>(cb_num), c_128));

                // Cr = (((128*R - 107*G - 21*B + 128) >> 8) + 128).clamp(0, 255)
                let cr_num = vmlsq_n_s16(
                    vmlsq_n_s16(vshlq_n_s16::<7>(r_avg), g_avg, 107),
                    b_avg,
                    21,
                );
                let cr_u8 = vqmovun_s16(vaddq_s16(vrshrq_n_s16::<8>(cr_num), c_128));

                vst2_u8(dst_uv.as_mut_ptr().add(col), uint8x8x2_t(cb_u8, cr_u8));
                col += 16;
            }

            // Scalar tail for remaining even pixel pairs (< 16 px)
            while col < even_x1 {
                let o0 = col * 4;
                let o1 = o0 + 4;

                let (b00, g00, r00) = (
                    i32::from(src0[o0]),
                    i32::from(src0[o0 + 1]),
                    i32::from(src0[o0 + 2]),
                );
                let (b01, g01, r01) = (
                    i32::from(src0[o1]),
                    i32::from(src0[o1 + 1]),
                    i32::from(src0[o1 + 2]),
                );
                let (b10, g10, r10) = (
                    i32::from(src1[o0]),
                    i32::from(src1[o0 + 1]),
                    i32::from(src1[o0 + 2]),
                );
                let (b11, g11, r11) = (
                    i32::from(src1[o1]),
                    i32::from(src1[o1 + 1]),
                    i32::from(src1[o1 + 2]),
                );

                dst_y0[col] = ((77 * r00 + 150 * g00 + 29 * b00 + 128) >> 8) as u8;
                dst_y0[col + 1] = ((77 * r01 + 150 * g01 + 29 * b01 + 128) >> 8) as u8;
                dst_y1[col] = ((77 * r10 + 150 * g10 + 29 * b10 + 128) >> 8) as u8;
                dst_y1[col + 1] = ((77 * r11 + 150 * g11 + 29 * b11 + 128) >> 8) as u8;

                let r_avg = (r00 + r01 + r10 + r11 + 2) >> 2;
                let g_avg = (g00 + g01 + g10 + g11 + 2) >> 2;
                let b_avg = (b00 + b01 + b10 + b11 + 2) >> 2;

                dst_uv[col] =
                    (((-43 * r_avg - 85 * g_avg + 128 * b_avg + 128) >> 8) + 128).clamp(0, 255)
                        as u8;
                dst_uv[col + 1] =
                    (((128 * r_avg - 107 * g_avg - 21 * b_avg + 128) >> 8) + 128).clamp(0, 255)
                        as u8;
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
            let src = &pixels[s_row..s_row + rx1 * 4];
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
}

#[cfg(all(test, target_arch = "aarch64"))]
mod tests {
    use super::*;
    use blick_rfb::Framebuffer;

    #[test]
    fn neon_nv12_matches_scalar_reference_bit_for_bit() {
        let (w, h) = (70u32, 34u32);
        let mut fb = Framebuffer::new(w, h);
        // Populate corners (pure black, white, red, green, blue) + full gradient pattern.
        for y in 0..h {
            for x in 0..w {
                let (b, g, r) = match (x, y) {
                    (0..=3, 0..=3) => (0, 0, 0),
                    (4..=7, 0..=3) => (255, 255, 255),
                    (8..=11, 0..=3) => (0, 0, 255),
                    (12..=15, 0..=3) => (0, 255, 0),
                    (16..=19, 0..=3) => (255, 0, 0),
                    _ => (
                        ((x * 37 + y * 13) & 0xff) as u8,
                        ((x * 17 + y * 53) & 0xff) as u8,
                        ((x * 71 + y * 29) & 0xff) as u8,
                    ),
                };
                fb.put_pixel_unchecked_dirty(x, y, b, g, r);
            }
        }
        fb.mark_all_dirty();

        let stride = 96usize;
        let mut ref_y = vec![0xAAu8; stride * h as usize];
        let mut ref_uv = vec![0x55u8; stride * (h as usize / 2)];
        fb.copy_crop_to_nv12(0, 0, w, h, &mut ref_y, stride, &mut ref_uv, stride);

        let mut neon_y = vec![0xAAu8; stride * h as usize];
        let mut neon_uv = vec![0x55u8; stride * (h as usize / 2)];
        convert_subrect_bgra_to_nv12_neon(
            fb.pixels(),
            w as usize,
            0,
            0,
            0,
            0,
            w as usize,
            h as usize,
            &mut neon_y,
            stride,
            &mut neon_uv,
            stride,
        );

        assert_eq!(neon_y, ref_y, "NEON Y plane must match scalar reference bit-for-bit");
        assert_eq!(neon_uv, ref_uv, "NEON UV plane must match scalar reference bit-for-bit");
    }
}
