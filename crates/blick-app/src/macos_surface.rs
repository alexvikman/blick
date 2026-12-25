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
    current_idx: usize,
    width: u32,
    height: u32,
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
            current_idx: 0,
            width: 0,
            height: 0,
            has_frame: false,
        }
    }

    /// Release both CoreVideo buffers (e.g. when closing a tab).
    pub fn clear(&mut self) {
        self.buffers = [None, None];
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

    /// Convert the latest framebuffer crop directly into the back `CVPixelBuffer`, swap it to
    /// the front, and return `(fb_width, fb_height, cursor, nv12_us)`.
    pub fn update_from_session(
        &mut self,
        session: &RfbSession,
        src_x: u32,
        src_y: u32,
        src_w: u32,
        src_h: u32,
    ) -> (u32, u32, Option<RemoteCursor>, u64) {
        let t0 = Instant::now();
        // NV12 requires dimensions >= 2; clamp odd edges down by 1 only when > 2 if needed,
        // while keeping full coverage on even dimensions (standard macOS resolutions are even).
        let target_w = src_w.max(2);
        let target_h = src_h.max(2);

        if self.width != target_w || self.height != target_h || self.buffers[0].is_none() {
            self.reallocate(target_w, target_h);
        }

        let write_idx = self.current_idx ^ 1;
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

            let (fw, fh, cur) =
                if !y_ptr.is_null() && !uv_ptr.is_null() && y_height > 0 && uv_height > 0 {
                    let y_plane = std::slice::from_raw_parts_mut(y_ptr, y_stride * y_height);
                    let uv_plane = std::slice::from_raw_parts_mut(uv_ptr, uv_stride * uv_height);
                    let out = session.copy_crop_to_nv12(
                        src_x, src_y, target_w, target_h, y_plane, y_stride, uv_plane, uv_stride,
                    );
                    self.current_idx = write_idx;
                    self.has_frame = true;
                    out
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
