//! End-to-end loopback `RFB 003.889` + encrypted record layer + High Performance (`1010`/`0x1c`)
//! + UDP SRTP/SRTCP integration test harness. Runs cleanly with zero external hosts or credentials.

#![forbid(unsafe_code)]

use std::time::{Duration, Instant};

use aes::Aes128;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use blick_rfb::apple_media::{
    DepacketizeOutcome, ENCODING_MEDIA_STREAM, MSG_MEDIA_STREAM_CONFIG, MediaCodec,
    MediaOfferState, RateFeedback, SrtcpReceiver, SrtcpSender, SrtpReceiver, SrtpSender,
    VideoDepacketizer, rtcp_receiver_report,
};
use blick_rfb::apple_proto::cli_msg;
use blick_rfb::decoder::enc;
use blick_rfb::record::{SessionReader, SessionWriter};
use blick_rfb::{ConnectionConfig, RfbEvent, RfbSession};
use md5::{Digest as _, Md5};
use num_bigint::BigUint;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, UdpSocket};

// Deterministic 128-bit prime for loopback ARD Type 30 DH handshake.
const TEST_PRIME_BE: [u8; 16] = [
    0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x61,
];
const TEST_SERVER_PRIV_BE: [u8; 16] = [
    0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x89,
];
const TEST_SESSION_KEY: [u8; 16] = [0x2a; 16];
const TEST_SESSION_IV: [u8; 16] = [0x5c; 16];

fn to_padded_be(val: &BigUint, len: usize) -> Vec<u8> {
    let raw = val.to_bytes_be();
    let mut out = vec![0u8; len];
    let start = len.saturating_sub(raw.len());
    let src_start = raw.len().saturating_sub(len);
    out[start..].copy_from_slice(&raw[src_start..]);
    out
}

fn set_cap_bit(caps: &mut [u8; 16], msg_type: u8) {
    let byte_idx = (msg_type / 8) as usize;
    let bit_idx = 7 - (msg_type % 8);
    if let Some(slot) = caps.get_mut(byte_idx) {
        *slot |= 1 << bit_idx;
    }
}

fn build_extended_server_init(name: &str) -> Vec<u8> {
    let mut caps = [0u8; 16];
    set_cap_bit(&mut caps, cli_msg::SET_ENCRYPTION);
    set_cap_bit(&mut caps, cli_msg::INPUT_EVENT_2);
    set_cap_bit(&mut caps, cli_msg::SET_DISPLAY);
    set_cap_bit(&mut caps, cli_msg::SET_DISPLAY_CONFIGURATION);
    set_cap_bit(&mut caps, cli_msg::FILE_COPY);
    set_cap_bit(&mut caps, cli_msg::SET_KEYBOARD_INPUT_SOURCE);
    set_cap_bit(&mut caps, cli_msg::CHANGE_SESSION_VISIBILITY);
    set_cap_bit(&mut caps, cli_msg::DRAG_EVENT);
    set_cap_bit(&mut caps, cli_msg::DROP_EVENT);
    set_cap_bit(&mut caps, cli_msg::ASSIST_CURSOR);
    set_cap_bit(&mut caps, cli_msg::HID_REPORT);

    let mut out = Vec::with_capacity(22 + name.len());
    out.extend_from_slice(&0u16.to_be_bytes());
    out.extend_from_slice(&0x0001u32.to_be_bytes());
    out.extend_from_slice(&caps);
    out.extend_from_slice(name.as_bytes());
    out
}

fn build_rekey_fbu(wrap_key: &[u8; 16], key: &[u8; 16], iv: &[u8; 16]) -> Vec<u8> {
    let cipher = Aes128::new(GenericArray::from_slice(wrap_key));
    let mut wrapped_key = *key;
    let mut wrapped_iv = *iv;
    cipher.encrypt_block(GenericArray::from_mut_slice(&mut wrapped_key));
    cipher.encrypt_block(GenericArray::from_mut_slice(&mut wrapped_iv));

    let mut msg = Vec::with_capacity(4 + 12 + 36);
    msg.extend_from_slice(&[0u8, 0, 0, 1]); // FBU, 1 rect
    msg.extend_from_slice(&[0u8; 8]); // x, y, w, h
    msg.extend_from_slice(&enc::APPLE_REKEY.to_be_bytes());
    msg.extend_from_slice(&1u32.to_be_bytes()); // generation
    msg.extend_from_slice(&wrapped_key);
    msg.extend_from_slice(&wrapped_iv);
    msg
}

fn build_display_layout_fbu(fb_w: u16, fb_h: u16, density: f64, is_virtual: bool) -> Vec<u8> {
    let mut payload = vec![0u8; 0x14 + 0x38];
    payload[0x06..0x08].copy_from_slice(&fb_w.to_be_bytes());
    payload[0x08..0x0a].copy_from_slice(&fb_h.to_be_bytes());
    payload[0x0a..0x0e].copy_from_slice(&1u32.to_be_bytes()); // current_screen
    payload[0x0e..0x12].copy_from_slice(&(if is_virtual { 1u32 } else { 0u32 }).to_be_bytes());
    payload[0x12..0x14].copy_from_slice(&1u16.to_be_bytes()); // 1 screen

    let rec = &mut payload[0x14..0x14 + 0x38];
    rec[0..8].copy_from_slice(&density.to_be_bytes());
    rec[0x10..0x14].copy_from_slice(&1u32.to_be_bytes());
    let log_w = (f64::from(fb_w) / density) as u16;
    let log_h = (f64::from(fb_h) / density) as u16;
    rec[0x18..0x1a].copy_from_slice(&log_h.to_be_bytes());
    rec[0x1a..0x1c].copy_from_slice(&log_w.to_be_bytes());
    rec[0x20..0x22].copy_from_slice(&fb_h.to_be_bytes());
    rec[0x22..0x24].copy_from_slice(&fb_w.to_be_bytes());

    let mut fbu = Vec::with_capacity(4 + 12 + 2 + payload.len());
    fbu.extend_from_slice(&[0u8, 0, 0, 1]);
    fbu.extend_from_slice(&[0u8; 8]);
    fbu.extend_from_slice(&enc::APPLE_DISPLAY_LAYOUT.to_be_bytes());
    fbu.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    fbu.extend_from_slice(&payload);
    fbu
}

fn build_raw_solid_fbu(w: u16, h: u16, bgrx: [u8; 4]) -> Vec<u8> {
    let mut fbu = Vec::with_capacity(4 + 12 + (w as usize) * (h as usize) * 4);
    fbu.extend_from_slice(&[0u8, 0, 0, 1]);
    fbu.extend_from_slice(&0u16.to_be_bytes());
    fbu.extend_from_slice(&0u16.to_be_bytes());
    fbu.extend_from_slice(&w.to_be_bytes());
    fbu.extend_from_slice(&h.to_be_bytes());
    fbu.extend_from_slice(&enc::RAW.to_be_bytes());
    for _ in 0..(w as usize * h as usize) {
        fbu.extend_from_slice(&bgrx);
    }
    fbu
}

fn build_media_reply_fbu(body: &[u8]) -> Vec<u8> {
    let mut fbu = Vec::with_capacity(4 + 12 + 2 + body.len());
    fbu.extend_from_slice(&[0u8, 0, 0, 1]);
    fbu.extend_from_slice(&[0u8; 8]);
    fbu.extend_from_slice(&ENCODING_MEDIA_STREAM.to_be_bytes());
    fbu.extend_from_slice(&(body.len() as u16).to_be_bytes());
    fbu.extend_from_slice(body);
    fbu
}

async fn perform_server_handshake(
    stream: tokio::net::TcpStream,
    expected_user: &str,
    expected_pass: &str,
) -> (
    SessionReader<tokio::net::tcp::OwnedReadHalf>,
    SessionWriter<tokio::net::tcp::OwnedWriteHalf>,
) {
    let (read_half, write_half) = stream.into_split();
    let mut reader = SessionReader::new(read_half);
    let mut writer = SessionWriter::new(write_half);

    writer.write_all(b"RFB 003.889\n").await.unwrap();
    writer.flush().await.unwrap();

    let mut client_banner = [0u8; 12];
    reader.read_exact(&mut client_banner).await.unwrap();
    assert_eq!(&client_banner, b"RFB 003.889\n");

    // Offer ARD Type 30 only.
    writer.write_all(&[1u8, 30u8]).await.unwrap();
    writer.flush().await.unwrap();

    let chosen = reader.read_u8().await.unwrap();
    assert_eq!(chosen, 30);

    // Send DH parameters (g=2, key_len=16, prime, server_pub).
    let prime = BigUint::from_bytes_be(&TEST_PRIME_BE);
    let priv_key = BigUint::from_bytes_be(&TEST_SERVER_PRIV_BE);
    let server_pub = BigUint::from(2u16).modpow(&priv_key, &prime);
    let server_pub_bytes = to_padded_be(&server_pub, 16);

    let mut dh = Vec::with_capacity(4 + 32);
    dh.extend_from_slice(&2u16.to_be_bytes());
    dh.extend_from_slice(&16u16.to_be_bytes());
    dh.extend_from_slice(&TEST_PRIME_BE);
    dh.extend_from_slice(&server_pub_bytes);
    writer.write_all(&dh).await.unwrap();
    writer.flush().await.unwrap();

    let mut enc_creds = [0u8; 128];
    let mut client_pub_bytes = [0u8; 16];
    reader.read_exact(&mut enc_creds).await.unwrap();
    reader.read_exact(&mut client_pub_bytes).await.unwrap();

    let client_pub = BigUint::from_bytes_be(&client_pub_bytes);
    let shared = to_padded_be(&client_pub.modpow(&priv_key, &prime), 16);
    let wrap_key: [u8; 16] = Md5::digest(&shared).into();

    let cipher = Aes128::new(GenericArray::from_slice(&wrap_key));
    for chunk in enc_creds.as_chunks_mut::<16>().0 {
        cipher.decrypt_block(GenericArray::from_mut_slice(chunk));
    }
    let user = std::str::from_utf8(enc_creds[..64].split(|&b| b == 0).next().unwrap()).unwrap();
    let pass = std::str::from_utf8(enc_creds[64..128].split(|&b| b == 0).next().unwrap()).unwrap();
    assert_eq!(user, expected_user);
    assert_eq!(pass, expected_pass);

    // SecurityResult = OK
    writer.write_all(&0u32.to_be_bytes()).await.unwrap();
    writer.flush().await.unwrap();

    // ClientInit (0x81 = Apple extended ServerInit)
    let client_init = reader.read_u8().await.unwrap();
    assert_eq!(client_init, 0x81);

    // ServerInit
    let name_block = build_extended_server_init("Mock Mac Studio");
    let mut init = Vec::with_capacity(24 + name_block.len());
    init.extend_from_slice(&640u16.to_be_bytes());
    init.extend_from_slice(&480u16.to_be_bytes());
    init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
    init.extend_from_slice(&(name_block.len() as u32).to_be_bytes());
    init.extend_from_slice(&name_block);
    writer.write_all(&init).await.unwrap();
    writer.flush().await.unwrap();

    // Read cleartext prelude: ViewerInfo (66), SetMode (4), AutoPasteboard (8), SetEncryption x2 (12 + 8).
    let mut prelude = [0u8; 66 + 4 + 8 + 12 + 8];
    reader.read_exact(&mut prelude).await.unwrap();
    assert_eq!(prelude[0], cli_msg::VIEWER_INFO);
    assert_eq!(prelude[66], cli_msg::SET_MODE);
    assert_eq!(prelude[70], cli_msg::AUTO_PASTEBOARD);
    assert_eq!(prelude[78], cli_msg::SET_ENCRYPTION);

    // Send cleartext 0x44f rekey and enable encrypted record layer on both directions.
    let rekey = build_rekey_fbu(&wrap_key, &TEST_SESSION_KEY, &TEST_SESSION_IV);
    writer.write_all(&rekey).await.unwrap();
    writer.flush().await.unwrap();

    reader.enable_encryption(&TEST_SESSION_KEY, TEST_SESSION_IV);
    writer.enable_encryption(&TEST_SESSION_KEY, TEST_SESSION_IV);
    (reader, writer)
}

