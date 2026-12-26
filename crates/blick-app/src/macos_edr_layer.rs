//! Native macOS 10-bit Extended Dynamic Range (EDR) video presentation layer backed by
//! `AVSampleBufferDisplayLayer`, hosted directly on GPUI's AppKit `NSView` layer tree.
//!
//! Why a native sublayer:
//! GPUI `0.3.0`'s Metal renderer configures its window `CAMetalLayer` as 8-bit `BGRA8Unorm` and
//! restricts `window.paint_surface` to `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` (`420f`).
//! Presenting 10-bit `P010` (`x420`, BT.2020 PQ/HLG) `CVPixelBuffer`s through an
//! `AVSampleBufferDisplayLayer` lets macOS WindowServer activate full Apple XDR / EDR headroom
//! with zero pixel copies. Whenever any GPUI popover, modal, drawer, or curtain overlay is
//! visible, the layer is hidden cleanly inside a disabled-animation `CATransaction` and rendering
//! falls back seamlessly to GPUI's SDR surface behind the overlay.

#![allow(unsafe_code)]

use std::ffi::{CStr, c_void};
use std::ptr;

use gpui::{Bounds, Pixels, Window};
use objc2_core_foundation::kCFBooleanTrue;
use objc2_core_video::CVPixelBuffer;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use tracing::debug;

type OSStatus = i32;
type CFAllocatorRef = *const c_void;
type CMFormatDescriptionRef = *const c_void;
type CMSampleBufferRef = *const c_void;
type CFArrayRef = *const c_void;
type CFMutableDictionaryRef = *mut c_void;

/// `AVQueuedSampleBufferRenderingStatusFailed` (`2` in AVFoundation headers).
const AV_SAMPLE_BUFFER_STATUS_FAILED: isize = 2;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

impl CMTime {
    const INVALID: Self = Self {
        value: 0,
        timescale: 0,
        flags: 0,
        epoch: 0,
    };
}

#[repr(C)]
#[derive(Clone, Copy)]
struct CMSampleTimingInfo {
    duration: CMTime,
    presentation_time_stamp: CMTime,
    decode_time_stamp: CMTime,
}

#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
    fn objc_msgSend();
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(cf: *const c_void);
    fn CFArrayGetCount(the_array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(the_array: CFArrayRef, idx: isize) -> *const c_void;
    fn CFDictionarySetValue(
        the_dict: CFMutableDictionaryRef,
        key: *const c_void,
        value: *const c_void,
    );
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    static kCMSampleAttachmentKey_DisplayImmediately: *const c_void;

    fn CMVideoFormatDescriptionCreateForImageBuffer(
        allocator: CFAllocatorRef,
        image_buffer: *const CVPixelBuffer,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    fn CMSampleBufferCreateReadyWithImageBuffer(
        allocator: CFAllocatorRef,
        image_buffer: *const CVPixelBuffer,
        format_description: CMFormatDescriptionRef,
        sample_timing: *const CMSampleTimingInfo,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;

    fn CMSampleBufferGetSampleAttachmentsArray(
        sbuf: CMSampleBufferRef,
        create_if_necessary: u8,
    ) -> CFArrayRef;
}

#[link(name = "AVFoundation", kind = "framework")]
unsafe extern "C" {
    static AVLayerVideoGravityResizeAspect: *const c_void;
}

#[link(name = "QuartzCore", kind = "framework")]
unsafe extern "C" {}

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {}

#[inline]
unsafe fn sel(name: &CStr) -> *const c_void {
    unsafe { sel_registerName(name.as_ptr()) }
}

#[inline]
unsafe fn msg_ptr(obj: *mut c_void, selector: *const c_void) -> *mut c_void {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> *mut c_void =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector)
    }
}

#[inline]
unsafe fn msg_void(obj: *mut c_void, selector: *const c_void) {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector)
    }
}

#[inline]
unsafe fn msg_bool(obj: *mut c_void, selector: *const c_void) -> bool {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> i8 =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector) != 0
    }
}

#[inline]
unsafe fn msg_responds_to_selector(obj: *mut c_void, target_sel: *const c_void) -> bool {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void) -> i8 =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, sel(c"respondsToSelector:"), target_sel) != 0
    }
}

#[inline]
unsafe fn msg_isize(obj: *mut c_void, selector: *const c_void) -> isize {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> isize =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector)
    }
}

