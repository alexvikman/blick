//! Hardware-accelerated macOS VideoToolbox HEVC & H.264 decoder producing zero-copy
//! `IOSurface`-backed NV12 `CVPixelBuffer`s ready for GPUI's `window.paint_surface`.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use blick_rfb::{EncodedVideoFrame, MediaCodec};
use objc2_core_foundation::{CFDictionary, CFNumber, CFRetained, CFString, CFType, kCFBooleanTrue};
use objc2_core_video::{
    CVPixelBuffer, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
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
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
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

    fn CMBlockBufferReplaceDataBytes(
        source_bytes: *const c_void,
        destination_buffer: CMBlockBufferRef,
        offset_into_destination: usize,
        data_length: usize,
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
    static kVTDecompressionPropertyKey_RealTime: *const c_void;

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

    fn VTDecompressionSessionDecodeFrame(
        session: VTDecompressionSessionRef,
        sample_buffer: CMSampleBufferRef,
        decode_flags: u32,
        source_frame_ref_con: *mut c_void,
        info_flags_out: *mut u32,
    ) -> OSStatus;

    fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
}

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

/// Hardware VideoToolbox decoder yielding Metal-compatible NV12 `CVPixelBuffer`s.
pub struct MacVideoDecoder {
    codec: Option<MediaCodec>,
    format_desc: CMFormatDescriptionRef,
    session: VTDecompressionSessionRef,
    vps: Option<Vec<u8>>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    sample_scratch: Vec<u8>,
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
            format_desc: ptr::null(),
            session: ptr::null(),
            vps: None,
            sps: None,
            pps: None,
            sample_scratch: Vec::with_capacity(256 * 1024),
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

        if (params_changed || self.session.is_null()) && !self.rebuild_session(frame.codec) {
            return None;
        }
        if self.session.is_null() || self.sample_scratch.is_empty() {
            return None;
        }

        self.decode_length_prefixed_sample()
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
            let pix_fmt = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange as i32);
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

            let cb = VTDecompressionOutputCallbackRecord {
                decompression_output_callback: Some(vt_output_callback),
                decompression_output_ref_con: ptr::null_mut(),
            };

            let mut new_session: VTDecompressionSessionRef = ptr::null();
            let s_status = VTDecompressionSessionCreate(
                ptr::null(),
                new_fmt,
                ptr::null(),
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

            if !self.session.is_null() {
                VTDecompressionSessionInvalidate(self.session);
                CFRelease(self.session);
            }
            if !self.format_desc.is_null() {
                CFRelease(self.format_desc);
            }
            self.format_desc = new_fmt;
            self.session = new_session;
            debug!(codec = codec.label(), "VideoToolbox hardware decoder session ready");
            true
        }
    }

    fn decode_length_prefixed_sample(&self) -> Option<CFRetained<CVPixelBuffer>> {
        let len = self.sample_scratch.len();
        unsafe {
            let mut block: CMBlockBufferRef = ptr::null();
            let st1 = CMBlockBufferCreateWithMemoryBlock(
                ptr::null(),
                ptr::null_mut(),
                len,
                ptr::null(),
                ptr::null(),
                0,
                len,
                0,
                &mut block,
            );
            if st1 != 0 || block.is_null() {
                return None;
            }

            let st2 = CMBlockBufferReplaceDataBytes(
                self.sample_scratch.as_ptr() as *const c_void,
                block,
                0,
                len,
            );
            if st2 != 0 {
                CFRelease(block);
                return None;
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
                return None;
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
            out_buf
        }
    }
}

impl Drop for MacVideoDecoder {
    fn drop(&mut self) {
        self.reset();
    }
}
