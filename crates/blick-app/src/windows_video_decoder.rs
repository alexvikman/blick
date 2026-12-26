//! Hardware-accelerated Windows Media Foundation H.264 (`CLSID_CMSH264DecoderMFT`) and
//! optional HEVC/H.265 (`MFTEnumEx` -> `MFVideoFormat_HEVC`) decoder decoding High Performance
//! SRTP video frames into NV12 and converting to BGRA8888.

#![allow(unsafe_code)]

use std::mem::ManuallyDrop;

use blick_rfb::{EncodedVideoFrame, MediaCodec};
use tracing::{debug, info, warn};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, IMFActivate, IMFMediaType, IMFSample, IMFTransform,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_NOSOCKET,
    MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::core::GUID;

use crate::media_worker::build_annex_b_access_unit;

/// Built-in Windows Microsoft H.264 Video Decoder MFT (`{62CE7E72-4C71-4D20-B15D-452831A87D9D}`).
const CLSID_CMS_H264_DECODER_MFT: GUID =
    GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

/// Probe Windows Media Foundation via `MFTEnumEx` for a synchronous HEVC (H.265) video decoder MFT.
pub fn probe_hevc_mft_available() -> bool {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        if MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).is_err() {
            return false;
        }
        let available = activate_hevc_mft().is_ok();
        let _ = MFShutdown();
        info!(
            hevc_mft_available = available,
            "Probed Windows Media Foundation HEVC decoder availability"
        );
        available
    }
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
    transform: IMFTransform,
    mf_started: bool,
    width: u32,
    height: u32,
    stride: usize,
    mft_provides_samples: bool,
    output_sample_size: u32,
    annex_b: Vec<u8>,
}