async fn read_one_client_msg(
    reader: &mut SessionReader<tokio::net::tcp::OwnedReadHalf>,
) -> (u8, Vec<u8>) {
    let kind = reader.read_u8().await.unwrap();
    match kind {
        0 => {
            let mut b = vec![0u8; 19];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        2 => {
            let _pad = reader.read_u8().await.unwrap();
            let count = reader.read_u16().await.unwrap() as usize;
            let mut b = vec![0u8; count * 4];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        3 => {
            let mut b = vec![0u8; 9];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        4 => {
            let mut b = vec![0u8; 7];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        5 => {
            let mut b = vec![0u8; 5];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        cli_msg::AUTO_FB_UPDATE | cli_msg::ASSIST_CURSOR => {
            let mut b = vec![0u8; 15];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        cli_msg::HID_REPORT => {
            let mut hdr = vec![0u8; 19];
            reader.read_exact(&mut hdr).await.unwrap();
            let report_len = u16::from_le_bytes([hdr[17], hdr[18]]) as usize;
            let mut payload = vec![0u8; report_len];
            reader.read_exact(&mut payload).await.unwrap();
            hdr.extend_from_slice(&payload);
            (kind, hdr)
        }
        cli_msg::AUTO_PASTEBOARD | cli_msg::PASTEBOARD_FETCH | cli_msg::DRAG_EVENT => {
            let mut b = vec![0u8; 7];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        cli_msg::PASTEBOARD_DATA | cli_msg::DROP_EVENT => {
            let mut hdr = vec![0u8; 15];
            reader.read_exact(&mut hdr).await.unwrap();
            let comp_len = u32::from_be_bytes([hdr[11], hdr[12], hdr[13], hdr[14]]) as usize;
            let mut comp = vec![0u8; comp_len];
            if comp_len > 0 {
                reader.read_exact(&mut comp).await.unwrap();
            }
            hdr.extend_from_slice(&comp);
            (kind, hdr)
        }
        cli_msg::SET_DISPLAY_CONFIGURATION
        | MSG_MEDIA_STREAM_CONFIG
        | cli_msg::INPUT_EVENT_2
        | cli_msg::SET_KEYBOARD_INPUT_SOURCE => {
            let _pad = reader.read_u8().await.unwrap();
            let len = reader.read_u16().await.unwrap() as usize;
            let mut b = vec![0u8; len];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        cli_msg::CHANGE_SESSION_VISIBILITY => {
            let mut hdr = vec![0u8; 5];
            reader.read_exact(&mut hdr).await.unwrap();
            let msg_len = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
            let mut msg = vec![0u8; msg_len];
            reader.read_exact(&mut msg).await.unwrap();
            hdr.extend_from_slice(&msg);
            (kind, hdr)
        }
        cli_msg::FILE_COPY => {
            let _pad = reader.read_u8().await.unwrap();
            let len = reader.read_u32().await.unwrap() as usize;
            let mut b = vec![0u8; len];
            reader.read_exact(&mut b).await.unwrap();
            (kind, b)
        }
        other => panic!("unexpected RFB client message type {other:#x}"),
    }
}

#[tokio::test]
async fn loopback_889_encrypted_session_virtual_display_and_keystroke_roundtrip() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = perform_server_handshake(stream, "alex", "secret123").await;

        // Expect initial 0x1d Virtual Display, SetPixelFormat, SetEncodings, AutoFBUpdate, FBUReq.
        let mut saw_vd = false;
        let mut saw_encodings = false;
        for _ in 0..5 {
            let (kind, _body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::SET_DISPLAY_CONFIGURATION {
                saw_vd = true;
            } else if kind == 2 {
                saw_encodings = true;
            }
        }
        assert!(saw_vd, "client must send 0x1d Virtual Display config");
        assert!(saw_encodings, "client must send SetEncodings");

        // Send 0x451 AppleDisplayLayout (64x64 @ 2x virtual display) + solid RAW frame.
        writer
            .write_all(&build_display_layout_fbu(64, 64, 2.0, true))
            .await
            .unwrap();
        writer
            .write_all(&build_raw_solid_fbu(64, 64, [0x11, 0x22, 0x33, 0xff]))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        // Wait until client sends KeyEvent (type 4) with keysym 0x0061 ('a').
        let mut saw_key_a = false;
        for _ in 0..10 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == 4 {
                let down = body[0] != 0;
                let ks = u32::from_be_bytes([body[3], body[4], body[5], body[6]]);
                if down && ks == 0x0061 {
                    saw_key_a = true;
                    break;
                }
            }
        }
        assert!(saw_key_a, "server must receive encrypted RFB KeyEvent('a')");
    });

    let mut cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("secret123".to_string()),
    );
    cfg.virtual_display = true;
    cfg.initial_viewport = Some((1280, 800, 2.0));

    let (session, mut rx) = RfbSession::connect(cfg);
    // Early UI commands (mouse moves / clipboard sync) arriving before authentication finishes
    // must be drained safely and never abort the handshake.
    session.send_pointer(10, 20, 0);
    session.send_clipboard("early-sync".to_string());
    let mut got_connected = false;
    let mut got_vd_2x = false;
    let mut got_frame = false;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(got_connected && got_vd_2x && got_frame) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    desktop_name,
                    apple_889,
                    encrypted,
                    supports_virtual_display,
                    ..
                } => {
                    assert_eq!(desktop_name, "Mock Mac Studio");
                    assert!(apple_889);
                    assert!(encrypted);
                    assert!(supports_virtual_display);
                    got_connected = true;
                }
                RfbEvent::DisplayModeChanged {
                    on_virtual_display,
                    density,
                } => {
                    assert!(on_virtual_display);
                    assert!((density - 2.0).abs() < 0.01);
                    got_vd_2x = true;
                }
                RfbEvent::FrameUpdated => {
                    let delta = session.pull_delta();
                    assert_eq!((delta.fb_width, delta.fb_height), (64, 64));
                    assert!(!delta.dirty_tiles.is_empty());
                    assert_eq!(&delta.dirty_tiles[0].bgra[..4], &[0x11, 0x22, 0x33, 0xff]);
                    got_frame = true;
                }
                RfbEvent::Error(e) => panic!("unexpected RFB error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_connected && got_vd_2x && got_frame);

    session.send_key(0x0061, true);
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_high_performance_negotiation_and_error_fallback() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    // Reserve two unused ephemeral UDP ports and drop them immediately so the client can bind them.
    let p1 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let p2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let audio_port = p1.local_addr().unwrap().port();
    let video_port = p2.local_addr().unwrap().port();
    drop(p1);
    drop(p2);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = perform_server_handshake(stream, "alex", "pw").await;

        let mut advertised_1010 = false;
        for _ in 0..5 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == 2 {
                let first_enc = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                if first_enc == ENCODING_MEDIA_STREAM {
                    advertised_1010 = true;
                }
            }
        }
        assert!(advertised_1010, "SetEncodings must advertise 1010 first when HP enabled");

        // Send layout + MediaReply::Ports.
        writer
            .write_all(&build_display_layout_fbu(64, 64, 2.0, true))
            .await
            .unwrap();
        let mut ports_body = vec![0u8; 36];
        ports_body[0..2].copy_from_slice(&1u16.to_be_bytes());
        ports_body[8..10].copy_from_slice(&audio_port.to_be_bytes());
        ports_body[10..14].copy_from_slice(&1u32.to_be_bytes());
        ports_body[14..16].copy_from_slice(&video_port.to_be_bytes());
        ports_body[16..20].copy_from_slice(&1u32.to_be_bytes());
        writer
            .write_all(&build_media_reply_fbu(&ports_body))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        // Wait for client's 0x1c High Performance config offer.
        let mut saw_offer = false;
        for _ in 0..8 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == MSG_MEDIA_STREAM_CONFIG {
                assert_eq!(u16::from_be_bytes([body[0], body[1]]), 3); // version 3
                assert_eq!(&body[0x7c..0x84], b"bplist00");
                saw_offer = true;
                break;
            }
        }
        assert!(saw_offer, "client must reply to Ports with 0x1c offer");

        // Send MediaReply::Answer (kind 2), then simulate a mid-stream MediaReply::Error (kind 3).
        let mut answer = vec![0u8; 18];
        answer[0..2].copy_from_slice(&2u16.to_be_bytes());
        writer.write_all(&build_media_reply_fbu(&answer)).await.unwrap();
        writer.flush().await.unwrap();

        let mut err_reply = vec![0u8; 16];
        err_reply[0..2].copy_from_slice(&3u16.to_be_bytes());
        err_reply[8..12].copy_from_slice(&4u32.to_be_bytes());
        err_reply[12..16].copy_from_slice(&42u32.to_be_bytes());
        writer.write_all(&build_media_reply_fbu(&err_reply)).await.unwrap();
        writer.flush().await.unwrap();

        // Client must drop 1010 from SetEncodings after fallback.
        let mut dropped_1010 = false;
        for _ in 0..10 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == 2 {
                let first_enc = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                if first_enc != ENCODING_MEDIA_STREAM {
                    dropped_1010 = true;
                    break;
                }
            }
        }
        assert!(dropped_1010, "client must re-send SetEncodings without 1010 after fallback");

        // Deliver a fallback RAW frame and confirm seamless RFB recovery.
        writer
            .write_all(&build_raw_solid_fbu(64, 64, [0xaa, 0xbb, 0xcc, 0xff]))
            .await
            .unwrap();
        writer.flush().await.unwrap();
    });

    let mut cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("pw".to_string()),
    );
    cfg.virtual_display = true;
    cfg.high_performance = true;
    cfg.preferred_media_codec = MediaCodec::Hevc;
    cfg.initial_viewport = Some((1280, 800, 2.0));

    let (session, mut rx) = RfbSession::connect(cfg);
    let mut got_active = false;
    let mut got_fallback = false;
    let mut got_recovery_frame = false;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(got_active && got_fallback && got_recovery_frame) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::MediaStreamActive {
                    codec,
                    hdr,
                    video_streams,
                } => {
                    assert_eq!(codec, MediaCodec::Hevc);
                    assert!(!hdr);
                    assert_eq!(video_streams, 1);
                    got_active = true;
                }
                RfbEvent::MediaStreamFallback(_) => {
                    got_fallback = true;
                }
                RfbEvent::FrameUpdated if got_fallback => {
                    let delta = session.pull_delta();
                    assert_eq!(&delta.dirty_tiles[0].bgra[..4], &[0xaa, 0xbb, 0xcc, 0xff]);
                    got_recovery_frame = true;
                }
                RfbEvent::Error(e) => panic!("unexpected error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_active && got_fallback && got_recovery_frame);
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_udp_srtp_video_and_srtcp_feedback_roundtrip() {
    let offer = MediaOfferState::generate(MediaCodec::Hevc).unwrap();
    let srv_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let cli_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let srv_addr = srv_sock.local_addr().unwrap();
    let cli_addr = cli_sock.local_addr().unwrap();

    let tx_srtp = SrtpSender::new(&offer.video_keys.1);
    let mut rx_srtp = SrtpReceiver::new(&offer.video_keys.1);
    let mut cli_srtcp_tx = SrtcpSender::new(&offer.video_keys.0);
    let mut srv_srtcp_rx = SrtcpReceiver::new(&offer.video_keys.0);
    let mut depkt = VideoDepacketizer::new(MediaCodec::Hevc);
    let mut rate_fb = RateFeedback::new(Instant::now());

    // Server sends a fragmented 2-packet HEVC IDR access unit over real loopback UDP.
    let p1 = tx_srtp.protect(100, false, 10, 24_000, 0x0bad_f00d, 0, &[0x62, 0x01, 0x93, 1, 2, 3]);
    let p2 = tx_srtp.protect(100, true, 11, 24_000, 0x0bad_f00d, 0, &[0x62, 0x01, 0x53, 4, 5, 6]);
    srv_sock.send_to(&p1, cli_addr).await.unwrap();
    srv_sock.send_to(&p2, cli_addr).await.unwrap();

    let mut buf = [0u8; 2048];
    let n1 = cli_sock.recv(&mut buf).await.unwrap();
    let h1 = rx_srtp.unprotect(&mut buf[..n1]).unwrap();
    rate_fb.received(h1.ssrc, h1.timestamp, Instant::now());
    assert_eq!(
        depkt.push(&h1, &buf[h1.payload.0..h1.payload.1]),
        DepacketizeOutcome::Pending
    );

    let n2 = cli_sock.recv(&mut buf).await.unwrap();
    let h2 = rx_srtp.unprotect(&mut buf[..n2]).unwrap();
    rate_fb.received(h2.ssrc, h2.timestamp, Instant::now());
    match depkt.push(&h2, &buf[h2.payload.0..h2.payload.1]) {
        DepacketizeOutcome::Unit {
            nalus,
            is_keyframe,
            ack_picture,
            ..
        } => {
            assert!(is_keyframe);
            assert_eq!(ack_picture, Some(24_000));
            assert_eq!(nalus, vec![vec![19 << 1, 0x01, 1, 2, 3, 4, 5, 6]]);
        }
        other => panic!("expected complete HEVC IDR unit, got {other:?}"),
    }

    // Client sends SRTCP Receiver Report + RCTL rate feedback back over real UDP.
    let rr = cli_srtcp_tx.protect(&rtcp_receiver_report(offer.video_ssrc));
    let rctl = cli_srtcp_tx.protect(&rate_fb.report(offer.video_ssrc, Instant::now()).unwrap());
    cli_sock.send_to(&rr, srv_addr).await.unwrap();
    cli_sock.send_to(&rctl, srv_addr).await.unwrap();

    let rn1 = srv_sock.recv(&mut buf).await.unwrap();
    assert!(srv_srtcp_rx.authenticate(&buf[..rn1]).is_ok());
    let rn2 = srv_sock.recv(&mut buf).await.unwrap();
    assert!(srv_srtcp_rx.authenticate(&buf[..rn2]).is_ok());
}

#[tokio::test]
async fn loopback_889_two_way_png_clipboard_roundtrip() {
    use blick_rfb::apple_proto::{
        ClipboardContent, build_pasteboard_content, parse_pasteboard_content, srv_msg,
    };

    const ONE_BY_ONE_PNG: &[u8] = &[
        0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
        0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
        0x9c, 0x63, 0x60, 0xf8, 0xcf, 0xc0, 0xf0, 0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x89,
        0x99, 0x3d, 0x1d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60,
        0x82,
    ];

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = perform_server_handshake(stream, "alex", "secret123").await;

        // Drain initial setup messages (SetPixelFormat, SetEncodings, AutoFBUpdate, FBUReq).
        for _ in 0..4 {
            let _ = read_one_client_msg(&mut reader).await;
        }

        // Notify client that the remote Mac pasteboard changed (MiscStatus cmd = 2).
        let misc_status = [srv_msg::MISC_STATUS, 0, 0, 0, 0, 0, 0, 2];
        writer.write_all(&misc_status).await.unwrap();
        writer.flush().await.unwrap();

        // Wait for client's PASTEBOARD_FETCH (0x0b), then send an encrypted 0x1f PNG archive.
        let mut saw_fetch = false;
        for _ in 0..6 {
            let (kind, _) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::PASTEBOARD_FETCH {
                saw_fetch = true;
                break;
            }
        }
        assert!(saw_fetch, "client must send 0x0b PASTEBOARD_FETCH on MiscStatus(2)");

        let srv_msg_bytes =
            build_pasteboard_content(1, &ClipboardContent::ImagePng(ONE_BY_ONE_PNG.to_vec()))
                .unwrap();
        writer.write_all(&srv_msg_bytes).await.unwrap();
        writer.flush().await.unwrap();

        // Wait for client's outbound 0x1f PNG archive and verify exact bytes.
        let mut received_png = None;
        for _ in 0..8 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::PASTEBOARD_DATA {
                let uncomp = u32::from_be_bytes([body[7], body[8], body[9], body[10]]);
                if let Some(ClipboardContent::ImagePng(png)) =
                    parse_pasteboard_content(uncomp, &body[15..])
                {
                    received_png = Some(png);
                    break;
                }
            }
        }
        assert_eq!(received_png.as_deref(), Some(ONE_BY_ONE_PNG));
    });

    let cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("secret123".to_string()),
    );
    let (session, mut rx) = RfbSession::connect(cfg);

    let mut got_remote_png = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !got_remote_png {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::ClipboardImagePng(png) => {
                    assert_eq!(png, ONE_BY_ONE_PNG);
                    got_remote_png = true;
                    // Echo the PNG back to the server over encrypted 0x1f.
                    session.send_clipboard_image_png(png);
                }
                RfbEvent::Error(e) => panic!("unexpected error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_remote_png, "client must emit RfbEvent::ClipboardImagePng");
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_two_way_file_copy_upload_and_download() {
    use blick_rfb::file_copy::{
        self, FileTransferDirection, ServerFileCopyMsg, build_end_session, build_file_data,
        build_item_info, build_new_item, item_type, parse_server_file_copy,
    };

    let tmp_dir = std::env::temp_dir().join(format!(
        "blick-loopback-fc-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let src_file = tmp_dir.join("hello.txt");
    let expected_bytes = b"Hello from Blick native RFB 003.889 File Copy over port 5900!\n";
    std::fs::write(&src_file, expected_bytes).unwrap();
    let dl_dir = tmp_dir.join("downloads");
    std::fs::create_dir_all(&dl_dir).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = perform_server_handshake(stream, "alex", "secret123").await;

        // Drain initial setup (SetPixelFormat, SetEncodings, AutoFBUpdate, FBUReq).
        for _ in 0..4 {
            let _ = read_one_client_msg(&mut reader).await;
        }

        // 1. Expect upload sequence: StartFileReceive -> ItemInfo -> NewItem -> FileData -> EndSession.
        let mut uploaded_bytes = Vec::new();
        let mut upload_sid = 0u32;
        let mut uploaded_name = String::new();
        let mut uploaded_modified = None;
        let mut saw_start_rx = false;
        let mut saw_end_session = false;
        for _ in 0..16 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind != cli_msg::FILE_COPY {
                continue;
            }
            let sub_cmd = u16::from_be_bytes([body[2], body[3]]);
            let sid = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
            if sub_cmd == file_copy::cmd::START_FILE_RECEIVE {
                upload_sid = sid;
                saw_start_rx = true;
            } else {
                match parse_server_file_copy(&body).unwrap() {
                    ServerFileCopyMsg::NewItem { name, modified, .. } => {
                        uploaded_name = name;
                        uploaded_modified = modified;
                    }
                    ServerFileCopyMsg::FileData { data, .. } => uploaded_bytes.extend_from_slice(&data),
                    ServerFileCopyMsg::EndSession { .. } => {
                        saw_end_session = true;
                        break;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_start_rx && saw_end_session);
        assert_eq!(uploaded_name, "hello.txt");
        assert!(
            uploaded_modified
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .is_some_and(|d| d.as_secs() > 1_577_836_800),
            "uploaded NewItem must carry real file modified timestamp, not 1970-01-01 (got {uploaded_modified:?})"
        );
        assert_eq!(uploaded_bytes, expected_bytes);

        // Reply with EndStatus (cmd = 200, error_code = 0, final_name = "hello.txt").
        let name_b = b"hello.txt";
        let mut status = Vec::new();
        status.push(file_copy::MSG_FILE_COPY);
        status.push(0);
        status.extend_from_slice(&((13 + name_b.len()) as u32).to_be_bytes());
        status.extend_from_slice(&1u16.to_be_bytes());
        status.extend_from_slice(&file_copy::cmd::END_STATUS.to_be_bytes());
        status.extend_from_slice(&upload_sid.to_be_bytes());
        status.extend_from_slice(&0i16.to_be_bytes());
        status.extend_from_slice(&(name_b.len() as u16).to_be_bytes());
        status.extend_from_slice(name_b);
        status.push(0);
        writer.write_all(&status).await.unwrap();
        writer.flush().await.unwrap();

        // 2. Expect StartFileSend (download request) and stream file back to client!
        let mut dl_sid = 0u32;
        for _ in 0..8 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::FILE_COPY
                && u16::from_be_bytes([body[2], body[3]]) == file_copy::cmd::START_FILE_SEND
            {
                dl_sid = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                break;
            }
        }
        assert_ne!(dl_sid, 0, "server must receive StartFileSend");

        writer
            .write_all(&build_item_info(
                dl_sid,
                true,
                expected_bytes.len() as u64,
                1,
                0,
            ))
            .await
            .unwrap();
        writer
            .write_all(
                &build_new_item(
                    dl_sid,
                    item_type::FILE,
                    0,
                    "downloaded.txt",
                    expected_bytes.len() as u64,
                    0o644,
                )
                .unwrap(),
            )
            .await
            .unwrap();
        writer
            .write_all(&build_file_data(dl_sid, expected_bytes).unwrap())
            .await
            .unwrap();
        writer
            .write_all(&build_end_session(dl_sid, 0))
            .await
            .unwrap();
        writer.flush().await.unwrap();
    });

    let cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("secret123".to_string()),
    );
    let (session, mut rx) = RfbSession::connect(cfg);

    let mut upload_done = false;
    let mut download_done = false;
    let mut upload_id = 0u32;
    let mut download_id = 0u32;

    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline && !(upload_done && download_done) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    supports_file_copy, ..
                } => {
                    assert!(supports_file_copy);
                    upload_id = session.upload_path(src_file.clone(), "~/Desktop");
                }
                RfbEvent::FileTransferCompleted {
                    transfer_id,
                    direction,
                    final_name,
                    local_path,
                    error,
                } => {
                    assert_eq!(error, None, "unexpected transfer error");
                    if direction == FileTransferDirection::Upload {
                        assert_eq!(transfer_id, upload_id);
                        assert_eq!(final_name, "hello.txt");
                        upload_done = true;
                        download_id = session.download_path("~/Desktop/hello.txt", dl_dir.clone());
                    } else {
                        assert_eq!(transfer_id, download_id);
                        assert_eq!(final_name, "downloaded.txt");
                        let saved = local_path.expect("download must return saved path");
                        assert_eq!(std::fs::read(&saved).unwrap(), expected_bytes);
                        download_done = true;
                    }
                }
                RfbEvent::Error(e) => panic!("unexpected error: {e}"),
                _ => {}
            }
        }
    }
    assert!(upload_done && download_done);
    server.await.unwrap();
    session.disconnect();
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn loopback_889_input2_hardware_keycode_gestures_and_keyboard_sync() {
    use blick_rfb::apple_proto::{gesture_phase, scroll_phase};
    use blick_rfb::mac_keycode;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = perform_server_handshake(stream, "alex", "secret123").await;

        for _ in 0..4 {
            let _ = read_one_client_msg(&mut reader).await;
        }

        // Emit 0x455 Apple keyboard input source rectangle.
        let src_id = b"com.apple.keylayout.Swedish-Pro";
        let mut fbu = Vec::new();
        fbu.extend_from_slice(&[0u8, 0, 0, 1]);
        fbu.extend_from_slice(&[0u8; 8]);
        fbu.extend_from_slice(&enc::APPLE_KEYBOARD_SOURCE.to_be_bytes());
        fbu.extend_from_slice(&((8 + src_id.len()) as u16).to_be_bytes());
        fbu.extend_from_slice(&1u16.to_be_bytes());
        fbu.extend_from_slice(&0u32.to_be_bytes());
        fbu.extend_from_slice(&(src_id.len() as u16).to_be_bytes());
        fbu.extend_from_slice(src_id);
        writer.write_all(&fbu).await.unwrap();
        writer.flush().await.unwrap();

        let mut saw_scroll_phase = false;
        let mut saw_pinch = false;
        let mut saw_v2_key = false;
        let mut saw_set_kb = false;

        for _ in 0..16 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::INPUT_EVENT_2 && body.len() >= 4 {
                let ev_kind = u16::from_be_bytes([body[2], body[3]]);
                match ev_kind {
                    11 => {
                        let sp = u32::from_be_bytes(body[34..38].try_into().unwrap());
                        if sp == scroll_phase::BEGAN {
                            saw_scroll_phase = true;
                        }
                    }
                    3 => {
                        let mag = f64::from_be_bytes(body[4..12].try_into().unwrap());
                        let phase = u64::from_be_bytes(body[16..24].try_into().unwrap());
                        assert!((mag - 0.25).abs() < 1e-9);
                        assert_eq!(phase, gesture_phase::CHANGED);
                        saw_pinch = true;
                    }
                    12 => {
                        assert_eq!(body[5], 0x03);
                        let mut dec = [0u8; 16];
                        dec.copy_from_slice(&body[6..22]);
                        let cipher = Aes128::new(GenericArray::from_slice(&TEST_SESSION_KEY));
                        cipher.decrypt_block(GenericArray::from_mut_slice(&mut dec));
                        assert_eq!(dec[0], 0xff);
                        assert_eq!(dec[1], 1);
                        assert_eq!(u32::from_be_bytes(dec[2..6].try_into().unwrap()), b'c' as u32);
                        assert_eq!(u16::from_be_bytes([dec[14], dec[15]]), mac_keycode::C);
                        saw_v2_key = true;
                    }
                    _ => {}
                }
            } else if kind == cli_msg::SET_KEYBOARD_INPUT_SOURCE {
                let len = u16::from_be_bytes([body[2], body[3]]) as usize;
                assert_eq!(&body[4..4 + len], b"com.apple.keylayout.US");
                saw_set_kb = true;
            }
            if saw_scroll_phase && saw_pinch && saw_v2_key && saw_set_kb {
                break;
            }
        }
        assert!(saw_scroll_phase, "expected 0x17 scroll with phase");
        assert!(saw_pinch, "expected 0x17 pinch gesture");
        assert!(saw_v2_key, "expected 0x17 kind=12 hardware keycode");
        assert!(saw_set_kb, "expected 0x1a SetKeyboardInputSource");
    });

    let cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("secret123".to_string()),
    );
    let (session, mut rx) = RfbSession::connect(cfg);

    let mut saw_kb_event = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !saw_kb_event {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    supports_keyboard_sync,
                    ..
                } => {
                    assert!(supports_keyboard_sync);
                }
                RfbEvent::KeyboardInputSourceChanged {
                    input_source_id, ..
                } => {
                    assert_eq!(input_source_id, "com.apple.keylayout.Swedish-Pro");
                    saw_kb_event = true;
                    session.send_scroll_with_phase(0, 18, 200, 150, true, scroll_phase::BEGAN, 0);
                    session.send_pinch(0.25, 200, 150, gesture_phase::CHANGED);
                    session.send_key_with_keycode(b'c' as u32, Some(mac_keycode::C), true);
                    session.set_keyboard_input_source("com.apple.keylayout.US");
                }
                RfbEvent::Error(e) => panic!("unexpected error: {e}"),
                _ => {}
            }
        }
    }
    assert!(saw_kb_event, "expected KeyboardInputSourceChanged event");
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_curtain_mode_engages_and_auto_releases_on_disconnect() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, _writer) = perform_server_handshake(stream, "alex", "secret123").await;

        for _ in 0..4 {
            let _ = read_one_client_msg(&mut reader).await;
        }

        let mut saw_hide = false;
        let mut saw_show = false;
        for _ in 0..8 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::CHANGE_SESSION_VISIBILITY {
                let vis = u16::from_be_bytes([body[1], body[2]]);
                let len = u16::from_be_bytes([body[3], body[4]]) as usize;
                let msg = std::str::from_utf8(&body[5..5 + len]).unwrap();
                if vis == 0 {
                    assert_eq!(msg, "Underhåll pågår");
                    saw_hide = true;
                } else if vis == 1 {
                    assert_eq!(len, 0);
                    saw_show = true;
                    break;
                }
            }
        }
        assert!(saw_hide, "expected 0x0c Curtain hide message");
        assert!(saw_show, "expected automatic 0x0c Curtain release on disconnect");
    });

    let cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("secret123".to_string()),
    );
    let (session, mut rx) = RfbSession::connect(cfg);

    let mut connected = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !connected {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    supports_curtain, ..
                } => {
                    assert!(supports_curtain);
                    connected = true;
                    session.set_curtain_mode(true, Some("Underhåll pågår".to_string()));
                    // Disconnect without manually un-curtaining to verify automatic release!
                    session.disconnect();
                }
                RfbEvent::Error(e) => panic!("unexpected error: {e}"),
                _ => {}
            }
        }
    }
    assert!(connected);
    server.await.unwrap();
}

