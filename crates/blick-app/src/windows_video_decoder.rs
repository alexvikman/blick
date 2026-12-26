//! Hardware-accelerated Windows Media Foundation H.264 (`CLSID_CMSH264DecoderMFT`) and
//! optional HEVC/H.265 (`MFTEnumEx` -> `MFVideoFormat_HEVC`) decoder decoding High Performance
//! SRTP video frames into NV12 and converting to BGRA8888.

#![allow(unsafe_code)]

use std::mem::ManuallyDrop;
use std::time::Instant;

use blick_rfb::{EncodedVideoFrame, MediaCodec};
use tracing::{debug, info, warn};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVDecNumWorkerThreads, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX, MF_VERSION, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFNominalRange_16_235,
    MFSTARTUP_NOSOCKET, MFSampleExtension_CleanPoint, MFShutdown, MFStartup,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_LOCALMFT, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, MFVideoTransferMatrix_BT601,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface};

use crate::media_worker::{
    Nv12ColorSpace, Nv12TileDiff, Nv12TileDiffCache, build_annex_b_access_unit,
};

/// Built-in Windows Microsoft H.264 Video Decoder MFT (`{62CE7E72-4C71-4D20-B15D-452831A87D9D}`).
const CLSID_CMS_H264_DECODER_MFT: GUID =
    GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

/// Result of submitting one encoded access unit to [`WindowsVideoDecoder::decode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsDecodeOutcome {
    /// A decoded BGRA8888 frame of `(width, height)` was written to `bgra_out`, with
    /// sub-stage timings in microseconds for Media Foundation decode vs NV12->BGRA conversion.
    Frame {
        width: u32,
        height: u32,
        mft_us: u64,
        nv12_us: u64,
        is_keyframe: bool,
    },
    /// The MFT accepted the input and needs more input before producing an output frame
    /// (normal DPB/pipeline warmup or parameter-set-only unit; not an error).
    NeedMoreInput,
    /// An actual decode or MFT error occurred.
    Error,
}

/// RAII guard ensuring `MFShutdown` and matching `CoUninitialize` always run on error or drop.
struct MfComGuard {
    com_initialized: bool,
    mf_started: bool,
}

impl MfComGuard {
    unsafe fn start() -> Result<Self, String> {
        unsafe {
            // COM may already be initialized as STA by GPUI; RPC_E_CHANGED_MODE returns Err
            // and must NOT be paired with CoUninitialize.
            let com_initialized = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            if let Err(e) = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) {
                if com_initialized {
                    CoUninitialize();
                }
                return Err(format!("MFStartup failed: {e}"));
            }
            Ok(Self {
                com_initialized,
                mf_started: true,
            })
        }
    }
}

impl Drop for MfComGuard {
    fn drop(&mut self) {
        unsafe {
            if self.mf_started {
                let _ = MFShutdown();
            }
            if self.com_initialized {
                CoUninitialize();
            }
        }
    }
}

/// Probe Windows Media Foundation via `MFTEnumEx` for a synchronous HEVC (H.265) video decoder MFT.
pub fn probe_hevc_mft_available() -> bool {
    unsafe {
        let Ok(_guard) = MfComGuard::start() else {
            return false;
        };
        let sync_res = activate_hevc_mft();
        let available = sync_res.is_ok();
        let async_or_hw_count = if available {
            0
        } else {
            count_async_or_hw_hevc_mfts()
        };
        info!(
            hevc_mft_available = available,
            async_or_hw_hevc_mfts = async_or_hw_count,
            reason = sync_res.err().as_deref().unwrap_or("ok"),
            "Probed Windows Media Foundation HEVC decoder availability"
        );
        available
    }
}

unsafe fn count_async_or_hw_hevc_mfts() -> u32 {
    let input_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_ASYNCMFT.0 | MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );
    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;
    unsafe {
        if MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input_info),
            None,
            &mut activates_ptr,
            &mut count,
        )
        .is_err()
        {
            return 0;
        }
        if !activates_ptr.is_null() {
            let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
            for slot in slice.iter_mut() {
                let _ = slot.take();
            }
            CoTaskMemFree(Some(activates_ptr.cast()));
        }
    }
    count
}

