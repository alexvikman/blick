//! Hardware-accelerated macOS VideoToolbox HEVC & H.264 decoder producing zero-copy
//! `IOSurface`-backed NV12 `CVPixelBuffer`s ready for GPUI's `window.paint_surface`.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use blick_rfb::{EncodedVideoFrame, MediaCodec};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFBooleanTrue};
use objc2_core_video::{
    CVAttachmentMode, CVPixelBuffer, CVPixelBufferGetPixelFormatType,
    kCVImageBufferColorPrimaries_ITU_R_709_2, kCVImageBufferColorPrimaries_ITU_R_2020,
    kCVImageBufferColorPrimariesKey, kCVImageBufferTransferFunction_ITU_R_709_2,
    kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ, kCVImageBufferTransferFunctionKey,
    kCVImageBufferYCbCrMatrix_ITU_R_601_4, kCVImageBufferYCbCrMatrix_ITU_R_2020,
    kCVImageBufferYCbCrMatrixKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
};
use tracing::{debug, warn};

type OSStatus = i32;
type CFAllocatorRef = *const c_void;
type CMFormatDescriptionRef = *const c_void;
type CMBlockBufferRef = *const c_void;
type CMSampleBufferRef = *const c_void;
type VTDecompressionSessionRef = *const c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}

#[repr(C)]
struct VTDecompressionOutputCallbackRecord {
    decompression_output_callback: Option<
        unsafe extern "C" fn(
            decompression_output_ref_con: *mut c_void,
            source_frame_ref_con: *mut c_void,
            status: OSStatus,
            info_flags: u32,
            image_buffer: *mut CVPixelBuffer,
            presentation_time_stamp: CMTime,
            presentation_duration: CMTime,
        ),
    >,
    decompression_output_ref_con: *mut c_void,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFAllocatorNull: CFAllocatorRef;
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMVideoFormatDescriptionCreateFromHEVCParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        extensions: *const c_void,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
        allocator: CFAllocatorRef,
        parameter_set_count: usize,
        parameter_set_pointers: *const *const u8,
        parameter_set_sizes: *const usize,
        nal_unit_header_length: i32,
        format_description_out: *mut CMFormatDescriptionRef,
    ) -> OSStatus;

    fn CMBlockBufferCreateWithMemoryBlock(
        structure_allocator: CFAllocatorRef,
        memory_block: *mut c_void,
        block_length: usize,
        block_allocator: CFAllocatorRef,
        custom_block_source: *const c_void,
        offset_to_data: usize,
        data_length: usize,
        flags: u32,
        block_buffer_out: *mut CMBlockBufferRef,
    ) -> OSStatus;

    fn CMSampleBufferCreateReady(
        allocator: CFAllocatorRef,
        data_buffer: CMBlockBufferRef,
        format_description: CMFormatDescriptionRef,
        num_samples: isize,
        num_sample_timing_entries: isize,
        sample_timing_array: *const c_void,
        num_sample_size_entries: isize,
        sample_size_array: *const usize,
        sample_buffer_out: *mut CMSampleBufferRef,
    ) -> OSStatus;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder: *const CFString;
    static kVTDecompressionPropertyKey_RealTime: *const c_void;
    static kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder: *const c_void;
    static kVTDecompressionPropertyKey_PixelTransferProperties: *const c_void;
    static kVTPixelTransferPropertyKey_DestinationColorPrimaries: *const CFString;
    static kVTPixelTransferPropertyKey_DestinationTransferFunction: *const CFString;
    static kVTPixelTransferPropertyKey_DestinationYCbCrMatrix: *const CFString;

    fn VTDecompressionSessionCreate(
        allocator: CFAllocatorRef,
        video_format_description: CMFormatDescriptionRef,
        video_decoder_specification: *const c_void,
        destination_image_buffer_attributes: *const c_void,
        output_callback: *const VTDecompressionOutputCallbackRecord,
        decompression_session_out: *mut VTDecompressionSessionRef,
    ) -> OSStatus;

    fn VTSessionSetProperty(
        session: VTDecompressionSessionRef,
        property_key: *const c_void,
        property_value: *const c_void,
    ) -> OSStatus;

    fn VTSessionCopyProperty(
        session: VTDecompressionSessionRef,
        property_key: *const c_void,
        allocator: CFAllocatorRef,
        property_value_out: *mut *const c_void,
    ) -> OSStatus;

    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;

    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

