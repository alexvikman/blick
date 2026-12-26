//! Local zero-credential RFB & SRTP pipeline microbenchmark.
//!
//! Run in release mode:
//!   `cargo run --release -p blick-rfb --example bench_pipeline`

use std::time::Instant;

use blick_rfb::apple_media::{
    DepacketizeOutcome, MasterKey, MediaCodec, SrtpReceiver, SrtpSender, VideoDepacketizer,
};
use blick_rfb::framebuffer::Framebuffer;
use blick_rfb::record::{RecordDecryptor, RecordEncryptor};

fn main() {
    println!("=== Blick RFB & SRTP Pipeline Microbenchmark ===");
    bench_record_layer();
    bench_srtp_60fps_video();
    bench_framebuffer_diff_and_nv12();
}

fn bench_record_layer() {
    let key = [0x42u8; 16];
    let iv = [0x19u8; 16];
    let mut enc = RecordEncryptor::new(&key, iv);
    let mut dec = RecordDecryptor::new(&key, iv);
    let payload = vec![0x5au8; 64 * 1024];
    let mut wire = Vec::with_capacity(70 * 1024);
    let mut plain = Vec::with_capacity(70 * 1024);

    let iters = 400usize;
    let t0 = Instant::now();
    for _ in 0..iters {
        wire.clear();
        plain.clear();
        enc.encrypt_stream(&payload, &mut wire);
        let mut pos = 0;
        while pos < wire.len() {
            let ct_len = u16::from_be_bytes([wire[pos], wire[pos + 1]]) as usize;
            pos += 2;
            dec.decrypt_record(&mut wire[pos..pos + ct_len], &mut plain)
                .unwrap();
            pos += ct_len;
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let total_mb = (iters * payload.len()) as f64 / (1024.0 * 1024.0);
    println!(
        "1. RFB 003.889 AES-128-CBC + SHA-1 roundtrip (64 KiB): {:.1} MiB/s ({:.0} us/chunk)",
        total_mb / elapsed,
        (elapsed * 1_000_000.0) / (iters as f64)
    );
}

fn bench_srtp_60fps_video() {
    // Simulate 120 frames of 4K 60 fps HEVC (~120 KB/frame = 90 MTU-sized FU packets/frame).
    let master: MasterKey = [0x7eu8; 46];
    let sender = SrtpSender::new(&master);
    let mut receiver = SrtpReceiver::new(&master);
    let mut depkt = VideoDepacketizer::new(MediaCodec::Hevc);

    let pkts_per_frame = 90usize;
    let frames = 120usize;
    let payload_body = vec![0xabu8; 1300];
    let mut seq = 1u16;
    let mut packets: Vec<Vec<u8>> = Vec::with_capacity(frames * pkts_per_frame);

    for f in 0..frames {
        let ts = (f as u32) * 400;
        for p in 0..pkts_per_frame {
            let mut fu = Vec::with_capacity(3 + payload_body.len());
            fu.push(49 << 1); // HEVC FU
            fu.push(0x01);
            let flags = if p == 0 {
                0x80 | 19 // Start + IDR
            } else if p + 1 == pkts_per_frame {
                0x40 | 19 // End
            } else {
                19
            };
            fu.push(flags);
            fu.extend_from_slice(&payload_body);
            let pkt = sender.protect(100, p + 1 == pkts_per_frame, seq, ts, 0x1122_3344, 0, &fu);
            seq = seq.wrapping_add(1);
            packets.push(pkt);
        }
    }

    let total_bytes: usize = packets.iter().map(Vec::len).sum();
    let mut units = 0usize;
    let t0 = Instant::now();
    for pkt in &mut packets {
        let hdr = receiver.unprotect(pkt).unwrap();
        if let DepacketizeOutcome::Unit { .. } = depkt.push(&hdr, &pkt[hdr.payload.0..hdr.payload.1])
        {
            units += 1;
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let mbps = (total_bytes as f64 * 8.0) / (elapsed * 1_000_000.0);
    println!(
        "2. SRTP AES-256-CM + HMAC-SHA1-80 + HEVC depacketize ({units} frames, 120 KB/frame): {:.1} Mbps ({:.0} us/frame)",
        mbps,
        (elapsed * 1_000_000.0) / (units as f64)
    );
}

fn bench_framebuffer_diff_and_nv12() {
    let (w, h) = (2880u32, 1800u32);
    let mut fb = Framebuffer::new(w, h);
    let mut frame_a = vec![0u8; (w * h * 4) as usize];
    for (i, b) in frame_a.iter_mut().enumerate() {
        *b = (i.wrapping_mul(31) & 0xff) as u8;
    }
    fb.replace_bgra_diff(w, h, &frame_a);
    let _ = fb.pull_delta();

    // Mutate ~5% of the Retina screen (top 90 rows = typical typing / scrolling strip).
    let mut frame_b = frame_a.clone();
    for px in frame_b[..(w as usize * 90 * 4)].as_chunks_mut::<4>().0 {
        px[0] = px[0].wrapping_add(17);
        px[1] = px[1].wrapping_add(3);
    }

    let iters = 30usize;
    let t0 = Instant::now();
    let mut dirty_total = 0usize;
    for i in 0..iters {
        let src = if i % 2 == 0 { &frame_b } else { &frame_a };
        fb.replace_bgra_diff(w, h, src);
        dirty_total += fb.pull_delta().dirty_tiles.len();
    }
    let diff_us = t0.elapsed().as_micros() as f64 / iters as f64;
    println!(
        "3. Framebuffer::replace_bgra_diff (2880x1800 Retina, 5% changed): {:.0} us/frame (avg {} dirty tiles)",
        diff_us,
        dirty_total / iters
    );

    // Scalar NV12 full-frame reference vs 5% dirty band.
    let mut y_plane = vec![0u8; (w * h) as usize];
    let mut uv_plane = vec![0u8; (w * (h / 2)) as usize];
    fb.mark_all_dirty();
    let t1 = Instant::now();
    fb.copy_dirty_crop_to_nv12(
        0,
        true,
        0,
        0,
        w,
        h,
        &mut y_plane,
        w as usize,
        &mut uv_plane,
        w as usize,
    );
    let full_nv12_us = t1.elapsed().as_micros();

    fb.mark_dirty(0, 0, w, 96);
    let t2 = Instant::now();
    fb.copy_dirty_crop_to_nv12(
        0,
        false,
        0,
        0,
        w,
        h,
        &mut y_plane,
        w as usize,
        &mut uv_plane,
        w as usize,
    );
    let strip_nv12_us = t2.elapsed().as_micros();
    println!(
        "4. Scalar BGRA->NV12 (2880x1800 Retina): full={full_nv12_us} us | 96px dirty strip={strip_nv12_us} us"
    );
}