unsafe fn activate_hevc_mft() -> Result<IMFTransform, String> {
    let input_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    let flags = MFT_ENUM_FLAG(
        MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_LOCALMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0,
    );
    let mut activates_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input_info),
            None,
            &mut activates_ptr,
            &mut count,
        )
        .map_err(|e| format!("MFTEnumEx(HEVC) failed: {e}"))?;
    }

    if activates_ptr.is_null() || count == 0 {
        return Err("No synchronous Windows HEVC decoder MFT installed".to_string());
    }

    let mut activated: Result<IMFTransform, String> =
        Err("Failed to activate enumerated HEVC decoder MFT".to_string());
    unsafe {
        let slice = std::slice::from_raw_parts_mut(activates_ptr, count as usize);
        for slot in slice.iter_mut() {
            if activated.is_err()
                && let Some(act) = slot.as_ref()
            {
                match act.ActivateObject::<IMFTransform>() {
                    Ok(t) => activated = Ok(t),
                    Err(e) => activated = Err(format!("HEVC MFT ActivateObject failed: {e}")),
                }
            }
            // Drop each COM pointer before freeing the CoTaskMem array.
            let _ = slot.take();
        }
        CoTaskMemFree(Some(activates_ptr.cast()));
    }
    activated
}

/// Stateful Media Foundation H.264 / HEVC decoder for Windows High Performance remote sessions.
pub struct WindowsVideoDecoder {
    codec: MediaCodec,
    // Declare `transform` and cached COM buffers BEFORE `_guard` so COM objects are released
    // before `MFShutdown` / `CoUninitialize` run in `MfComGuard::drop`.
    transform: IMFTransform,
    reusable_in_buf: Option<IMFMediaBuffer>,
    reusable_in_sample: Option<IMFSample>,
    reusable_in_cap: usize,
    reusable_out_sample: Option<IMFSample>,
    reusable_out_cap: u32,
    _guard: MfComGuard,
    /// Last requested stream dimensions from `EncodedVideoFrame` (used to flush MFT on resize).
    stream_dims: (u32, u32),
    /// Latched keyframe flag across `NeedMoreInput` warmup frames so emitted frames preserve keyframe status.
    pending_keyframe: bool,
    /// Monotonic 100ns sample timestamp counter fed to Media Foundation.
    sample_index: i64,
    /// Number of consecutive `NeedMoreInput` calls before the next decoded output frame.
    warmup_need_more: u32,
    /// Coded (macroblock-padded) NV12 buffer width & height from `MF_MT_FRAME_SIZE` (determines UV plane offset).
    coded_width: u32,
    coded_height: u32,
    /// Visible cropped display aperture `(offset_x, offset_y, width, height)` from `MF_MT_MINIMUM_DISPLAY_APERTURE`.
    display_aperture: Option<(u32, u32, u32, u32)>,
    color_space: Nv12ColorSpace,
    stride: usize,
    mft_provides_samples: bool,
    output_sample_size: u32,
    annex_b: Vec<u8>,
}