#[inline]
unsafe fn msg_f64(obj: *mut c_void, selector: *const c_void) -> f64 {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> f64 =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector)
    }
}

#[inline]
unsafe fn msg_set_bool(obj: *mut c_void, selector: *const c_void, value: bool) {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void, i8) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector, i8::from(value))
    }
}

#[inline]
unsafe fn msg_set_f64(obj: *mut c_void, selector: *const c_void, value: f64) {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void, f64) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector, value)
    }
}

#[inline]
unsafe fn msg_set_ptr(obj: *mut c_void, selector: *const c_void, value: *const c_void) {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector, value)
    }
}

#[inline]
unsafe fn msg_set_rect(obj: *mut c_void, selector: *const c_void, rect: CGRect) {
    unsafe {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void, CGRect) =
            std::mem::transmute(objc_msgSend as *const ());
        f(obj, selector, rect)
    }
}

/// Convert a GPUI top-left logical-point viewport rectangle into a CoreAnimation `CALayer`
/// frame rectangle (`(x, y, width, height)`), respecting the superlayer's `isGeometryFlipped`.
pub fn gpui_bounds_to_calayer_frame(
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    view_height: f32,
    geometry_flipped: bool,
) -> (f64, f64, f64, f64) {
    let w = f64::from(width.max(0.0));
    let h = f64::from(height.max(0.0));
    let x_out = f64::from(x);
    let y_out = if geometry_flipped {
        f64::from(y)
    } else {
        (f64::from(view_height) - f64::from(y) - h).max(0.0)
    };
    (x_out, y_out, w, h)
}

fn extract_ns_view(window: &Window) -> Option<*mut c_void> {
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::AppKit(appkit) => Some(appkit.ns_view.as_ptr()),
        _ => None,
    }
}

/// Returns `true` if the display hosting `window` (or macOS's main display as fallback)
/// advertises Extended Dynamic Range headroom (`maximumPotentialExtendedDynamicRangeColorComponentValue > 1.0`).
pub fn window_supports_edr(window: &Window) -> bool {
    unsafe {
        let mut screen: *mut c_void = ptr::null_mut();
        if let Some(ns_view) = extract_ns_view(window) {
            let ns_window = msg_ptr(ns_view, sel(c"window"));
            if !ns_window.is_null() {
                screen = msg_ptr(ns_window, sel(c"screen"));
            }
        }
        if screen.is_null() {
            let ns_screen_cls = objc_getClass(c"NSScreen".as_ptr());
            if !ns_screen_cls.is_null() {
                screen = msg_ptr(ns_screen_cls, sel(c"mainScreen"));
            }
        }
        if screen.is_null() {
            return false;
        }
        let edr_sel = sel(c"maximumPotentialExtendedDynamicRangeColorComponentValue");
        if !msg_responds_to_selector(screen, edr_sel) {
            return false;
        }
        let max_edr = msg_f64(screen, edr_sel);
        max_edr.is_finite() && max_edr > 1.01
    }
}

/// Native `AVSampleBufferDisplayLayer` host for zero-copy 10-bit `P010` (`x420`) EDR playback.
pub struct MacEdrLayer {
    layer: *mut c_void,
    attached_superlayer: *mut c_void,
    visible: bool,
    last_frame_key: Option<(i32, i32, i32, i32)>,
    last_presented_gen: u64,
}

impl Default for MacEdrLayer {
    fn default() -> Self {
        Self::new()
    }
}

impl MacEdrLayer {
    pub fn new() -> Self {
        Self {
            layer: ptr::null_mut(),
            attached_superlayer: ptr::null_mut(),
            visible: false,
            last_frame_key: None,
            last_presented_gen: 0,
        }
    }

    #[cfg(test)]
    pub fn is_visible(&self) -> bool {
        self.visible
    }

    /// Hide the EDR sublayer immediately without CoreAnimation implicit fade/slide transitions.
    pub fn hide(&mut self) {
        if self.layer.is_null() || !self.visible {
            return;
        }
        unsafe {
            with_disabled_ca_actions(|| {
                msg_set_bool(self.layer, sel(c"setHidden:"), true);
            });
            msg_void(self.layer, sel(c"flush"));
        }
        self.visible = false;
        self.last_presented_gen = 0;
    }

