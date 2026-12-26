//! Native macOS AudioToolbox `AudioQueue` player for 48 kHz stereo AAC-ELD audio packets
//! received over High Performance SRTP media streams.

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::{Arc, Mutex};

use tracing::{debug, warn};

type OSStatus = i32;
type AudioQueueRef = *mut c_void;

/// FourCC `'eld '` = `kAudioFormatMPEG4AAC_ELD`.
const K_AUDIO_FORMAT_MPEG4_AAC_ELD: u32 = 0x656c_6420;
const K_AUDIO_QUEUE_PARAM_VOLUME: u32 = 1;
const RING_BUFFERS: usize = 12;
/// Pre-buffer 3 × 10 ms (30 ms) AAC-ELD packets before calling `AudioQueueStart` to avoid
/// initial underrun clicks on playback startup or after output device recovery.
const PREBUFFER_PACKETS: usize = 3;
const BUFFER_CAPACITY: u32 = 4096;

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AudioStreamPacketDescription {
    start_offset: i64,
    variable_frames_in_packet: u32,
    data_byte_size: u32,
}

#[repr(C)]
struct AudioQueueBuffer {
    audio_data_bytes_capacity: u32,
    audio_data: *mut u8,
    audio_data_byte_size: u32,
    user_data: *mut c_void,
    packet_description_capacity: u32,
    packet_descriptions: *mut AudioStreamPacketDescription,
    packet_description_count: u32,
}

#[derive(Clone, Copy)]
struct SendBufPtr(*mut AudioQueueBuffer);
unsafe impl Send for SendBufPtr {}

type FreeQueue = Arc<Mutex<VecDeque<SendBufPtr>>>;

