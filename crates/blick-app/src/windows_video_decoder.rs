//! Hardware-accelerated Windows Media Foundation H.264 decoder (`CLSID_CMSH264DecoderMFT`)
//! decoding High Performance SRTP video frames into NV12 and converting to BGRA8888.

#![allow(unsafe_code)]

use std::mem::ManuallyDrop;

use blick_rfb::{EncodedVideoFrame, MediaCodec};
use tracing::{debug, warn};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, IMFMediaType, IMFSample, IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSTARTUP_NOSOCKET, MFShutdown, MFStartup,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFVideoFormat_H264, MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::core::GUID;

/// Built-in Windows Microsoft H.264 Video Decoder MFT (`{62CE7E72-4C71-4D20-B15D-452831A87D9D}`).
const CLSID_CMS_H264_DECODER_MFT: GUID =
    GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

/// Stateful Media Foundation H.264 decoder for Windows High Performance remote sessions.
pub struct WindowsVideoDecoder {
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
    pub fn new(initial_width: u32, initial_height: u32) -> Result<Self, String> {
        unsafe {
            // COM may already be initialized as STA by GPUI; RPC_E_CHANGED_MODE is fine.
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
                .map_err(|e| format!("MFStartup failed: {e}"))?;

            let transform: IMFTransform = match CoCreateInstance(
                &CLSID_CMS_H264_DECODER_MFT,
                None,
                CLSCTX_INPROC_SERVER,
            ) {
                Ok(t) => t,
                Err(e) => {
                    let _ = MFShutdown();
                    return Err(format!("Failed to create H.264 MFT: {e}"));
                }
            };

            if let Ok(attrs) = transform.GetAttributes() {
                let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
            }

            let w = initial_width.max(64);
            let h = initial_height.max(64);

            let input_type = MFCreateMediaType().map_err(|e| {
                let _ = MFShutdown();
                format!("MFCreateMediaType failed: {e}")
            })?;
            input_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID major failed: {e}"))?;
            input_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| format!("SetGUID H264 failed: {e}"))?;
            input_type
                .SetUINT64(&MF_MT_FRAME_SIZE, ((u64::from(w)) << 32) | u64::from(h))
                .map_err(|e| format!("SetUINT64 frame size failed: {e}"))?;
            input_type
                .SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .map_err(|e| format!("SetUINT32 interlace failed: {e}"))?;
            transform
                .SetInputType(0, &input_type, 0)
                .map_err(|e| format!("MFT SetInputType failed: {e}"))?;

            let mut decoder = Self {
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
            debug!(w, h, "Windows Media Foundation H.264 decoder initialized");
            Ok(decoder)
        }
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
            let out_type = chosen.ok_or_else(|| "H.264 MFT does not expose NV12 output".to_string())?;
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

    /// Decode an H.264 access unit and write BGRA8888 pixels into `bgra_out`, returning `(w, h)`.
    pub fn decode(
        &mut self,
        frame: &EncodedVideoFrame,
        bgra_out: &mut Vec<u8>,
    ) -> Option<(u32, u32)> {
        if frame.codec != MediaCodec::H264 || frame.nalus.is_empty() {
            return None;
        }

        // Assemble Annex-B byte stream (0x00 0x00 0x00 0x01 prefix before every NALU).
        self.annex_b.clear();
        for nal in &frame.nalus {
            if nal.is_empty() {
                continue;
            }
            self.annex_b.extend_from_slice(&[0, 0, 0, 1]);
            self.annex_b.extend_from_slice(nal);
        }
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
                debug!(error = %err, "H.264 MFT ProcessInput error");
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
                            warn!(error = %err, "Failed to renegotiate NV12 output after stream change");
                            break;
                        }
                    }
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        break;
                    }
                    Err(e) => {
                        debug!(error = %e, "H.264 MFT ProcessOutput error");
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