#[tokio::test]
async fn loopback_889_dual_virtual_display_hdr_srtp_media_streams() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let v1_srv = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let v2_srv = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let a_srv = UdpSocket::bind("0.0.0.0:0").await.unwrap();
    let v1_port = v1_srv.local_addr().unwrap().port();
    let v2_port = v2_srv.local_addr().unwrap().port();
    let a_port = a_srv.local_addr().unwrap().port();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = perform_server_handshake(stream, "alex", "pw").await;

        let mut saw_dual_hdr_config = false;
        for _ in 0..5 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::SET_DISPLAY_CONFIGURATION {
                let display_count = u16::from_be_bytes([body[2], body[3]]);
                assert_eq!(display_count, 2, "expected 2 virtual displays in 0x1d");
                let first_mode_flags_off = 8 + 0x9c + 0x18;
                let flags = u32::from_be_bytes(
                    body[first_mode_flags_off..first_mode_flags_off + 4]
                        .try_into()
                        .unwrap(),
                );
                assert_eq!(flags, 1, "expected HDR mode flag bit 0 in 0x1d");
                saw_dual_hdr_config = true;
            }
        }
        assert!(saw_dual_hdr_config, "expected dual HDR 0x1d SetDisplayConfiguration");

        // Send layout + MediaReply::Ports with HDR (flags = 3) on both video1 and video2.
        writer
            .write_all(&build_display_layout_fbu(2560, 1600, 2.0, true))
            .await
            .unwrap();
        let mut ports_body = vec![0u8; 36];
        ports_body[0..2].copy_from_slice(&1u16.to_be_bytes());
        ports_body[8..10].copy_from_slice(&a_port.to_be_bytes());
        ports_body[10..14].copy_from_slice(&1u32.to_be_bytes());
        ports_body[14..16].copy_from_slice(&v1_port.to_be_bytes());
        ports_body[16..20].copy_from_slice(&3u32.to_be_bytes()); // enabled + HDR
        ports_body[20..22].copy_from_slice(&v2_port.to_be_bytes());
        ports_body[22..26].copy_from_slice(&3u32.to_be_bytes()); // enabled + HDR
        writer
            .write_all(&build_media_reply_fbu(&ports_body))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        // Wait for 0x1c carrying BOTH video1 and video2 keys + offers.
        let mut v1_server_key = [0u8; 46];
        let mut v2_server_key = [0u8; 46];
        let mut saw_dual_offer = false;
        for _ in 0..8 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == MSG_MEDIA_STREAM_CONFIG {
                let audio_len = u16::from_be_bytes([body[6], body[7]]) as usize;
                let video1_len = u16::from_be_bytes([body[8], body[9]]) as usize;
                let video2_len = u16::from_be_bytes([body[10], body[11]]) as usize;
                assert!(video2_len > 0, "0x1c must carry secondary video2 offer");
                // body starts at msg[4], so audio_offer starts at body[0x7c].
                let v1_keys_off = 0x7c + audio_len;
                v1_server_key.copy_from_slice(&body[v1_keys_off + 46..v1_keys_off + 92]);
                let v2_keys_off = v1_keys_off + 92 + video1_len;
                v2_server_key.copy_from_slice(&body[v2_keys_off + 46..v2_keys_off + 92]);
                saw_dual_offer = true;
                break;
            }
        }
        assert!(saw_dual_offer, "expected dual-video 0x1c offer");

        // Send MediaReply::Answer advertising 2 videos (video2_len > 0).
        let mut answer = vec![0u8; 20];
        answer[0..2].copy_from_slice(&2u16.to_be_bytes());
        answer[12..14].copy_from_slice(&2u16.to_be_bytes()); // video2_len = 2
        writer
            .write_all(&build_media_reply_fbu(&answer))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        // Receive initial SRTCP keepalive from client on both video1 and video2 UDP sockets,
        // then send an encrypted HEVC IDR keyframe back on each stream.
        let mut buf = [0u8; 1024];
        let (_, v1_cli_addr) = v1_srv.recv_from(&mut buf).await.unwrap();
        let (_, v2_cli_addr) = v2_srv.recv_from(&mut buf).await.unwrap();

        let s1 = SrtpSender::new(&v1_server_key);
        let s2 = SrtpSender::new(&v2_server_key);
        let idr_nal_1 = [19u8 << 1, 0x01, 0x11, 0x22];
        let idr_nal_2 = [19u8 << 1, 0x01, 0x33, 0x44];
        let pkt1 = s1.protect(100, true, 1, 24_000, 0x1111_1111, 0, &idr_nal_1);
        let pkt2 = s2.protect(100, true, 1, 24_000, 0x2222_2222, 0, &idr_nal_2);
        v1_srv.send_to(&pkt1, v1_cli_addr).await.unwrap();
        v2_srv.send_to(&pkt2, v2_cli_addr).await.unwrap();
        // Keep TCP connection alive until the client finishes verifying both UDP frames.
        let _ = done_rx.await;
    });

    let mut cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("pw".to_string()),
    );
    cfg.virtual_display = true;
    cfg.high_performance = true;
    cfg.hdr = true;
    cfg.virtual_display_count = 2;
    cfg.preferred_media_codec = MediaCodec::Hevc;
    cfg.initial_viewport = Some((1280, 800, 2.0));

    let (session, mut rx) = RfbSession::connect(cfg);
    let mut got_active = false;
    let mut got_d0 = false;
    let mut got_d1 = false;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(got_active && got_d0 && got_d1) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::MediaStreamActive {
                    codec,
                    hdr,
                    video_streams,
                } => {
                    assert_eq!(codec, MediaCodec::Hevc);
                    assert!(hdr);
                    assert_eq!(video_streams, 2);
                    got_active = true;
                }
                RfbEvent::MediaVideoFrame(frame) => {
                    assert!(frame.is_hdr);
                    assert!(frame.is_keyframe);
                    if frame.display_index == 0 {
                        got_d0 = true;
                    } else if frame.display_index == 1 {
                        got_d1 = true;
                    }
                }
                RfbEvent::Error(e) => panic!("unexpected error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_active && got_d0 && got_d1, "got_active={got_active} got_d0={got_d0} got_d1={got_d1}");
    let _ = done_tx.send(());
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_srp_type36_auth_rekey_and_framebuffer_roundtrip() {
    use blick_rfb::srp::{
        RFC5054_1024_N_HEX, SEC_APPLE_SRP, SrpServerVerify, SrpTestServer,
        encode_srp_step1_challenge, encode_srp_step2_verify, parse_srp_step1_request,
        parse_srp_step2_response,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, write_half) = stream.into_split();
        let mut reader = SessionReader::new(read_half);
        let mut writer = SessionWriter::new(write_half);

        // 1. Banner
        writer.write_all(b"RFB 003.889\n").await.unwrap();
        writer.flush().await.unwrap();
        let mut cli_banner = [0u8; 12];
        reader.read_exact(&mut cli_banner).await.unwrap();
        assert_eq!(&cli_banner, b"RFB 003.889\n");

        // 2. Offer both Type 30 (ARD) and Type 36 (SRP) — client must prefer Type 36!
        writer.write_all(&[2u8, 30, SEC_APPLE_SRP]).await.unwrap();
        writer.flush().await.unwrap();
        let chosen = reader.read_u8().await.unwrap();
        assert_eq!(chosen, SEC_APPLE_SRP, "client must prefer Security Type 36 (SRP)");

        // 3. SRP Step 1: read client identity
        let req_len = reader.read_u32().await.unwrap() as usize;
        let mut req_buf = vec![0u8; req_len];
        reader.read_exact(&mut req_buf).await.unwrap();
        let (_authzid, authcid, _cn, _cb) = parse_srp_step1_request(&req_buf).unwrap();
        assert_eq!(authcid, "alex");

        let n_bytes: Vec<u8> = RFC5054_1024_N_HEX
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect();
        let n = BigUint::from_bytes_be(&n_bytes);
        let srp_srv = SrpTestServer::new(
            n,
            BigUint::from(2u8),
            vec![0x99u8; 32],
            32,
            "srp-secret-pass",
            &[0x44u8; 32],
        );

        // Send Server Step 1 challenge
        let ch_wire = encode_srp_step1_challenge(&srp_srv.challenge()).unwrap();
        writer.write_all(&ch_wire).await.unwrap();
        writer.flush().await.unwrap();

        // 4. SRP Step 2: read client (A, M1, options, cIV), verify M1, send M2
        let resp_len = reader.read_u32().await.unwrap() as usize;
        let mut resp_buf = vec![0u8; resp_len];
        reader.read_exact(&mut resp_buf).await.unwrap();
        let (a_pub, m1, opts, c_iv) = parse_srp_step2_response(&resp_buf).unwrap();
        assert!(opts.contains("mda=SHA-512"));
        assert!(opts.contains("kdf=SALTED-SHA512-PBKDF2"));
        assert_eq!(c_iv.len(), 16);

        let (m2, wrap_key) = srp_srv.verify_client(&a_pub, &m1).unwrap();
        let verify_wire = encode_srp_step2_verify(&SrpServerVerify {
            m2: m2.to_vec(),
            server_iv: vec![0x77u8; 16],
            session_id: String::new(),
            ttl: 0,
        })
        .unwrap();
        writer.write_all(&verify_wire).await.unwrap();
        // Standard RFB SecurityResult = 0 (OK)
        writer.write_all(&0u32.to_be_bytes()).await.unwrap();
        writer.flush().await.unwrap();

        // 5. ClientInit + Extended ServerInit + 0x44f rekey wrapped with SRP SHA-256(K)[0..16]!
        assert_eq!(reader.read_u8().await.unwrap(), 0x81);
        let ext_name = build_extended_server_init("SRP Mac");
        let mut init = Vec::new();
        init.extend_from_slice(&64u16.to_be_bytes());
        init.extend_from_slice(&64u16.to_be_bytes());
        init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
        init.extend_from_slice(&(ext_name.len() as u32).to_be_bytes());
        init.extend_from_slice(&ext_name);
        writer.write_all(&init).await.unwrap();
        writer.flush().await.unwrap();

        // Cleartext prelude before encryption: ViewerInfo (66), SetMode (4), AutoPasteboard (8), SetEncryption x2 (12 + 8).
        let mut prelude = [0u8; 66 + 4 + 8 + 12 + 8];
        reader.read_exact(&mut prelude).await.unwrap();
        assert_eq!(prelude[0], cli_msg::VIEWER_INFO);
        assert_eq!(prelude[78], cli_msg::SET_ENCRYPTION);
        writer
            .write_all(&build_rekey_fbu(&wrap_key, &TEST_SESSION_KEY, &TEST_SESSION_IV))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        reader.enable_encryption(&TEST_SESSION_KEY, TEST_SESSION_IV);
        writer.enable_encryption(&TEST_SESSION_KEY, TEST_SESSION_IV);

        // Drain initial encrypted client setup & deliver an encrypted framebuffer update!
        for _ in 0..4 {
            let _ = read_one_client_msg(&mut reader).await;
        }
        writer
            .write_all(&build_raw_solid_fbu(64, 64, [0x11, 0x55, 0x99, 0xff]))
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let _ = done_rx.await;
    });

    let cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("srp-secret-pass".to_string()),
    );
    let (session, mut rx) = RfbSession::connect(cfg);

    let mut got_connected = false;
    let mut got_frame = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(got_connected && got_frame) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    desktop_name,
                    apple_889,
                    encrypted,
                    ..
                } => {
                    assert_eq!(desktop_name, "SRP Mac");
                    assert!(apple_889);
                    assert!(encrypted);
                    got_connected = true;
                }
                RfbEvent::FrameUpdated => {
                    let delta = session.pull_delta();
                    assert_eq!(&delta.dirty_tiles[0].bgra[..4], &[0x11, 0x55, 0x99, 0xff]);
                    got_frame = true;
                }
                RfbEvent::Error(e) => panic!("unexpected SRP error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_connected && got_frame);
    let _ = done_tx.send(());
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_drag_and_drop_roundtrip() {
    use blick_rfb::apple_proto::{
        build_drop_event_file_urls, parse_server_sent_drag, srv_msg,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, mut writer) = perform_server_handshake(stream, "alex", "secret123").await;

        let mut saw_drop_start = false;
        let mut saw_drop_cancel = false;
        let mut saw_drag_query = false;

        for _ in 0..24 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::DROP_EVENT {
                let drag_id = u32::from_be_bytes([body[3], body[4], body[5], body[6]]);
                let uncomp_len = u32::from_be_bytes([body[7], body[8], body[9], body[10]]);
                let comp_len = u32::from_be_bytes([body[11], body[12], body[13], body[14]]) as usize;
                if comp_len > 0 {
                    let parsed =
                        parse_server_sent_drag(drag_id, uncomp_len, &body[15..15 + comp_len])
                            .expect("valid drop archive");
                    assert_eq!(parsed.file_paths, vec!["/tmp/invoice 2026.pdf"]);
                    saw_drop_start = true;

                    // Reply with 0x1e FILE_DROP_DESTINATION telling viewer where Finder accepted it.
                    let dest = b"/Users/alex/Documents/Invoices";
                    let mut reply = Vec::with_capacity(12 + dest.len());
                    reply.extend_from_slice(&[srv_msg::FILE_DROP_DESTINATION, 0, 0, 0]);
                    reply.extend_from_slice(&drag_id.to_be_bytes());
                    reply.extend_from_slice(&(dest.len() as u32).to_be_bytes());
                    reply.extend_from_slice(dest);
                    writer.write_all(&reply).await.unwrap();
                    writer.flush().await.unwrap();
                } else {
                    assert_eq!(uncomp_len, 0);
                    saw_drop_cancel = true;
                }
            } else if kind == cli_msg::DRAG_EVENT {
                let drag_id = u32::from_be_bytes([body[3], body[4], body[5], body[6]]);
                assert!(drag_id >= 1);
                saw_drag_query = true;

                // Reply with 0x20 ServerSentDrag containing two remote file URLs, followed by drag-end.
                let mut drag_msg = build_drop_event_file_urls(
                    drag_id,
                    &[
                        "file:///Users/alex/Desktop/Report%20A.pdf".to_string(),
                        "file:///Users/alex/Desktop/Data%20Folder/".to_string(),
                    ],
                )
                .unwrap();
                drag_msg[0] = srv_msg::SERVER_SENT_DRAG;
                writer.write_all(&drag_msg).await.unwrap();

                let mut end_msg = [0u8; 16];
                end_msg[0] = srv_msg::SERVER_SENT_DRAG;
                end_msg[4..8].copy_from_slice(&drag_id.to_be_bytes());
                writer.write_all(&end_msg).await.unwrap();
                writer.flush().await.unwrap();
            }
            if saw_drop_start && saw_drop_cancel && saw_drag_query {
                break;
            }
        }
        assert!(saw_drop_start && saw_drop_cancel && saw_drag_query);
        let _ = done_rx.await;
    });

    let cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("secret123".to_string()),
    );
    let (session, mut rx) = RfbSession::connect(cfg);

    let mut got_connected = false;
    let mut got_drop_dest = false;
    let mut got_remote_drag = false;
    let mut got_remote_drag_end = false;
    let mut started_drag_id = 0u32;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && !(got_connected && got_drop_dest && got_remote_drag && got_remote_drag_end)
    {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    supports_drag_drop, ..
                } => {
                    assert!(supports_drag_drop);
                    got_connected = true;
                    started_drag_id =
                        session.start_remote_drag(&[std::path::PathBuf::from("/tmp/invoice 2026.pdf")]);
                }
                RfbEvent::RemoteDropDestination {
                    session_id,
                    dest_path,
                } => {
                    assert_eq!(session_id, started_drag_id);
                    assert_eq!(dest_path, "/Users/alex/Documents/Invoices");
                    got_drop_dest = true;
                    session.cancel_remote_drag(started_drag_id);
                    let _ = session.query_remote_drag();
                }
                RfbEvent::RemoteDragReceived(payload) => {
                    if payload.file_paths.is_empty() {
                        got_remote_drag_end = true;
                    } else {
                        assert_eq!(
                            payload.file_paths,
                            vec![
                                "/Users/alex/Desktop/Report A.pdf",
                                "/Users/alex/Desktop/Data Folder",
                            ]
                        );
                        got_remote_drag = true;
                    }
                }
                RfbEvent::Error(e) => panic!("unexpected drag/drop error: {e}"),
                _ => {}
            }
        }
    }
    assert!(
        got_connected && got_drop_dest && got_remote_drag && got_remote_drag_end,
        "connected={got_connected} drop_dest={got_drop_dest} drag={got_remote_drag} drag_end={got_remote_drag_end}"
    );
    let _ = done_tx.send(());
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_rsa_srp_type33_auth_and_encrypted_session() {
    use blick_rfb::rsa_auth::{
        SEC_APPLE_RSA_SRP, decrypt_pkcs1_v15_for_test, encode_pkcs1_public_key_der,
        encode_rsa_key_reply_for_test, encode_rsa_srp_reply_for_test, test_rsa_1024_keypair,
    };
    use blick_rfb::srp::{
        RFC5054_1024_N_HEX, SrpServerVerify, SrpTestServer, encode_srp_step1_challenge,
        encode_srp_step2_verify, parse_srp_step1_request, parse_srp_step2_response,
    };

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, write_half) = stream.into_split();
        let mut reader = SessionReader::new(read_half);
        let mut writer = SessionWriter::new(write_half);

        writer.write_all(b"RFB 003.889\n").await.unwrap();
        writer.flush().await.unwrap();
        let mut cli_banner = [0u8; 12];
        reader.read_exact(&mut cli_banner).await.unwrap();
        assert_eq!(&cli_banner, b"RFB 003.889\n");

        // Advertise Type 30, 36, and 33 — Blick must prefer Type 33 (RSA-SRP).
        writer.write_all(&[3, 30, 36, SEC_APPLE_RSA_SRP]).await.unwrap();
        writer.flush().await.unwrap();
        let chosen = reader.read_u8().await.unwrap();
        assert_eq!(chosen, SEC_APPLE_RSA_SRP);

        // Step 0: Client RSA key request (opcode 0)
        let kreq_len = reader.read_u32().await.unwrap() as usize;
        assert_eq!(kreq_len, 10);
        let mut kreq = vec![0u8; kreq_len];
        reader.read_exact(&mut kreq).await.unwrap();
        assert_eq!(&kreq[2..6], b"RSA1");
        assert_eq!(u16::from_be_bytes([kreq[6], kreq[7]]), 0);

        let (rsa_n, rsa_e, rsa_d) = test_rsa_1024_keypair();
        let pub_der = encode_pkcs1_public_key_der(&rsa_n, &rsa_e);
        let key_reply = encode_rsa_key_reply_for_test(&pub_der);
        writer.write_all(&key_reply).await.unwrap();
        writer.flush().await.unwrap();

        // Step 1: Client RSA-encrypted SRP Step 1 (opcode 2)
        let s1_len = reader.read_u32().await.unwrap() as usize;
        let mut s1_pkt = vec![0u8; s1_len];
        reader.read_exact(&mut s1_pkt).await.unwrap();
        assert_eq!(&s1_pkt[2..6], b"RSA1");
        assert_eq!(u16::from_be_bytes([s1_pkt[6], s1_pkt[7]]), 2);
        let ct_len = u16::from_be_bytes([s1_pkt[8], s1_pkt[9]]) as usize;
        let decrypted_step1 =
            decrypt_pkcs1_v15_for_test(&s1_pkt[10..10 + ct_len], &rsa_d, &rsa_n).unwrap();
        let (_, authcid, _, _) = parse_srp_step1_request(&decrypted_step1).unwrap();
        assert_eq!(authcid, "alex");

        let n_bytes: Vec<u8> = RFC5054_1024_N_HEX
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect();
        let srp_srv = SrpTestServer::new(
            BigUint::from_bytes_be(&n_bytes),
            BigUint::from(2u8),
            vec![0x73u8; 32],
            32,
            "rsa-srp-pass",
            &[0x44u8; 32],
        );
        let ch_framed = encode_srp_step1_challenge(&srp_srv.challenge()).unwrap();
        let ch_reply = encode_rsa_srp_reply_for_test(&ch_framed[4..]);
        writer.write_all(&ch_reply).await.unwrap();
        writer.flush().await.unwrap();

        // Step 2: Client plaintext SRP Step 2 inside RSA1 opcode=2
        let s2_len = reader.read_u32().await.unwrap() as usize;
        let mut s2_pkt = vec![0u8; s2_len];
        reader.read_exact(&mut s2_pkt).await.unwrap();
        assert_eq!(&s2_pkt[2..6], b"RSA1");
        assert_eq!(u16::from_be_bytes([s2_pkt[6], s2_pkt[7]]), 2);
        let d2_len = u16::from_be_bytes([s2_pkt[8], s2_pkt[9]]) as usize;
        let (a_pub, m1, _, _) = parse_srp_step2_response(&s2_pkt[10..10 + d2_len]).unwrap();
        let (m2, wrap_key) = srp_srv.verify_client(&a_pub, &m1).unwrap();

        let verify_framed = encode_srp_step2_verify(&SrpServerVerify {
            m2: m2.to_vec(),
            server_iv: vec![0x99u8; 16],
            session_id: String::new(),
            ttl: 0,
        })
        .unwrap();
        let verify_reply = encode_rsa_srp_reply_for_test(&verify_framed[4..]);
        writer.write_all(&verify_reply).await.unwrap();
        writer.write_all(&0u32.to_be_bytes()).await.unwrap();
        writer.flush().await.unwrap();

        assert_eq!(reader.read_u8().await.unwrap(), 0x81);
        let ext_name = build_extended_server_init("RSA-SRP Mac");
        let mut init = Vec::new();
        init.extend_from_slice(&64u16.to_be_bytes());
        init.extend_from_slice(&64u16.to_be_bytes());
        init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
        init.extend_from_slice(&(ext_name.len() as u32).to_be_bytes());
        init.extend_from_slice(&ext_name);
        writer.write_all(&init).await.unwrap();
        writer.flush().await.unwrap();

        let mut prelude = [0u8; 66 + 4 + 8 + 12 + 8];
        reader.read_exact(&mut prelude).await.unwrap();
        assert_eq!(prelude[0], cli_msg::VIEWER_INFO);
        assert_eq!(prelude[78], cli_msg::SET_ENCRYPTION);
        writer
            .write_all(&build_rekey_fbu(&wrap_key, &TEST_SESSION_KEY, &TEST_SESSION_IV))
            .await
            .unwrap();
        writer.flush().await.unwrap();
        reader.enable_encryption(&TEST_SESSION_KEY, TEST_SESSION_IV);
        writer.enable_encryption(&TEST_SESSION_KEY, TEST_SESSION_IV);

        for _ in 0..4 {
            let _ = read_one_client_msg(&mut reader).await;
        }
        writer
            .write_all(&build_raw_solid_fbu(64, 64, [0x22, 0x66, 0xaa, 0xff]))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let _ = done_rx.await;
    });

    let cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("rsa-srp-pass".to_string()),
    );
    let (session, mut rx) = RfbSession::connect(cfg);
    // Early UI commands (mouse moves / clipboard sync) arriving before authentication finishes
    // must be drained safely and never abort the handshake.
    session.send_pointer(10, 20, 0);
    session.send_clipboard("early-sync".to_string());
    let mut got_connected = false;
    let mut got_frame = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(got_connected && got_frame) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    desktop_name,
                    apple_889,
                    encrypted,
                    host_rsa_fingerprint,
                    ..
                } => {
                    assert_eq!(desktop_name, "RSA-SRP Mac");
                    assert!(apple_889);
                    assert!(encrypted);
                    assert!(host_rsa_fingerprint.as_deref().is_some_and(|fp| fp.len() == 95));
                    got_connected = true;
                }
                RfbEvent::FrameUpdated => {
                    let delta = session.pull_delta();
                    assert_eq!(&delta.dirty_tiles[0].bgra[..4], &[0x22, 0x66, 0xaa, 0xff]);
                    got_frame = true;
                }
                RfbEvent::Error(e) => panic!("unexpected RSA-SRP error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_connected && got_frame);
    let _ = done_tx.send(());
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_rsa_host_key_pinning_matches_and_rejects_mismatch() {
    use blick_rfb::rsa_auth::{
        RsaPublicKey, SEC_APPLE_RSA_SRP, decrypt_pkcs1_v15_for_test, encode_pkcs1_public_key_der,
        encode_rsa_key_reply_for_test, encode_rsa_srp_reply_for_test, test_rsa_1024_keypair,
    };
    use blick_rfb::srp::{
        RFC5054_1024_N_HEX, SrpServerVerify, SrpTestServer, encode_srp_step1_challenge,
        encode_srp_step2_verify, parse_srp_step1_request, parse_srp_step2_response,
    };

    let (rsa_n, rsa_e, rsa_d) = test_rsa_1024_keypair();
    let pub_der = encode_pkcs1_public_key_der(&rsa_n, &rsa_e);
    let actual_fp = RsaPublicKey::from_der(&pub_der)
        .unwrap()
        .fingerprint_colon_hex();

    // --- Case 1: Mismatched pin MUST abort immediately before sending Step 1 credentials ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let pub_der_srv = pub_der.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, write_half) = stream.into_split();
            let mut reader = SessionReader::new(read_half);
            let mut writer = SessionWriter::new(write_half);

            writer.write_all(b"RFB 003.889\n").await.unwrap();
            writer.flush().await.unwrap();
            let mut cli_banner = [0u8; 12];
            reader.read_exact(&mut cli_banner).await.unwrap();

            writer.write_all(&[1, SEC_APPLE_RSA_SRP]).await.unwrap();
            writer.flush().await.unwrap();
            assert_eq!(reader.read_u8().await.unwrap(), SEC_APPLE_RSA_SRP);

            // Step 0 key request
            let kreq_len = reader.read_u32().await.unwrap() as usize;
            let mut kreq = vec![0u8; kreq_len];
            reader.read_exact(&mut kreq).await.unwrap();
            writer
                .write_all(&encode_rsa_key_reply_for_test(&pub_der_srv))
                .await
                .unwrap();
            writer.flush().await.unwrap();

            // Client must disconnect immediately without transmitting Step 1 credentials.
            let mut extra = [0u8; 1];
            let next_read = reader.read_exact(&mut extra).await;
            assert!(
                next_read.is_err(),
                "client sent credential bytes despite RSA host key mismatch!"
            );
        });

        let mut cfg = ConnectionConfig::new(
            "127.0.0.1",
            port,
            Some("alex".to_string()),
            Some("secret-never-sent".to_string()),
        );
        let wrong_fp = "00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff:00:11:22:33:44:55:66:77:88:99:aa:bb:cc:dd:ee:ff";
        cfg.expected_rsa_fingerprint = Some(wrong_fp.to_string());

        let (_session, mut rx) = RfbSession::connect(cfg);
        let mut saw_mismatch = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !saw_mismatch {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                match ev {
                    RfbEvent::HostKeyMismatch { expected, actual } => {
                        assert_eq!(expected, wrong_fp);
                        assert_eq!(actual, actual_fp);
                        saw_mismatch = true;
                    }
                    RfbEvent::Connected { .. } => {
                        panic!("client must not connect when RSA host key mismatches");
                    }
                    RfbEvent::Error(e) => {
                        panic!("expected HostKeyMismatch event, got generic Error: {e}");
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_mismatch, "expected HostKeyMismatch event");
        server.await.unwrap();
    }

    // --- Case 2: Matching pin (even uppercase without colons) completes handshake cleanly ---
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let pub_der_srv = pub_der.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (read_half, write_half) = stream.into_split();
            let mut reader = SessionReader::new(read_half);
            let mut writer = SessionWriter::new(write_half);

            writer.write_all(b"RFB 003.889\n").await.unwrap();
            writer.flush().await.unwrap();
            let mut cli_banner = [0u8; 12];
            reader.read_exact(&mut cli_banner).await.unwrap();

            writer.write_all(&[1, SEC_APPLE_RSA_SRP]).await.unwrap();
            writer.flush().await.unwrap();
            assert_eq!(reader.read_u8().await.unwrap(), SEC_APPLE_RSA_SRP);

            let kreq_len = reader.read_u32().await.unwrap() as usize;
            let mut kreq = vec![0u8; kreq_len];
            reader.read_exact(&mut kreq).await.unwrap();
            writer
                .write_all(&encode_rsa_key_reply_for_test(&pub_der_srv))
                .await
                .unwrap();
            writer.flush().await.unwrap();

            let s1_len = reader.read_u32().await.unwrap() as usize;
            let mut s1_pkt = vec![0u8; s1_len];
            reader.read_exact(&mut s1_pkt).await.unwrap();
            let ct_len = u16::from_be_bytes([s1_pkt[8], s1_pkt[9]]) as usize;
            let dec = decrypt_pkcs1_v15_for_test(&s1_pkt[10..10 + ct_len], &rsa_d, &rsa_n).unwrap();
            let (_, authcid, _, _) = parse_srp_step1_request(&dec).unwrap();
            assert_eq!(authcid, "alex");

            let n_bytes: Vec<u8> = RFC5054_1024_N_HEX
                .as_bytes()
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
                .collect();
            let srp_srv = SrpTestServer::new(
                BigUint::from_bytes_be(&n_bytes),
                BigUint::from(2u8),
                vec![0x51u8; 32],
                32,
                "pinned-pass",
                &[0x33u8; 32],
            );
            let ch_framed = encode_srp_step1_challenge(&srp_srv.challenge()).unwrap();
            writer
                .write_all(&encode_rsa_srp_reply_for_test(&ch_framed[4..]))
                .await
                .unwrap();
            writer.flush().await.unwrap();

            let s2_len = reader.read_u32().await.unwrap() as usize;
            let mut s2_pkt = vec![0u8; s2_len];
            reader.read_exact(&mut s2_pkt).await.unwrap();
            let d2_len = u16::from_be_bytes([s2_pkt[8], s2_pkt[9]]) as usize;
            let (a_pub, m1, _, _) = parse_srp_step2_response(&s2_pkt[10..10 + d2_len]).unwrap();
            let (m2, wrap_key) = srp_srv.verify_client(&a_pub, &m1).unwrap();
            let v_framed = encode_srp_step2_verify(&SrpServerVerify {
                m2: m2.to_vec(),
                server_iv: vec![0x88u8; 16],
                session_id: String::new(),
                ttl: 0,
            })
            .unwrap();
            writer
                .write_all(&encode_rsa_srp_reply_for_test(&v_framed[4..]))
                .await
                .unwrap();
            writer.write_all(&0u32.to_be_bytes()).await.unwrap();
            writer.flush().await.unwrap();

            assert_eq!(reader.read_u8().await.unwrap(), 0x81);
            let ext_name = build_extended_server_init("Pinned Mac");
            let mut init = Vec::new();
            init.extend_from_slice(&64u16.to_be_bytes());
            init.extend_from_slice(&64u16.to_be_bytes());
            init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
            init.extend_from_slice(&(ext_name.len() as u32).to_be_bytes());
            init.extend_from_slice(&ext_name);
            writer.write_all(&init).await.unwrap();
            writer.flush().await.unwrap();

            let mut prelude = [0u8; 66 + 4 + 8 + 12 + 8];
            reader.read_exact(&mut prelude).await.unwrap();
            writer
                .write_all(&build_rekey_fbu(&wrap_key, &TEST_SESSION_KEY, &TEST_SESSION_IV))
                .await
                .unwrap();
            writer.flush().await.unwrap();
            let _ = done_rx.await;
        });

        let mut cfg = ConnectionConfig::new(
            "127.0.0.1",
            port,
            Some("alex".to_string()),
            Some("pinned-pass".to_string()),
        );
        cfg.expected_rsa_fingerprint = Some(actual_fp.replace(':', "").to_ascii_uppercase());
        let (session, mut rx) = RfbSession::connect(cfg);
        let mut got_connected = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !got_connected {
            if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                match ev {
                    RfbEvent::Connected {
                        host_rsa_fingerprint,
                        ..
                    } => {
                        assert_eq!(host_rsa_fingerprint.as_deref(), Some(actual_fp.as_str()));
                        got_connected = true;
                    }
                    RfbEvent::Error(e) => panic!("unexpected pinned connect error: {e}"),
                    RfbEvent::HostKeyMismatch { .. } => {
                        panic!("matching pin must not emit HostKeyMismatch");
                    }
                    _ => {}
                }
            }
        }
        assert!(got_connected);
        let _ = done_tx.send(());
        server.await.unwrap();
        session.disconnect();
    }
}