/// `kVTInvalidSessionErr` (`-12903`): VideoToolbox session invalidated (e.g. macOS sleep/wake).
const K_VT_INVALID_SESSION_ERR: OSStatus = -12903;
/// `kVTVideoDecoderMalfunctionErr` (`-12911`): VideoToolbox hardware decoder reset/malfunction.
const K_VT_DECODER_MALFUNCTION_ERR: OSStatus = -12911;

unsafe extern "C" fn vt_output_callback(
    _decompression_output_ref_con: *mut c_void,
    source_frame_ref_con: *mut c_void,
    status: OSStatus,
    _info_flags: u32,
    image_buffer: *mut CVPixelBuffer,
    _pts: CMTime,
    _duration: CMTime,
) {
    if status != 0 || image_buffer.is_null() || source_frame_ref_con.is_null() {
        return;
    }
    unsafe {
        CFRetain(image_buffer as *const c_void);
        if let Some(non_null) = NonNull::new(image_buffer) {
            let slot = &mut *(source_frame_ref_con as *mut Option<CFRetained<CVPixelBuffer>>);
            *slot = Some(CFRetained::from_raw(non_null));
        }
    }
}

/// Returns `true` when `pixel_buf` is 8-bit full-range NV12 (`420f`), which GPUI's
/// `window.paint_surface` accepts directly.
pub fn is_sdr_nv12_full_range(pixel_buf: &CVPixelBuffer) -> bool {
    CVPixelBufferGetPixelFormatType(pixel_buf) == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
}

/// Returns `true` when `pixel_buf` is 10-bit video-range `P010` (`x420`) intended for
/// native macOS EDR presentation via `AVSampleBufferDisplayLayer`.
pub fn is_hdr_p010(pixel_buf: &CVPixelBuffer) -> bool {
    CVPixelBufferGetPixelFormatType(pixel_buf) == kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
}

/// Stamp BT.2020 + PQ (ST 2084) attachments onto a 10-bit `P010` buffer if VideoToolbox did not
/// already attach a transfer function from the HEVC VUI, ensuring macOS activates EDR headroom.
fn ensure_hdr_color_attachments(pixel_buf: &CVPixelBuffer) {
    unsafe {
        if !pixel_buf.has_attachment(kCVImageBufferTransferFunctionKey) {
            pixel_buf.set_attachment(
                kCVImageBufferColorPrimariesKey,
                kCVImageBufferColorPrimaries_ITU_R_2020.as_ref(),
                CVAttachmentMode::ShouldPropagate,
            );
            pixel_buf.set_attachment(
                kCVImageBufferTransferFunctionKey,
                kCVImageBufferTransferFunction_SMPTE_ST_2084_PQ.as_ref(),
                CVAttachmentMode::ShouldPropagate,
            );
            pixel_buf.set_attachment(
                kCVImageBufferYCbCrMatrixKey,
                kCVImageBufferYCbCrMatrix_ITU_R_2020.as_ref(),
                CVAttachmentMode::ShouldPropagate,
            );
        }
    }
}

/// Hardware VideoToolbox decoder yielding Metal-compatible NV12 (`420f`) or native 10-bit EDR
/// `P010` (`x420`) `CVPixelBuffer`s, with automatic hardware tone-mapping when SDR output is active.
pub struct MacVideoDecoder {
    codec: Option<MediaCodec>,
    is_hdr: bool,
    prefer_native_edr: bool,
    output_is_p010: bool,
    hw_accelerated: bool,
    format_desc: CMFormatDescriptionRef,
    session: VTDecompressionSessionRef,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    sample_scratch: Vec<u8>,
}

/// Inspect an HEVC SPS NAL unit (excluding Annex-B start code) to detect Main 10 (`profile_idc == 2`)
/// or Main 10 compatibility flag (`general_profile_compatibility_flag[2]`).
pub fn hevc_sps_is_10bit(sps: &[u8]) -> bool {
    // 2-byte NAL header + 1 byte (vps_id:4 | max_sub_layers_minus1:3 | temporal_id_nesting:1)
    // + 1 byte (profile_space:2 | tier_flag:1 | general_profile_idc:5) + 4-byte compatibility_flags.
    if sps.len() < 4 || ((sps[0] >> 1) & 0x3f) != 33 {
        return false;
    }
    let profile_idc = sps[3] & 0x1f;
    if profile_idc == 2 {
        return true;
    }
    if sps.len() >= 8 {
        let compat = u32::from_be_bytes([sps[4], sps[5], sps[6], sps[7]]);
        // Bit 29 (MSB-first index 2) = Main 10 profile compatibility.
        if (compat & (1u32 << 29)) != 0 && profile_idc != 1 {
            return true;
        }
    }
    false
}