#[link(name = "AudioToolbox", kind = "framework")]
unsafe extern "C" {
    fn AudioQueueNewOutput(
        in_format: *const AudioStreamBasicDescription,
        in_callback_proc: unsafe extern "C" fn(*mut c_void, AudioQueueRef, *mut AudioQueueBuffer),
        in_user_data: *mut c_void,
        in_callback_run_loop: *const c_void,
        in_callback_run_loop_mode: *const c_void,
        in_flags: u32,
        out_aq: *mut AudioQueueRef,
    ) -> OSStatus;

    fn AudioQueueAllocateBuffer(
        in_aq: AudioQueueRef,
        in_buffer_byte_size: u32,
        out_buffer: *mut *mut AudioQueueBuffer,
    ) -> OSStatus;

    fn AudioQueueEnqueueBuffer(
        in_aq: AudioQueueRef,
        in_buffer: *mut AudioQueueBuffer,
        in_num_packet_descs: u32,
        in_packet_descs: *const AudioStreamPacketDescription,
    ) -> OSStatus;

    fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;
    fn AudioQueueStop(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
    fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
    fn AudioQueueSetParameter(in_aq: AudioQueueRef, in_param_id: u32, in_value: f32) -> OSStatus;
}

unsafe extern "C" fn aq_output_callback(
    user_data: *mut c_void,
    _aq: AudioQueueRef,
    buffer: *mut AudioQueueBuffer,
) {
    if user_data.is_null() || buffer.is_null() {
        return;
    }
    unsafe {
        let free = &*(user_data as *const Mutex<VecDeque<SendBufPtr>>);
        if let Ok(mut guard) = free.lock() {
            guard.push_back(SendBufPtr(buffer));
        }
    }
}

/// CoreAudio AAC-ELD audio playback queue for High Performance remote sessions.
pub struct MacAudioPlayer {
    queue: AudioQueueRef,
    free: FreeQueue,
    callback_raw: *const Mutex<VecDeque<SendBufPtr>>,
    queued_before_start: usize,
    consecutive_errors: u32,
    started: bool,
    muted: bool,
}

impl MacAudioPlayer {
    pub fn new(muted: bool) -> Option<Self> {
        let (queue, free, callback_raw) = Self::create_queue(muted)?;
        Some(Self {
            queue,
            free,
            callback_raw,
            queued_before_start: 0,
            consecutive_errors: 0,
            started: false,
            muted,
        })
    }

    fn create_queue(muted: bool) -> Option<(AudioQueueRef, FreeQueue, *const Mutex<VecDeque<SendBufPtr>>)> {
        let format = AudioStreamBasicDescription {
            sample_rate: 48_000.0,
            format_id: K_AUDIO_FORMAT_MPEG4_AAC_ELD,
            format_flags: 0,
            bytes_per_packet: 0,
            frames_per_packet: 480,
            bytes_per_frame: 0,
            channels_per_frame: 2,
            bits_per_channel: 0,
            reserved: 0,
        };

        let free: FreeQueue = Arc::new(Mutex::new(VecDeque::with_capacity(RING_BUFFERS)));
        let callback_raw = Arc::into_raw(Arc::clone(&free));
        let mut queue: AudioQueueRef = ptr::null_mut();

        unsafe {
            let status = AudioQueueNewOutput(
                &format,
                aq_output_callback,
                callback_raw as *mut c_void,
                ptr::null(),
                ptr::null(),
                0,
                &mut queue,
            );
            if status != 0 || queue.is_null() {
                let _ = Arc::from_raw(callback_raw);
                warn!(status, "AudioQueueNewOutput (AAC-ELD 48 kHz) failed");
                return None;
            }

            {
                let Ok(mut guard) = free.lock() else {
                    AudioQueueDispose(queue, 1);
                    let _ = Arc::from_raw(callback_raw);
                    return None;
                };
                for _ in 0..RING_BUFFERS {
                    let mut buf: *mut AudioQueueBuffer = ptr::null_mut();
                    let st = AudioQueueAllocateBuffer(queue, BUFFER_CAPACITY, &mut buf);
                    if st == 0 && !buf.is_null() {
                        guard.push_back(SendBufPtr(buf));
                    }
                }
            }

            let _ = AudioQueueSetParameter(
                queue,
                K_AUDIO_QUEUE_PARAM_VOLUME,
                if muted { 0.0 } else { 1.0 },
            );
            debug!("AudioToolbox AAC-ELD 48 kHz stereo output queue initialized");
        }

        Some((queue, free, callback_raw))
    }

    fn recreate_queue(&mut self) -> bool {
        unsafe {
            if !self.queue.is_null() {
                AudioQueueStop(self.queue, 1);
                AudioQueueDispose(self.queue, 1);
                self.queue = ptr::null_mut();
            }
            if !self.callback_raw.is_null() {
                let _ = Arc::from_raw(self.callback_raw);
                self.callback_raw = ptr::null();
            }
        }
        self.started = false;
        self.queued_before_start = 0;
        self.consecutive_errors = 0;
        if let Some((queue, free, callback_raw)) = Self::create_queue(self.muted) {
            self.queue = queue;
            self.free = free;
            self.callback_raw = callback_raw;
            true
        } else {
            false
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        if self.queue.is_null() {
            return;
        }
        unsafe {
            let _ = AudioQueueSetParameter(
                self.queue,
                K_AUDIO_QUEUE_PARAM_VOLUME,
                if muted { 0.0 } else { 1.0 },
            );
        }
    }

    pub fn push_packet(&mut self, payload: &[u8]) {
        if self.muted || payload.is_empty() || payload.len() > BUFFER_CAPACITY as usize {
            return;
        }
        if self.queue.is_null() && !self.recreate_queue() {
            return;
        }
        let buf_ptr = match self.free.lock() {
            Ok(mut guard) => guard.pop_front().map(|p| p.0),
            Err(_) => None,
        };
        let Some(buf) = buf_ptr else {
            return;
        };

        unsafe {
            if (*buf).audio_data.is_null()
                || payload.len() > (*buf).audio_data_bytes_capacity as usize
            {
                if let Ok(mut guard) = self.free.lock() {
                    guard.push_back(SendBufPtr(buf));
                }
                return;
            }
            ptr::copy_nonoverlapping(payload.as_ptr(), (*buf).audio_data, payload.len());
            (*buf).audio_data_byte_size = payload.len() as u32;
            let desc = AudioStreamPacketDescription {
                start_offset: 0,
                variable_frames_in_packet: 0,
                data_byte_size: payload.len() as u32,
            };
            let st = AudioQueueEnqueueBuffer(self.queue, buf, 1, &desc);
            if st != 0 {
                if let Ok(mut guard) = self.free.lock() {
                    guard.push_back(SendBufPtr(buf));
                }
                self.consecutive_errors = self.consecutive_errors.saturating_add(1);
                if self.consecutive_errors >= 3 {
                    warn!(status = st, "AudioQueueEnqueueBuffer failed repeatedly; recreating output queue");
                    let _ = self.recreate_queue();
                }
                return;
            }
            self.consecutive_errors = 0;
            if !self.started {
                self.queued_before_start += 1;
                if self.queued_before_start >= PREBUFFER_PACKETS {
                    let start_st = AudioQueueStart(self.queue, ptr::null());
                    if start_st == 0 {
                        self.started = true;
                    } else {
                        warn!(status = start_st, "AudioQueueStart failed; recreating output queue");
                        let _ = self.recreate_queue();
                    }
                }
            }
        }
    }
}

impl Drop for MacAudioPlayer {
    fn drop(&mut self) {
        unsafe {
            if !self.queue.is_null() {
                AudioQueueStop(self.queue, 1);
                AudioQueueDispose(self.queue, 1);
            }
            // Safe to reclaim after synchronous AudioQueueDispose completes all callbacks.
            if !self.callback_raw.is_null() {
                let _ = Arc::from_raw(self.callback_raw);
            }
        }
    }
}