#[tokio::test]
async fn loopback_889_ask_for_permission_type32_and_encrypted_session() {
    use blick_rfb::rsa_auth::{SEC_APPLE_ASK_CONTROL, SEC_APPLE_ASK_OBSERVE};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (read_half, write_half) = stream.into_split();
        let mut reader = SessionReader::new(read_half);
        let mut writer = SessionWriter::new(write_half);

        writer.write_all(b"RFB 003.889\n").await.unwrap();
        writer.flush().await.unwrap();
        let mut cli_banner = [0u8; 12];
        reader.read_exact(&mut cli_banner).await.unwrap();
        assert_eq!(&cli_banner, b"RFB 003.889\n");

        // Advertise Ask-for-Permission Observe (31) and Control (32) alongside Type 30.
        writer
            .write_all(&[3, 30, SEC_APPLE_ASK_OBSERVE, SEC_APPLE_ASK_CONTROL])
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let chosen = reader.read_u8().await.unwrap();
        assert_eq!(chosen, SEC_APPLE_ASK_CONTROL);

        // Send DH challenge (identical framing to Type 30).
        let prime_bytes: [u8; 16] = [
            0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff,
        ];
        let generator: u16 = 5;
        let server_priv_bytes: [u8; 16] = [
            0x13, 0x37, 0x42, 0x01, 0xaa, 0xbb, 0xcc, 0xdd, 0x10, 0x20, 0x30, 0x40, 0x50, 0x60,
            0x70, 0x80,
        ];
        let prime = BigUint::from_bytes_be(&prime_bytes);
        let server_priv = BigUint::from_bytes_be(&server_priv_bytes);
        let server_pub = BigUint::from(generator).modpow(&server_priv, &prime);
        let server_pub_bytes = to_padded_be(&server_pub, 16);

        writer.write_all(&generator.to_be_bytes()).await.unwrap();
        writer.write_all(&16u16.to_be_bytes()).await.unwrap();
        writer.write_all(&prime_bytes).await.unwrap();
        writer.write_all(&server_pub_bytes).await.unwrap();
        writer.flush().await.unwrap();

        let mut enc_creds = [0u8; 128];
        let mut client_pub_bytes = [0u8; 16];
        reader.read_exact(&mut enc_creds).await.unwrap();
        reader.read_exact(&mut client_pub_bytes).await.unwrap();

        let shared = BigUint::from_bytes_be(&client_pub_bytes).modpow(&server_priv, &prime);
        let wrap_key: [u8; 16] = Md5::digest(to_padded_be(&shared, 16)).into();
        let aes = Aes128::new(GenericArray::from_slice(&wrap_key));
        for block in enc_creds.as_chunks_mut::<16>().0 {
            aes.decrypt_block(GenericArray::from_mut_slice(block));
        }
        let name_end = enc_creds[..64].iter().position(|&b| b == 0).unwrap();
        assert_eq!(&enc_creds[..name_end], b"Alexander Guest");

        // Simulate user approving the request -> SecurityResult = 0.
        writer.write_all(&0u32.to_be_bytes()).await.unwrap();
        writer.flush().await.unwrap();

        assert_eq!(reader.read_u8().await.unwrap(), 0x81);
        let ext_name = build_extended_server_init("Guest Mac");
        let mut init = Vec::new();
        init.extend_from_slice(&64u16.to_be_bytes());
        init.extend_from_slice(&64u16.to_be_bytes());
        init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]);
        init.extend_from_slice(&(ext_name.len() as u32).to_be_bytes());
        init.extend_from_slice(&ext_name);
        writer.write_all(&init).await.unwrap();
        writer.flush().await.unwrap();

        let mut prelude = [0u8; 66 + 4 + 8 + 12 + 8];
        reader.read_exact(&mut prelude).await.unwrap();
        assert_eq!(prelude[0], cli_msg::VIEWER_INFO);
        assert_eq!(prelude[78], cli_msg::SET_ENCRYPTION);
        writer
            .write_all(&build_rekey_fbu(&wrap_key, &TEST_SESSION_KEY, &TEST_SESSION_IV))
            .await
            .unwrap();
        writer.flush().await.unwrap();
        reader.enable_encryption(&TEST_SESSION_KEY, TEST_SESSION_IV);
        writer.enable_encryption(&TEST_SESSION_KEY, TEST_SESSION_IV);

        for _ in 0..4 {
            let _ = read_one_client_msg(&mut reader).await;
        }
        writer
            .write_all(&build_raw_solid_fbu(64, 64, [0x33, 0x77, 0xbb, 0xff]))
            .await
            .unwrap();
        writer.flush().await.unwrap();

        let _ = done_rx.await;
    });

    let mut cfg = ConnectionConfig::new("127.0.0.1", port, None, None);
    cfg.ask_for_permission = true;
    cfg.requester_name = Some("Alexander Guest".to_string());
    let (session, mut rx) = RfbSession::connect(cfg);

    let mut got_waiting_status = false;
    let mut got_connected = false;
    let mut got_frame = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !(got_connected && got_frame) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Status(s) if s.contains("Waiting for user on remote Mac") => {
                    got_waiting_status = true;
                }
                RfbEvent::Connected {
                    desktop_name,
                    apple_889,
                    encrypted,
                    ..
                } => {
                    assert_eq!(desktop_name, "Guest Mac");
                    assert!(apple_889);
                    assert!(encrypted);
                    got_connected = true;
                }
                RfbEvent::FrameUpdated => {
                    let delta = session.pull_delta();
                    assert_eq!(&delta.dirty_tiles[0].bgra[..4], &[0x33, 0x77, 0xbb, 0xff]);
                    got_frame = true;
                }
                RfbEvent::Error(e) => panic!("unexpected Ask-for-Permission error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_waiting_status && got_connected && got_frame);
    let _ = done_tx.send(());
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_observe_assist_cursor_roundtrip() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, _writer) = perform_server_handshake(stream, "alex", "secret123").await;

        let mut events: Vec<(bool, u16, u16)> = Vec::new();
        for _ in 0..24 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::ASSIST_CURSOR {
                assert_eq!(u16::from_be_bytes([body[1], body[2]]), 12);
                assert_eq!(u16::from_be_bytes([body[3], body[4]]), 1);
                let enabled = body[5] != 0;
                let x = u16::from_be_bytes([body[7], body[8]]);
                let y = u16::from_be_bytes([body[9], body[10]]);
                events.push((enabled, x, y));
                if events.len() == 2 {
                    break;
                }
            }
        }
        assert_eq!(events, vec![(true, 420, 280), (false, 420, 280)]);
        let _ = done_rx.await;
    });

    let mut cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("secret123".to_string()),
    );
    cfg.observe_only = true;
    let (session, mut rx) = RfbSession::connect(cfg);

    let mut got_connected = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !got_connected {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    supports_assist_cursor,
                    ..
                } => {
                    assert!(supports_assist_cursor);
                    got_connected = true;
                    session.send_assist_cursor(true, 420, 280, 0);
                    session.send_assist_cursor(false, 420, 280, 0);
                }
                RfbEvent::Error(e) => panic!("unexpected assist cursor error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_connected);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = done_tx.send(());
    server.await.unwrap();
    session.disconnect();
}