impl WindowsVideoDecoder {
    pub fn new(codec: MediaCodec, initial_width: u32, initial_height: u32) -> Result<Self, String> {
        unsafe {
            let guard = MfComGuard::start()?;

            let transform: IMFTransform = match codec {
                MediaCodec::H264 => CoCreateInstance(
                    &CLSID_CMS_H264_DECODER_MFT,
                    None,
                    CLSCTX_INPROC_SERVER,
                )
                .map_err(|e| format!("Failed to create H.264 MFT: {e}")),
                MediaCodec::Hevc => activate_hevc_mft(),
            }?;

            let mut attr_low_latency = false;
            if let Ok(attrs) = transform.GetAttributes() {
                attr_low_latency = attrs.SetUINT32(&MF_LOW_LATENCY, 1).is_ok();
            }
            let mut codec_api_low_latency = false;
            let mut codec_api_threads: Option<u32> = None;
            if let Ok(codec_api) = transform.cast::<ICodecAPI>() {
                let v_bool = VARIANT::from(true);
                let v_u32 = VARIANT::from(1u32);
                codec_api_low_latency = codec_api
                    .SetValue(&CODECAPI_AVLowLatencyMode, &v_bool)
                    .or_else(|_| codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &v_u32))
                    .is_ok();
                if let Ok(val) = codec_api.GetValue(&CODECAPI_AVDecNumWorkerThreads) {
                    codec_api_threads = u32::try_from(&val).ok();
                }
            }

            let w = initial_width.max(64);
            let h = initial_height.max(64);
            let subtype = match codec {
                MediaCodec::H264 => MFVideoFormat_H264,
                MediaCodec::Hevc => MFVideoFormat_HEVC,
            };

            let input_type = MFCreateMediaType()
                .map_err(|e| format!("MFCreateMediaType failed: {e}"))?;
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID major failed: {e}"))?;
            input_type
                .SetGUID(&MF_MT_SUBTYPE, &subtype)
                .map_err(|e| format!("SetGUID video subtype failed: {e}"))?;
            input_type
                .SetUINT64(&MF_MT_FRAME_SIZE, ((u64::from(w)) << 32) | u64::from(h))
                .map_err(|e| format!("SetUINT64 frame size failed: {e}"))?;
            input_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32 interlace failed: {e}"))?;
            transform
                .SetInputType(0, &input_type, 0)
                .map_err(|e| format!("MFT SetInputType({codec:?}) failed: {e}"))?;

            let mut decoder = Self {
                codec,
                transform,
                reusable_in_buf: None,
                reusable_in_sample: None,
                reusable_in_cap: 0,
                reusable_out_sample: None,
                reusable_out_cap: 0,
                _guard: guard,
                stream_dims: (w, h),
                pending_keyframe: false,
                sample_index: 0,
                warmup_need_more: 0,
                coded_width: w,
                coded_height: h,
                display_aperture: None,
                color_space: Nv12ColorSpace::default(),
                stride: w as usize,
                mft_provides_samples: false,
                output_sample_size: w * h * 3 / 2,
                annex_b: Vec::with_capacity(256 * 1024),
            };
            decoder.select_nv12_output()?;
            decoder.apply_low_latency_settings();
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            debug!(
                ?codec,
                w,
                h,
                attr_low_latency,
                codec_api_low_latency,
                ?codec_api_threads,
                "Windows Media Foundation video decoder initialized"
            );
            Ok(decoder)
        }
    }

    unsafe fn apply_low_latency_settings(&self) {
        unsafe {
            if let Ok(attrs) = self.transform.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            if let Ok(codec_api) = self.transform.cast::<ICodecAPI>() {
                let v_u32 = VARIANT::from(1u32);
                let v_bool = VARIANT::from(true);
                let _ = codec_api
                    .SetValue(&CODECAPI_AVLowLatencyMode, &v_u32)
                    .or_else(|_| codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &v_bool));
            }
        }
    }

    pub fn codec(&self) -> MediaCodec {
        self.codec
    }

    fn select_nv12_output(&mut self) -> Result<(), String> {
        unsafe {
            let mut chosen: Option<IMFMediaType> = None;
            for idx in 0..32 {
                let Ok(mt) = self.transform.GetOutputAvailableType(0, idx) else {
                    break;
                };
                if let Ok(sub) = mt.GetGUID(&MF_MT_SUBTYPE)
                    && sub == MFVideoFormat_NV12
                {
                    chosen = Some(mt);
                    break;
                }
            }
            let out_type = chosen.ok_or_else(|| {
                format!("{:?} MFT does not expose NV12 output", self.codec)
            })?;
            self.transform
                .SetOutputType(0, &out_type, 0)
                .map_err(|e| format!("MFT SetOutputType(NV12) failed: {e}"))?;

            let cur = self
                .transform
                .GetOutputCurrentType(0)
                .unwrap_or(out_type);
            if let Ok(packed) = cur.GetUINT64(&MF_MT_FRAME_SIZE) {
                let w = (packed >> 32) as u32;
                let h = (packed & 0xffff_ffff) as u32;
                if w > 0 && h > 0 {
                    self.coded_width = w;
                    self.coded_height = h;
                }
            }

            // Read H.264/HEVC SPS display crop (`MFVideoArea` = 16 bytes:
            //   OffsetX { fract: u16, value: i16 }, OffsetY { fract: u16, value: i16 },
            //   Area { cx: i32, cy: i32 })
            // so 16-px macroblock padding rows are cropped cleanly instead of showing green bars.
            let mut area_blob = [0u8; 16];
            self.display_aperture = if cur
                .GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area_blob, None)
                .is_ok()
            {
                let ox_i = i16::from_le_bytes([area_blob[2], area_blob[3]]);
                let oy_i = i16::from_le_bytes([area_blob[6], area_blob[7]]);
                let cx = i32::from_le_bytes([
                    area_blob[8],
                    area_blob[9],
                    area_blob[10],
                    area_blob[11],
                ]);
                let cy = i32::from_le_bytes([
                    area_blob[12],
                    area_blob[13],
                    area_blob[14],
                    area_blob[15],
                ]);
                if cx > 0 && cy > 0 {
                    let ox = ((ox_i.max(0) as u32) & !1).min(self.coded_width.saturating_sub(2));
                    let oy = ((oy_i.max(0) as u32) & !1).min(self.coded_height.saturating_sub(2));
                    let aw = (cx as u32).min(self.coded_width.saturating_sub(ox));
                    let ah = (cy as u32).min(self.coded_height.saturating_sub(oy));
                    if aw >= 2 && ah >= 2 {
                        Some((ox, oy, aw, ah))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            // Respect VUI nominal range & YUV matrix advertised by Media Foundation, defaulting to
            // full-range BT.709 when unspecified (matching Apple VideoToolbox `420f` full-range output).
            let nominal_range_raw = cur.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE).unwrap_or(0);
            let yuv_matrix_raw = cur.GetUINT32(&MF_MT_YUV_MATRIX).unwrap_or(0);
            let full_range = nominal_range_raw != MFNominalRange_16_235.0 as u32;
            let bt601 = yuv_matrix_raw == MFVideoTransferMatrix_BT601.0 as u32;
            self.color_space = Nv12ColorSpace { full_range, bt601 };

            self.stride = cur
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .ok()
                .map(|s| (s as i32).unsigned_abs() as usize)
                .filter(|&s| s >= self.coded_width as usize)
                .unwrap_or(self.coded_width as usize);

            if let Ok(info) = self.transform.GetOutputStreamInfo(0) {
                let flags = info.dwFlags;
                self.mft_provides_samples = (flags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                    != 0;
                self.output_sample_size = info
                    .cbSize
                    .max((self.stride as u32) * self.coded_height * 3 / 2);
            }
            if self.reusable_out_cap < self.output_sample_size {
                self.reusable_out_sample = None;
                self.reusable_out_cap = 0;
            }
            debug!(
                codec = ?self.codec,
                coded_w = self.coded_width,
                coded_h = self.coded_height,
                aperture = ?self.display_aperture,
                stride = self.stride,
                nominal_range_raw,
                yuv_matrix_raw,
                full_range,
                bt601,
                mft_provides_samples = self.mft_provides_samples,
                "Windows Media Foundation NV12 output format negotiated"
            );
            Ok(())
        }
    }

    unsafe fn prepare_input_sample(&mut self, len: usize, is_keyframe: bool) -> Option<IMFSample> {
        const MAX_ACCESS_UNIT_BYTES: usize = 32 * 1024 * 1024;
        if len == 0 || len > MAX_ACCESS_UNIT_BYTES || len > self.annex_b.len() {
            return None;
        }
        unsafe {
            if self.reusable_in_buf.is_none() || self.reusable_in_cap < len {
                let alloc_cap = len
                    .checked_next_power_of_two()
                    .unwrap_or(MAX_ACCESS_UNIT_BYTES)
                    .clamp(256 * 1024, MAX_ACCESS_UNIT_BYTES);
                let alloc_u32 = u32::try_from(alloc_cap).ok()?;
                let buf = MFCreateMemoryBuffer(alloc_u32).ok()?;
                let sample = MFCreateSample().ok()?;
                sample.AddBuffer(&buf).ok()?;
                self.reusable_in_buf = Some(buf);
                self.reusable_in_sample = Some(sample);
                self.reusable_in_cap = alloc_cap;
            }
            let buf = self.reusable_in_buf.as_ref()?;
            let mut ptr_raw: *mut u8 = std::ptr::null_mut();
            let mut max_len: u32 = 0;
            buf.Lock(&mut ptr_raw, Some(&mut max_len), None).ok()?;
            let copy_ok = !ptr_raw.is_null() && (max_len as usize) >= len;
            if copy_ok {
                std::ptr::copy_nonoverlapping(self.annex_b.as_ptr(), ptr_raw, len);
            }
            let _ = buf.Unlock();
            if !copy_ok {
                return None;
            }
            let len_u32 = u32::try_from(len).ok()?;
            buf.SetCurrentLength(len_u32).ok()?;
            let sample = self.reusable_in_sample.as_ref()?;
            let pts_100ns = self.sample_index.saturating_mul(166_667); // ~60 fps tick in 100ns units
            self.sample_index = self.sample_index.saturating_add(1);
            let _ = sample.SetSampleTime(pts_100ns);
            let _ = sample.SetSampleDuration(166_667);
            let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, u32::from(is_keyframe));
            Some(sample.clone())
        }
    }

    unsafe fn take_or_create_output_sample(&mut self) -> Option<IMFSample> {
        unsafe {
            if let Some(sample) = self.reusable_out_sample.take() {
                let _ = sample.DeleteAllItems();
                if let Ok(buf) = sample.GetBufferByIndex(0)
                    && buf.SetCurrentLength(0).is_ok()
                {
                    return Some(sample);
                }
            }
            let s = MFCreateSample().ok()?;
            let b = MFCreateMemoryBuffer(self.output_sample_size).ok()?;
            s.AddBuffer(&b).ok()?;
            self.reusable_out_cap = self.output_sample_size;
            Some(s)
        }
    }

    /// Decode an access unit through Media Foundation only (updating the H.264/HEVC DPB and
    /// handling stream format changes) without performing NV12 diffing or BGRA conversion.
    /// Used by `MediaDecodeWorker` when a newer frame for the same display is already queued.
    pub fn decode_dpb_only(&mut self, frame: &EncodedVideoFrame) -> WindowsDecodeOutcome {
        if frame.codec != self.codec || frame.nalus.is_empty() {
            return WindowsDecodeOutcome::Error;
        }
        build_annex_b_access_unit(frame.codec, &frame.nalus, &mut self.annex_b);
        if self.annex_b.is_empty() {
            return WindowsDecodeOutcome::Error;
        }
        self.pending_keyframe |= frame.is_keyframe;
        unsafe {
            let t_mft = Instant::now();
            if frame.width > 0
                && frame.height > 0
                && (frame.width, frame.height) != self.stream_dims
            {
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                self.stream_dims = (frame.width, frame.height);
            }
            let Some(in_sample) = self.prepare_input_sample(self.annex_b.len(), frame.is_keyframe)
            else {
                return WindowsDecodeOutcome::Error;
            };
            if let Err(err) = self.transform.ProcessInput(0, &in_sample, 0) {
                debug!(codec = ?self.codec, error = %err, "MFT ProcessInput error (dpb_only)");
                return WindowsDecodeOutcome::Error;
            }
            let mut got_sample = false;
            let mut saw_error = false;
            for _ in 0..4 {
                let sample_opt = if self.mft_provides_samples {
                    None
                } else {
                    match self.take_or_create_output_sample() {
                        Some(s) => Some(s),
                        None => {
                            saw_error = true;
                            break;
                        }
                    }
                };
                let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(sample_opt),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status: u32 = 0;
                let res = self.transform.ProcessOutput(0, &mut out_bufs, &mut status);
                let out_sample: Option<IMFSample> = ManuallyDrop::take(&mut out_bufs[0].pSample);
                let _events = ManuallyDrop::take(&mut out_bufs[0].pEvents);
                if !self.mft_provides_samples && out_sample.is_some() {
                    self.reusable_out_sample = out_sample;
                }
                match res {
                    Ok(()) => got_sample = true,
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Err(err) = self.select_nv12_output() {
                            warn!(codec = ?self.codec, error = %err, "Failed to renegotiate NV12 output after stream change");
                            saw_error = true;
                            break;
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                    Err(e) => {
                        debug!(codec = ?self.codec, error = %e, "MFT ProcessOutput error (dpb_only)");
                        saw_error = true;
                        break;
                    }
                }
            }
            if got_sample {
                let is_keyframe = std::mem::take(&mut self.pending_keyframe);
                WindowsDecodeOutcome::Frame {
                    width: self.coded_width,
                    height: self.coded_height,
                    mft_us: t_mft.elapsed().as_micros() as u64,
                    nv12_us: 0,
                    is_keyframe,
                }
            } else if saw_error {
                WindowsDecodeOutcome::Error
            } else {
                WindowsDecodeOutcome::NeedMoreInput
            }
        }
    }

    /// Decode an H.264 or HEVC access unit, diff the decoded NV12 planes per 256×256 tile
    /// against `nv12_cache` lock-free, and invoke `on_diff(nv12_cache, diff)` to convert ONLY
    /// changed tiles directly into target framebuffer(s) without an intermediate BGRA buffer.
    pub fn decode_with_nv12<F>(
        &mut self,
        frame: &EncodedVideoFrame,
        nv12_cache: &mut Nv12TileDiffCache,
        on_diff: F,
    ) -> WindowsDecodeOutcome
    where
        F: FnOnce(&Nv12TileDiffCache, &Nv12TileDiff) -> bool,
    {
        if frame.codec != self.codec || frame.nalus.is_empty() {
            return WindowsDecodeOutcome::Error;
        }

        build_annex_b_access_unit(frame.codec, &frame.nalus, &mut self.annex_b);
        if self.annex_b.is_empty() {
            return WindowsDecodeOutcome::Error;
        }
        self.pending_keyframe |= frame.is_keyframe;

        unsafe {
            let t_mft = Instant::now();
            // Flush stale DPB frames immediately when the remote virtual display resizes so
            // Media Foundation renegotiates on the very first new-resolution keyframe.
            if frame.width > 0
                && frame.height > 0
                && (frame.width, frame.height) != self.stream_dims
            {
                debug!(
                    codec = ?self.codec,
                    from = ?self.stream_dims,
                    to = ?(frame.width, frame.height),
                    "Flushing Media Foundation decoder on stream resolution change"
                );
                let _ = self
                    .transform
                    .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
                self.stream_dims = (frame.width, frame.height);
            }

            let Some(in_sample) = self.prepare_input_sample(self.annex_b.len(), frame.is_keyframe)
            else {
                return WindowsDecodeOutcome::Error;
            };
            if let Err(err) = self.transform.ProcessInput(0, &in_sample, 0) {
                debug!(codec = ?self.codec, error = %err, "MFT ProcessInput error");
                return WindowsDecodeOutcome::Error;
            }

            // Drain all ready output samples first and convert only the newest one to BGRA,
            // avoiding redundant 20 MB NV12->BGRA passes when multiple frames drain together.
            let mut latest_sample: Option<IMFSample> = None;
            let mut saw_error = false;
            for _ in 0..4 {
                let sample_opt = if self.mft_provides_samples {
                    None
                } else {
                    match self.take_or_create_output_sample() {
                        Some(s) => Some(s),
                        None => {
                            saw_error = true;
                            break;
                        }
                    }
                };

                let mut out_bufs = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(sample_opt),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status: u32 = 0;
                let res = self.transform.ProcessOutput(0, &mut out_bufs, &mut status);
                let out_sample: Option<IMFSample> = ManuallyDrop::take(&mut out_bufs[0].pSample);
                let _events = ManuallyDrop::take(&mut out_bufs[0].pEvents);

                match res {
                    Ok(()) => {
                        if let Some(sample) = out_sample
                            && let Some(prev) = latest_sample.replace(sample)
                            && !self.mft_provides_samples
                        {
                            self.reusable_out_sample = Some(prev);
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if !self.mft_provides_samples && out_sample.is_some() {
                            self.reusable_out_sample = out_sample;
                        }
                        if let Err(err) = self.select_nv12_output() {
                            warn!(codec = ?self.codec, error = %err, "Failed to renegotiate NV12 output after stream change");
                            saw_error = true;
                            break;
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        if !self.mft_provides_samples && out_sample.is_some() {
                            self.reusable_out_sample = out_sample;
                        }
                        break;
                    }
                    Err(e) => {
                        if !self.mft_provides_samples && out_sample.is_some() {
                            self.reusable_out_sample = out_sample;
                        }
                        debug!(codec = ?self.codec, error = %e, "MFT ProcessOutput error");
                        saw_error = true;
                        break;
                    }
                }
            }

            let mft_us = t_mft.elapsed().as_micros() as u64;
            let Some(sample) = latest_sample else {
                return if saw_error {
                    WindowsDecodeOutcome::Error
                } else {
                    self.warmup_need_more = self.warmup_need_more.saturating_add(1);
                    WindowsDecodeOutcome::NeedMoreInput
                };
            };
            if self.warmup_need_more > 0 {
                debug!(
                    codec = ?self.codec,
                    warmup_need_more = self.warmup_need_more,
                    "Media Foundation decoder emitted frame after DPB warmup"
                );
                self.warmup_need_more = 0;
            }

            let t_nv12 = Instant::now();
            let mut decoded: Option<(u32, u32)> = None;
            if let Ok(buf) = sample.ConvertToContiguousBuffer() {
                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut cur_len: u32 = 0;
                if buf.Lock(&mut data_ptr, None, Some(&mut cur_len)).is_ok() {
                    if !data_ptr.is_null() && cur_len > 0 {
                        let slice = std::slice::from_raw_parts(data_ptr, cur_len as usize);
                        let coded_w = self.coded_width as usize;
                        let coded_h = self.coded_height as usize;
                        let (off_x, off_y, vis_w, vis_h) =
                            if let Some((ox, oy, aw, ah)) = self.display_aperture {
                                (ox as usize, oy as usize, aw as usize, ah as usize)
                            } else {
                                let fw = if frame.width > 0 {
                                    (frame.width as usize).min(coded_w)
                                } else {
                                    coded_w
                                };
                                let fh = if frame.height > 0 {
                                    (frame.height as usize).min(coded_h)
                                } else {
                                    coded_h
                                };
                                (0, 0, fw, fh)
                            };
                        let out_w = (vis_w & !1).max(2);
                        let out_h = (vis_h & !1).max(2);
                        let stride = self.stride.max(coded_w);
                        let bounds_ok = if coded_w >= 2 && coded_h >= 2 {
                            stride
                                .checked_mul(coded_h)
                                .zip(stride.checked_mul(coded_h / 2))
                                .and_then(|(y_bytes, uv_bytes)| {
                                    let total = y_bytes.checked_add(uv_bytes)?;
                                    let y_start = off_y.checked_mul(stride)?.checked_add(off_x)?;
                                    let uv_start =
                                        (off_y / 2).checked_mul(stride)?.checked_add(off_x)?;
                                    let y_end = y_start
                                        .checked_add((out_h - 1).checked_mul(stride)?)?
                                        .checked_add(out_w)?;
                                    let uv_end = uv_start
                                        .checked_add((out_h / 2 - 1).checked_mul(stride)?)?
                                        .checked_add(out_w)?;
                                    (slice.len() >= total
                                        && y_end <= y_bytes
                                        && uv_end <= uv_bytes)
                                        .then_some((y_bytes, uv_bytes, y_start, uv_start))
                                })
                        } else {
                            None
                        };
                        if let Some((y_bytes, uv_bytes, y_start, uv_start)) = bounds_ok {
                            let _ = nv12_cache.diff_nv12(
                                &slice[y_start..y_bytes],
                                stride,
                                &slice[y_bytes + uv_start..y_bytes + uv_bytes],
                                stride,
                                out_w,
                                out_h,
                                self.color_space,
                            );
                            decoded = Some((out_w as u32, out_h as u32));
                        }
                    }
                    let _ = buf.Unlock();
                }
            }

            if !self.mft_provides_samples && self.reusable_out_sample.is_none() {
                self.reusable_out_sample = Some(sample);
            }

            if let Some((width, height)) = decoded {
                // Invoke callback after unlocking the MFT sample buffer so MFT buffer lock
                // duration is minimized and `nv12_cache` is immutable for direct tile conversion.
                let diff_ref = nv12_cache.last_diff();
                let _ = on_diff(nv12_cache, diff_ref);
                let nv12_us = t_nv12.elapsed().as_micros() as u64;
                let is_keyframe = std::mem::take(&mut self.pending_keyframe);
                WindowsDecodeOutcome::Frame {
                    width,
                    height,
                    mft_us,
                    nv12_us,
                    is_keyframe,
                }
            } else {
                WindowsDecodeOutcome::Error
            }
        }
    }
}