    /// Detach the EDR sublayer from the window's `NSView` layer tree (e.g. on disconnect/tab close).
    pub fn detach(&mut self) {
        if self.layer.is_null() {
            return;
        }
        unsafe {
            with_disabled_ca_actions(|| {
                msg_set_bool(self.layer, sel(c"setHidden:"), true);
                msg_void(self.layer, sel(c"flush"));
                if !self.attached_superlayer.is_null() {
                    msg_void(self.layer, sel(c"removeFromSuperlayer"));
                }
            });
        }
        self.attached_superlayer = ptr::null_mut();
        self.visible = false;
        self.last_frame_key = None;
        self.last_presented_gen = 0;
    }

    /// Synchronize sublayer bounds and enqueue a 10-bit `P010` `CVPixelBuffer` for EDR display.
    ///
    /// Returns `true` when the native EDR layer is actively displaying `pixel_buffer`, or `false`
    /// when hidden/unavailable so the caller can fall back to GPUI's SDR surface.
    pub fn sync_and_present(
        &mut self,
        window: &Window,
        viewport: Bounds<Pixels>,
        visible: bool,
        pixel_buffer: Option<(&CVPixelBuffer, u64)>,
    ) -> bool {
        let vw = f32::from(viewport.size.width);
        let vh = f32::from(viewport.size.height);
        let Some((pb, frame_gen)) = pixel_buffer else {
            self.hide();
            return false;
        };
        if !visible || vw < 2.0 || vh < 2.0 {
            self.hide();
            return false;
        }

        let Some(ns_view) = extract_ns_view(window) else {
            self.hide();
            return false;
        };

        unsafe {
            let root_layer = msg_ptr(ns_view, sel(c"layer"));
            if root_layer.is_null() {
                self.hide();
                return false;
            }

            if self.layer.is_null() && !self.init_layer() {
                return false;
            }

            if self.attached_superlayer != root_layer {
                with_disabled_ca_actions(|| {
                    if !self.attached_superlayer.is_null() {
                        msg_void(self.layer, sel(c"removeFromSuperlayer"));
                    }
                    msg_set_ptr(root_layer, sel(c"addSublayer:"), self.layer);
                });
                self.attached_superlayer = root_layer;
                self.last_frame_key = None;
            }

            let geom_flipped = msg_bool(root_layer, sel(c"isGeometryFlipped"));
            let view_height = f32::from(window.viewport_size().height);
            let (fx, fy, fw, fh) = gpui_bounds_to_calayer_frame(
                f32::from(viewport.origin.x),
                f32::from(viewport.origin.y),
                vw,
                vh,
                view_height,
                geom_flipped,
            );
            let frame_key = (
                (fx * 4.0).round() as i32,
                (fy * 4.0).round() as i32,
                (fw * 4.0).round() as i32,
                (fh * 4.0).round() as i32,
            );

            if !self.visible || self.last_frame_key != Some(frame_key) {
                let rect = CGRect {
                    origin: CGPoint { x: fx, y: fy },
                    size: CGSize {
                        width: fw,
                        height: fh,
                    },
                };
                with_disabled_ca_actions(|| {
                    msg_set_rect(self.layer, sel(c"setFrame:"), rect);
                    if !self.visible {
                        msg_set_bool(self.layer, sel(c"setHidden:"), false);
                    }
                });
                self.last_frame_key = Some(frame_key);
                self.visible = true;
            }

            if frame_gen != self.last_presented_gen {
                if enqueue_pixel_buffer(self.layer, pb) {
                    self.last_presented_gen = frame_gen;
                } else {
                    self.hide();
                    return false;
                }
            }
            true
        }
    }

    unsafe fn init_layer(&mut self) -> bool {
        unsafe {
            let cls = objc_getClass(c"AVSampleBufferDisplayLayer".as_ptr());
            if cls.is_null() {
                return false;
            }
            let alloc = msg_ptr(cls, sel(c"alloc"));
            if alloc.is_null() {
                return false;
            }
            let layer = msg_ptr(alloc, sel(c"init"));
            if layer.is_null() {
                return false;
            }
            with_disabled_ca_actions(|| {
                msg_set_ptr(
                    layer,
                    sel(c"setVideoGravity:"),
                    AVLayerVideoGravityResizeAspect,
                );
                msg_set_bool(layer, sel(c"setOpaque:"), true);
                msg_set_bool(layer, sel(c"setHidden:"), true);
                msg_set_f64(layer, sel(c"setZPosition:"), 1.0);
                let edr_sel = sel(c"setWantsExtendedDynamicRangeContent:");
                if msg_responds_to_selector(layer, edr_sel) {
                    msg_set_bool(layer, edr_sel, true);
                }
            });
            self.layer = layer;
            debug!("Initialized native AVSampleBufferDisplayLayer for 10-bit EDR playback");
            true
        }
    }
}