#[tokio::test]
async fn loopback_889_hid_report_and_media_keys_roundtrip() {
    use blick_rfb::{keysym_to_mac_keycode, mac_keycode, x11};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (mut reader, _writer) = perform_server_handshake(stream, "alex", "secret123").await;

        let mut saw_hid = false;
        for _ in 0..24 {
            let (kind, body) = read_one_client_msg(&mut reader).await;
            if kind == cli_msg::HID_REPORT {
                assert_eq!(u16::from_le_bytes([body[1], body[2]]), 20);
                assert_eq!(u16::from_le_bytes([body[3], body[4]]), 1);
                assert_eq!(u32::from_le_bytes([body[13], body[14], body[15], body[16]]), 2);
                assert_eq!(u16::from_le_bytes([body[17], body[18]]), 4);
                assert_eq!(&body[19..], &[0xaa, 0xbb, 0xcc, 0xdd]);
                saw_hid = true;
                break;
            }
        }
        assert!(saw_hid);
        let _ = done_rx.await;
    });

    assert_eq!(
        keysym_to_mac_keycode(x11::XF86_AUDIO_RAISE_VOLUME),
        Some(mac_keycode::VOLUME_UP)
    );
    assert_eq!(
        keysym_to_mac_keycode(x11::XF86_AUDIO_MUTE),
        Some(mac_keycode::MUTE)
    );

    let cfg = ConnectionConfig::new(
        "127.0.0.1",
        port,
        Some("alex".to_string()),
        Some("secret123".to_string()),
    );
    let (session, mut rx) = RfbSession::connect(cfg);
    // Early UI commands (mouse moves / clipboard sync) arriving before authentication finishes
    // must be drained safely and never abort the handshake.
    session.send_pointer(10, 20, 0);
    session.send_clipboard("early-sync".to_string());
    let mut got_connected = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !got_connected {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
            match ev {
                RfbEvent::Connected {
                    supports_hid_report,
                    ..
                } => {
                    assert!(supports_hid_report);
                    got_connected = true;
                    session.send_hid_report(2, vec![0xaa, 0xbb, 0xcc, 0xdd]);
                }
                RfbEvent::Error(e) => panic!("unexpected HIDReport error: {e}"),
                _ => {}
            }
        }
    }
    assert!(got_connected);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let _ = done_tx.send(());
    server.await.unwrap();
    session.disconnect();
}