impl Default for MacVideoDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl MacVideoDecoder {
    pub fn new() -> Self {
        Self {
            codec: None,
            is_hdr: false,
            prefer_native_edr: false,
            output_is_p010: false,
            hw_accelerated: false,
            format_desc: ptr::null(),
            session: ptr::null(),
            vps: None,
            sps: None,
            pps: None,
            sample_scratch: Vec::with_capacity(256 * 1024),
        }
    }

    /// Returns `true` if the active VideoToolbox session confirmed hardware acceleration via
    /// `kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder`.
    pub fn is_hardware_accelerated(&self) -> bool {
        self.hw_accelerated
    }

    /// Control whether 10-bit HDR streams should decode into native `P010` (`x420`) for
    /// `AVSampleBufferDisplayLayer` EDR presentation (`true`) or hardware tone-mapped 8-bit
    /// `420f` for GPUI's `window.paint_surface` (`false`).
    pub fn set_prefer_native_edr(&mut self, enable: bool) {
        if self.prefer_native_edr != enable {
            self.prefer_native_edr = enable;
        }
    }

    pub fn reset(&mut self) {
        unsafe {
            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
                self.session = ptr::null();
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc);
                self.format_desc = ptr::null();
            }
        }
        self.codec = None;
        self.is_hdr = false;
        self.output_is_p010 = false;
        self.hw_accelerated = false;
        self.vps = None;
        self.sps = None;
        self.pps = None;
    }

    /// Decode one complete HEVC or H.264 access unit into an `IOSurface`-backed `CVPixelBuffer`.
    pub fn decode(&mut self, frame: &EncodedVideoFrame) -> Option<CFRetained<CVPixelBuffer>> {
        if self.codec != Some(frame.codec) {
            self.reset();
            self.codec = Some(frame.codec);
        }

        let mut params_changed = false;
        self.sample_scratch.clear();

        for nal in &frame.nalus {
            if nal.is_empty() {
                continue;
            }
            match frame.codec {
                MediaCodec::Hevc => {
                    let kind = (nal[0] >> 1) & 0x3f;
                    match kind {
                        32 => {
                            if self.vps.as_deref() != Some(nal.as_slice()) {
                                self.vps = Some(nal.clone());
                                params_changed = true;
                            }
                            continue;
                        }
                        33 => {
                            if self.sps.as_deref() != Some(nal.as_slice()) {
                                self.sps = Some(nal.clone());
                                params_changed = true;
                            }
                            continue;
                        }
                        34 => {
                            if self.pps.as_deref() != Some(nal.as_slice()) {
                                self.pps = Some(nal.clone());
                                params_changed = true;
                            }
                            continue;
                        }
                        _ => {}
                    }
                }
                MediaCodec::H264 => {
                    let kind = nal[0] & 0x1f;
                    match kind {
                        7 => {
                            if self.sps.as_deref() != Some(nal.as_slice()) {
                                self.sps = Some(nal.clone());
                                params_changed = true;
                            }
                            continue;
                        }
                        8 => {
                            if self.pps.as_deref() != Some(nal.as_slice()) {
                                self.pps = Some(nal.clone());
                                params_changed = true;
                            }
                            continue;
                        }
                        _ => {}
                    }
                }
            }

            let len_be = (nal.len() as u32).to_be_bytes();
            self.sample_scratch.extend_from_slice(&len_be);
            self.sample_scratch.extend_from_slice(nal);
        }

        let sps_hdr = frame.codec == MediaCodec::Hevc
            && self.sps.as_deref().is_some_and(hevc_sps_is_10bit);
        let want_hdr = frame.is_hdr || sps_hdr;
        let want_p010 = want_hdr && self.prefer_native_edr;
        if want_hdr != self.is_hdr || want_p010 != self.output_is_p010 {
            self.is_hdr = want_hdr;
            self.output_is_p010 = want_p010;
            params_changed = true;
        }

        if (params_changed || self.session.is_null()) && !self.rebuild_session(frame.codec) {
            return None;
        }
        if self.session.is_null() || self.sample_scratch.is_empty() {
            return None;
        }

        let (mut buf, status) = self.decode_length_prefixed_sample();
        // Recover automatically after macOS sleep/wake or GPU switch invalidates the VT session.
        if buf.is_none()
            && matches!(status, K_VT_INVALID_SESSION_ERR | K_VT_DECODER_MALFUNCTION_ERR)
            && self.rebuild_session(frame.codec)
        {
            warn!(
                status,
                codec = frame.codec.label(),
                "VideoToolbox session invalidated; rebuilt decoder session"
            );
            buf = self.decode_length_prefixed_sample().0;
        }
        let buf = buf?;
        if is_hdr_p010(&buf) {
            ensure_hdr_color_attachments(&buf);
        }
        Some(buf)
    }

    fn rebuild_session(&mut self, codec: MediaCodec) -> bool {
        let param_sets: Vec<&[u8]> = match codec {
            MediaCodec::Hevc => {
                let (Some(v), Some(s), Some(p)) =
                    (self.vps.as_deref(), self.sps.as_deref(), self.pps.as_deref())
                else {
                    return false;
                };
                vec![v, s, p]
            }
            MediaCodec::H264 => {
                let (Some(s), Some(p)) = (self.sps.as_deref(), self.pps.as_deref()) else {
                    return false;
                };
                vec![s, p]
            }
        };

        let ptrs: Vec<*const u8> = param_sets.iter().map(|s| s.as_ptr()).collect();
        let sizes: Vec<usize> = param_sets.iter().map(|s| s.len()).collect();

        unsafe {
            let mut new_fmt: CMFormatDescriptionRef = ptr::null();
            let status = match codec {
                MediaCodec::Hevc => CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                    ptr::null(),
                    ptrs.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    ptr::null(),
                    &mut new_fmt,
                ),
                MediaCodec::H264 => CMVideoFormatDescriptionCreateFromH264ParameterSets(
                    ptr::null(),
                    ptrs.len(),
                    ptrs.as_ptr(),
                    sizes.as_ptr(),
                    4,
                    &mut new_fmt,
                ),
            };
            if status != 0 || new_fmt.is_null() {
                warn!(status, codec = codec.label(), "Failed to create CMVideoFormatDescription");
                return false;
            }

            let empty_iosurface: CFRetained<CFDictionary<CFString, CFType>> = CFDictionary::empty();
            let Some(metal_true) = kCFBooleanTrue else {
                CFRelease(new_fmt);
                return false;
            };
            let target_pix_fmt = if self.output_is_p010 {
                kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange
            } else {
                kCVPixelFormatType_420YpCbCr8BiPlanarFullRange
            };
            let pix_fmt = CFNumber::new_i32(target_pix_fmt as i32);
            let keys: [&CFString; 3] = [
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferIOSurfacePropertiesKey,
                kCVPixelBufferMetalCompatibilityKey,
            ];
            let vals: [&CFType; 3] = [
                pix_fmt.as_ref(),
                empty_iosurface.as_ref(),
                metal_true.as_ref(),
            ];
            let dest_attrs = CFDictionary::<CFString, CFType>::from_slices(&keys, &vals);

            let spec_keys: [&CFString; 1] =
                [&*kVTVideoDecoderSpecification_EnableHardwareAcceleratedVideoDecoder];
            let spec_vals: [&CFType; 1] = [metal_true.as_ref()];
            let decoder_spec = CFDictionary::<CFString, CFType>::from_slices(&spec_keys, &spec_vals);

            let cb = VTDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(vt_output_callback),
                decompression_output_ref_con: ptr::null_mut(),
            };

            let mut new_session: VTDecompressionSessionRef = ptr::null();
            let s_status = VTDecompressionSessionCreate(
                ptr::null(),
                new_fmt,
                CFRetained::as_ptr(&decoder_spec).as_ptr() as *const c_void,
                CFRetained::as_ptr(&dest_attrs).as_ptr() as *const c_void,
                &cb,
                &mut new_session,
            );
            if s_status != 0 || new_session.is_null() {
                warn!(
                    status = s_status,
                    codec = codec.label(),
                    "VTDecompressionSessionCreate failed"
                );
                CFRelease(new_fmt);
                return false;
            }

            let _ = VTSessionSetProperty(
                new_session,
                kVTDecompressionPropertyKey_RealTime,
                metal_true as *const _ as *const c_void,
            );

            // For 10-bit HDR HEVC streams rendered via GPUI's 8-bit SDR Metal surface, configure
            // hardware pixel-transfer tone-mapping into Rec.709 / BT.601 full-range NV12 (`420f`).
            // When native 10-bit EDR (`x420` / `P010`) is active, preserve native BT.2020 PQ/HLG!
            if self.is_hdr && !self.output_is_p010 {
                let pt_keys: [&CFString; 3] = [
                    &*kVTPixelTransferPropertyKey_DestinationColorPrimaries,
                    &*kVTPixelTransferPropertyKey_DestinationTransferFunction,
                    &*kVTPixelTransferPropertyKey_DestinationYCbCrMatrix,
                ];
                let pt_vals: [&CFType; 3] = [
                    kCVImageBufferColorPrimaries_ITU_R_709_2.as_ref(),
                    kCVImageBufferTransferFunction_ITU_R_709_2.as_ref(),
                    kCVImageBufferYCbCrMatrix_ITU_R_601_4.as_ref(),
                ];
                let pt_dict = CFDictionary::<CFString, CFType>::from_slices(&pt_keys, &pt_vals);
                let _ = VTSessionSetProperty(
                    new_session,
                    kVTDecompressionPropertyKey_PixelTransferProperties,
                    CFRetained::as_ptr(&pt_dict).as_ptr() as *const c_void,
                );
            }

            let mut hw_prop: *const c_void = ptr::null();
            let hw_accelerated = if VTSessionCopyProperty(
                new_session,
                kVTDecompressionPropertyKey_UsingHardwareAcceleratedVideoDecoder,
                ptr::null(),
                &mut hw_prop,
            ) == 0
                && !hw_prop.is_null()
            {
                let v = CFBooleanGetValue(hw_prop) != 0;
                CFRelease(hw_prop);
                v
            } else {
                false
            };

            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc);
            }
            self.format_desc = new_fmt;
            self.session = new_session;
            self.hw_accelerated = hw_accelerated;
            debug!(
                codec = codec.label(),
                hdr = self.is_hdr,
                p010_edr = self.output_is_p010,
                hw_accelerated,
                "VideoToolbox decoder session ready"
            );
            true
        }
    }

    fn decode_length_prefixed_sample(&mut self) -> (Option<CFRetained<CVPixelBuffer>>, OSStatus) {
        const MAX_SAMPLE_BYTES: usize = 32 * 1024 * 1024;
        let len = self.sample_scratch.len();
        if len == 0
            || len > MAX_SAMPLE_BYTES
            || self.session.is_null()
            || self.format_desc.is_null()
        {
            return (None, -1);
        }
        unsafe {
            // Zero-copy CMBlockBuffer wrapping `self.sample_scratch` via `kCFAllocatorNull`.
            // Safe because `VTDecompressionSessionDecodeFrame` runs synchronously (`flags = 0`)
            // and both `sample` and `block` are released before this method returns.
            let mut block: CMBlockBufferRef = ptr::null();
            let st1 = CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                self.sample_scratch.as_mut_ptr() as *mut c_void,
                len,
                kCFAllocatorNull,
                ptr::null(),
                0,
                len,
                0,
                &mut block,
            );
            if st1 != 0 || block.is_null() {
                return (None, st1);
            }

            let sample_size = len;
            let mut sample: CMSampleBufferRef = ptr::null();
            let st3 = CMSampleBufferCreateReady(
                ptr::null(),
                block,
                self.format_desc,
                1,
                0,
                ptr::null(),
                1,
                &sample_size,
                &mut sample,
            );
            CFRelease(block);
            if st3 != 0 || sample.is_null() {
                return (None, st3);
            }

            let mut out_buf: Option<CFRetained<CVPixelBuffer>> = None;
            let mut info_flags: u32 = 0;
            let st4 = VTDecompressionSessionDecodeFrame(
                self.session,
                sample,
                0, // synchronous decode: callback completes before this call returns
                (&mut out_buf as *mut Option<CFRetained<CVPixelBuffer>>) as *mut c_void,
                &mut info_flags,
            );
            CFRelease(sample);
            if st4 != 0 {
                debug!(status = st4, "VTDecompressionSessionDecodeFrame returned non-zero");
            }
            (out_buf, st4)
        }
    }
}

impl Drop for MacVideoDecoder {
    fn drop(&mut self) {
        self.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_sps_detects_main10_hdr_vs_main8_sdr() {
        // HEVC SPS NAL header = (33 << 1) = 0x42, 0x01; byte 3 low 5 bits = general_profile_idc.
        let sps_main8 = [0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x00];
        let sps_main10 = [0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x00];
        let non_sps = [0x40, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x00]; // VPS (32)
        assert!(!hevc_sps_is_10bit(&sps_main8));
        assert!(hevc_sps_is_10bit(&sps_main10));
        assert!(!hevc_sps_is_10bit(&non_sps));
    }

    #[test]
    fn pixel_format_fourcc_constants_match_corevideo() {
        assert_eq!(
            kCVPixelFormatType_420YpCbCr10BiPlanarVideoRange,
            u32::from_be_bytes(*b"x420")
        );
        assert_eq!(
            kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
            u32::from_be_bytes(*b"420f")
        );
    }
}