impl WindowsVideoDecoder {
    pub fn new(codec: MediaCodec, initial_width: u32, initial_height: u32) -> Result<Self, String> {
        unsafe {
            // COM may already be initialized as STA by GPUI; RPC_E_CHANGED_MODE is fine.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("MFStartup failed: {e}"))?;

            let transform: IMFTransform = match codec {
                MediaCodec::H264 => CoCreateInstance(
                    &CLSID_CMS_H264_DECODER_MFT,
                    None,
                    CLSCTX_INPROC_SERVER,
                )
                .map_err(|e| format!("Failed to create H.264 MFT: {e}")),
                MediaCodec::Hevc => activate_hevc_mft(),
            }
            .inspect_err(|_| {
                let _ = MFShutdown();
            })?;

            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
            }

            let w = initial_width.max(64);
            let h = initial_height.max(64);
            let subtype = match codec {
                MediaCodec::H264 => MFVideoFormat_H264,
                MediaCodec::Hevc => MFVideoFormat_HEVC,
            };

            let input_type = MFCreateMediaType().map_err(|e| {
                let _ = MFShutdown();
                format!("MFCreateMediaType failed: {e}")
            })?;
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
                mf_started: true,
                width: w,
                height: h,
                stride: w as usize,
                mft_provides_samples: false,
                output_sample_size: w * h * 3 / 2,
                annex_b: Vec::with_capacity(256 * 1024),
            };
            decoder.select_nv12_output()?;
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = decoder
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            debug!(
                ?codec,
                w, h, "Windows Media Foundation video decoder initialized"
            );
            Ok(decoder)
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
                    self.width = w;
                    self.height = h;
                }
            }
            self.stride = cur
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .ok()
                .map(|s| (s as i32).unsigned_abs() as usize)
                .filter(|&s| s >= self.width as usize)
                .unwrap_or(self.width as usize);

            if let Ok(info) = self.transform.GetOutputStreamInfo(0) {
                let flags = info.dwFlags;
                self.mft_provides_samples = (flags
                    & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32
                        | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32))
                    != 0;
                self.output_sample_size = info.cbSize.max(self.width * self.height * 3 / 2);
            }
            Ok(())
        }
    }

    /// Decode an H.264 or HEVC access unit and write BGRA8888 pixels into `bgra_out`, returning `(w, h)`.
    pub fn decode(
        &mut self,
        frame: &EncodedVideoFrame,
        bgra_out: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        if frame.codec != self.codec || frame.nalus.is_empty() {
            return None;
        }

        build_annex_b_access_unit(frame.codec, &frame.nalus, &mut self.annex_b);
        if self.annex_b.is_empty() {
            return None;
        }

        unsafe {
            let in_buf = MFCreateMemoryBuffer(self.annex_b.len() as u32).ok()?;
            let mut ptr_raw: *mut u8 = std::ptr::null_mut();
            in_buf.Lock(&mut ptr_raw, None, None).ok()?;
            std::ptr::copy_nonoverlapping(self.annex_b.as_ptr(), ptr_raw, self.annex_b.len());
            let _ = in_buf.Unlock();
            in_buf.SetCurrentLength(self.annex_b.len() as u32).ok()?;

            let in_sample = MFCreateSample().ok()?;
            in_sample.AddBuffer(&in_buf).ok()?;
            if let Err(err) = self.transform.ProcessInput(0, &in_sample, 0) {
                debug!(codec = ?self.codec, error = %err, "MFT ProcessInput error");
                return None;
            }

            let mut decoded: Option<(u32, u32)> = None;
            for _ in 0..4 {
                let sample_opt = if self.mft_provides_samples {
                    None
                } else {
                    let s = MFCreateSample().ok()?;
                    let b = MFCreateMemoryBuffer(self.output_sample_size).ok()?;
                    s.AddBuffer(&b).ok()?;
                    Some(s)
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
                            && let Ok(buf) = sample.ConvertToContiguousBuffer()
                        {
                            let mut data_ptr: *mut u8 = std::ptr::null_mut();
                            let mut cur_len: u32 = 0;
                            if buf.Lock(&mut data_ptr, None, Some(&mut cur_len)).is_ok() {
                                let slice =
                                    std::slice::from_raw_parts(data_ptr, cur_len as usize);
                                let w = self.width as usize;
                                let h = self.height as usize;
                                let stride = self.stride.max(w);
                                let y_bytes = stride * h;
                                let uv_bytes = stride * (h / 2);
                                if slice.len() >= y_bytes + uv_bytes {
                                    nv12_to_bgra(
                                        &slice[..y_bytes],
                                        stride,
                                        &slice[y_bytes..y_bytes + uv_bytes],
                                        stride,
                                        w,
                                        h,
                                        bgra_out,
                                    );
                                    decoded = Some((self.width, self.height));
                                }
                                let _ = buf.Unlock();
                            }
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if let Err(err) = self.select_nv12_output() {
                            warn!(codec = ?self.codec, error = %err, "Failed to renegotiate NV12 output after stream change");
                            break;
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(e) => {
                        debug!(codec = ?self.codec, error = %e, "MFT ProcessOutput error");
                        break;
                    }
                }
            }
            decoded
        }
    }
}

impl Drop for WindowsVideoDecoder {
    fn drop(&mut self) {
        if self.mf_started {
            unsafe {
                let _ = MFShutdown();
            }
        }
    }
}

/// Convert BT.709 NV12 planes to tightly packed BGRA8888 pixels.
///
/// Processes 2x2 pixel blocks per iteration so chroma coefficients are computed once
/// per 4 pixels (~3x faster than scalar per-pixel conversion).
fn nv12_to_bgra(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    width: usize,
    height: usize,
    out: &mut Vec<u8>,
) {
    out.resize(width * height * 4, 255);
    let even_w = width & !1;
    let even_h = height & !1;
    let dst_row_bytes = width * 4;

    let mut row = 0usize;
    while row < even_h {
        let y_row0 = &y_plane[row * y_stride..row * y_stride + width];
        let y_row1 = &y_plane[(row + 1) * y_stride..(row + 1) * y_stride + width];
        let uv_row = &uv_plane[(row >> 1) * uv_stride..(row >> 1) * uv_stride + even_w];
        let (dst0, dst1) =
            out[row * dst_row_bytes..(row + 2) * dst_row_bytes].split_at_mut(dst_row_bytes);

        let mut col = 0usize;
        while col < even_w {
            let cb = i32::from(uv_row[col]) - 128;
            let cr = i32::from(uv_row[col + 1]) - 128;

            let r_c = 459 * cr + 128;
            let g_c = -55 * cb - 136 * cr + 128;
            let b_c = 541 * cb + 128;

            let o0 = col * 4;
            let o1 = o0 + 4;

            let c00 = (i32::from(y_row0[col]) - 16).max(0) * 298;
            dst0[o0] = ((c00 + b_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 1] = ((c00 + g_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 2] = ((c00 + r_c) >> 8).clamp(0, 255) as u8;
            dst0[o0 + 3] = 255;

            let c01 = (i32::from(y_row0[col + 1]) - 16).max(0) * 298;
            dst0[o1] = ((c01 + b_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 1] = ((c01 + g_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 2] = ((c01 + r_c) >> 8).clamp(0, 255) as u8;
            dst0[o1 + 3] = 255;

            let c10 = (i32::from(y_row1[col]) - 16).max(0) * 298;
            dst1[o0] = ((c10 + b_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 1] = ((c10 + g_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 2] = ((c10 + r_c) >> 8).clamp(0, 255) as u8;
            dst1[o0 + 3] = 255;

            let c11 = (i32::from(y_row1[col + 1]) - 16).max(0) * 298;
            dst1[o1] = ((c11 + b_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 1] = ((c11 + g_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 2] = ((c11 + r_c) >> 8).clamp(0, 255) as u8;
            dst1[o1 + 3] = 255;

            col += 2;
        }
        row += 2;
    }
}