impl Drop for MacEdrLayer {
    fn drop(&mut self) {
        self.detach();
        if !self.layer.is_null() {
            unsafe {
                msg_void(self.layer, sel(c"release"));
            }
            self.layer = ptr::null_mut();
        }
    }
}

unsafe fn with_disabled_ca_actions(f: impl FnOnce()) {
    unsafe {
        let tx_cls = objc_getClass(c"CATransaction".as_ptr());
        if !tx_cls.is_null() {
            msg_void(tx_cls, sel(c"begin"));
            msg_set_bool(tx_cls, sel(c"setDisableActions:"), true);
            f();
            msg_void(tx_cls, sel(c"commit"));
        } else {
            f();
        }
    }
}

unsafe fn enqueue_pixel_buffer(layer: *mut c_void, pixel_buffer: &CVPixelBuffer) -> bool {
    unsafe {
        let mut fmt_desc: CMFormatDescriptionRef = ptr::null();
        let st1 = CMVideoFormatDescriptionCreateForImageBuffer(
            ptr::null(),
            pixel_buffer as *const CVPixelBuffer,
            &mut fmt_desc,
        );
        if st1 != 0 || fmt_desc.is_null() {
            return false;
        }

        let timing = CMSampleTimingInfo {
            duration: CMTime::INVALID,
            presentation_time_stamp: CMTime::INVALID,
            decode_time_stamp: CMTime::INVALID,
        };
        let mut sample_buf: CMSampleBufferRef = ptr::null();
        let st2 = CMSampleBufferCreateReadyWithImageBuffer(
            ptr::null(),
            pixel_buffer as *const CVPixelBuffer,
            fmt_desc,
            &timing,
            &mut sample_buf,
        );
        CFRelease(fmt_desc);
        if st2 != 0 || sample_buf.is_null() {
            return false;
        }

        // Display immediately with zero presentation queue latency.
        if let Some(cf_true) = kCFBooleanTrue {
            let attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buf, 1);
            if !attachments.is_null() && CFArrayGetCount(attachments) > 0 {
                let dict = CFArrayGetValueAtIndex(attachments, 0) as CFMutableDictionaryRef;
                if !dict.is_null() {
                    CFDictionarySetValue(
                        dict,
                        kCMSampleAttachmentKey_DisplayImmediately,
                        cf_true as *const _ as *const c_void,
                    );
                }
            }
        }

        let status = msg_isize(layer, sel(c"status"));
        if status == AV_SAMPLE_BUFFER_STATUS_FAILED {
            msg_void(layer, sel(c"flush"));
        }
        msg_set_ptr(layer, sel(c"enqueueSampleBuffer:"), sample_buf);
        CFRelease(sample_buf);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_gpui_bounds_for_both_flipped_and_unflipped_calayers() {
        // Flipped (top-left origin): coordinates pass through directly.
        let (x, y, w, h) = gpui_bounds_to_calayer_frame(12.0, 38.0, 1400.0, 860.0, 900.0, true);
        assert_eq!((x, y, w, h), (12.0, 38.0, 1400.0, 860.0));

        // Non-flipped (bottom-left origin): y = view_height - gpui_y - height = 900 - 38 - 860 = 2.
        let (x2, y2, w2, h2) =
            gpui_bounds_to_calayer_frame(12.0, 38.0, 1400.0, 860.0, 900.0, false);
        assert_eq!((x2, y2, w2, h2), (12.0, 2.0, 1400.0, 860.0));

        // Clamps negative dimensions and bottom overflow safely.
        let (_, y3, w3, h3) =
            gpui_bounds_to_calayer_frame(0.0, 500.0, -5.0, 600.0, 900.0, false);
        assert_eq!((y3, w3, h3), (0.0, 0.0, 600.0));
    }

    #[test]
    fn edr_layer_default_is_hidden_and_drops_cleanly() {
        let mut layer = MacEdrLayer::new();
        assert!(!layer.is_visible());
        layer.hide();
        layer.detach();
        assert!(!layer.is_visible());
    }
}
