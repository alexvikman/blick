//! Async Tokio RFB 3.8 / 3.889 client session loop with Apple Remote Desktop (ARD) support.
//!
//! Splits TCP reading and writing into independent concurrent tasks so pointer/keyboard input
//! never stalls framebuffer decoding, coalesces bursts of mouse-move events, and negotiates
//! low-latency macOS `screensharingd` encodings (`CopyRect` + `Hextile` / fast `Zlib` on LAN).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use flate2::{Decompress, FlushDecompress};
use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::auth::{compute_ard_auth, compute_vnc_des_response};
use crate::decoder::{DecoderState, RectHeader, enc};
use crate::framebuffer::Framebuffer;
use crate::{ConnectionConfig, QualityProfile, RfbCommand, RfbError, RfbEvent, SessionStats};

const SEC_NONE: u8 = 1;
const SEC_VNC_AUTH: u8 = 2;
const SEC_APPLE_DH: u8 = 30;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);

/// Internal writer messages sent from both the UI command channel and the reader task.
enum WireOut {
    Command(RfbCommand),
    FbUpdateReq {
        incremental: bool,
        width: u16,
        height: u16,
    },
    EnableContinuous {
        enable: bool,
        width: u16,
        height: u16,
    },
    Shutdown,
}

/// Run the full RFB session lifecycle on a Tokio task.
pub async fn run_session(
    config: ConnectionConfig,
    fb: Arc<Mutex<Framebuffer>>,
    mut cmd_rx: mpsc::UnboundedReceiver<RfbCommand>,
    event_tx: mpsc::UnboundedSender<RfbEvent>,
) {
    if let Err(err) = run_session_inner(&config, &fb, &mut cmd_rx, &event_tx).await {
        warn!(host = %config.host, port = config.port, error = %err, "RFB session ended with error");
        let _ = event_tx.send(RfbEvent::Error(err.to_string()));
    } else {
        let _ = event_tx.send(RfbEvent::Disconnected);
    }
}

async fn run_session_inner(
    config: &ConnectionConfig,
    fb: &Arc<Mutex<Framebuffer>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RfbCommand>,
    event_tx: &mpsc::UnboundedSender<RfbEvent>,
) -> Result<(), RfbError> {
    let _ = event_tx.send(RfbEvent::Status(format!(
        "Connecting to {}:{}…",
        config.host, config.port
    )));

    let addr = format!("{}:{}", config.host, config.port);
    let stream = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| RfbError::Timeout(addr.clone()))?
        .map_err(RfbError::Io)?;
    let _ = stream.set_nodelay(true);

    let (read_half, write_half) = stream.into_split();
    let mut reader = BufReader::with_capacity(1024 * 1024, read_half);
    let mut writer = BufWriter::with_capacity(64 * 1024, write_half);

    // 1. ProtocolVersion handshake
    let mut banner = [0u8; 12];
    reader.read_exact(&mut banner).await?;
    let banner_str = String::from_utf8_lossy(&banner);
    if !banner_str.starts_with("RFB ") {
        return Err(RfbError::Protocol(format!(
            "unexpected server banner: {banner_str:?}"
        )));
    }
    let server_is_apple = banner_str.contains("003.889");
    debug!(banner = %banner_str.trim(), server_is_apple, "RFB server banner received");

    writer.write_all(b"RFB 003.008\n").await?;
    writer.flush().await?;

    // 2. Security negotiation
    let _ = event_tx.send(RfbEvent::Status("Authenticating…".to_string()));
    let num_types = reader.read_u8().await?;
    if num_types == 0 {
        let reason = read_rfb_string(&mut reader).await?;
        return Err(RfbError::AuthFailed(reason));
    }
    let mut offered = vec![0u8; num_types as usize];
    reader.read_exact(&mut offered).await?;
    debug!(?offered, "Server offered RFB security types");

    let has_user = config
        .username
        .as_deref()
        .is_some_and(|u| !u.trim().is_empty());
    let has_pass = config
        .password
        .as_deref()
        .is_some_and(|p| !p.is_empty());

    let chosen = if has_user && has_pass && offered.contains(&SEC_APPLE_DH) {
        SEC_APPLE_DH
    } else if has_pass && offered.contains(&SEC_VNC_AUTH) {
        SEC_VNC_AUTH
    } else if config.allow_no_auth && offered.contains(&SEC_NONE) {
        SEC_NONE
    } else if offered.contains(&SEC_APPLE_DH) {
        return Err(RfbError::AuthFailed(
            "This Mac requires a macOS username and password (ARD authentication).".to_string(),
        ));
    } else if offered.contains(&SEC_VNC_AUTH) {
        return Err(RfbError::AuthFailed(
            "This server requires a VNC password.".to_string(),
        ));
    } else {
        return Err(RfbError::AuthFailed(format!(
            "No mutually supported authentication method (server offered: {offered:?})"
        )));
    };

    writer.write_all(&[chosen]).await?;
    writer.flush().await?;

    match chosen {
        SEC_NONE => {}
        SEC_VNC_AUTH => {
            let mut challenge = [0u8; 16];
            reader.read_exact(&mut challenge).await?;
            let pass = config.password.as_deref().unwrap_or_default();
            let resp = compute_vnc_des_response(&challenge, pass);
            writer.write_all(&resp).await?;
            writer.flush().await?;
        }
        SEC_APPLE_DH => {
            let generator = reader.read_u16().await?;
            let key_len = reader.read_u16().await? as usize;
            if !(16..=1024).contains(&key_len) {
                return Err(RfbError::Protocol(format!(
                    "unexpected ARD DH key length {key_len}"
                )));
            }
            let mut prime = vec![0u8; key_len];
            let mut server_pub = vec![0u8; key_len];
            reader.read_exact(&mut prime).await?;
            reader.read_exact(&mut server_pub).await?;

            let user = config.username.as_deref().unwrap_or_default();
            let pass = config.password.as_deref().unwrap_or_default();
            let ard = compute_ard_auth(generator, &prime, &server_pub, user, pass)?;

            writer.write_all(&ard.encrypted_credentials).await?;
            writer.write_all(&ard.client_public_key).await?;
            writer.flush().await?;
        }
        _ => unreachable!(),
    }

    // SecurityResult
    let sec_result = reader.read_u32().await?;
    if sec_result != 0 {
        let reason = read_rfb_string(&mut reader)
            .await
            .unwrap_or_else(|_| "Authentication rejected by remote Mac".to_string());
        return Err(RfbError::AuthFailed(reason));
    }

    // 3. ClientInit & ServerInit
    writer.write_all(&[1u8]).await?; // shared = true
    writer.flush().await?;

    let fb_width = reader.read_u16().await? as u32;
    let fb_height = reader.read_u16().await? as u32;
    let mut server_pf = [0u8; 16];
    reader.read_exact(&mut server_pf).await?;
    let desktop_name = read_rfb_string(&mut reader).await?;

    {
        let mut guard = fb.lock();
        guard.resize(fb_width, fb_height);
    }

    info!(
        host = %config.host,
        desktop_name = %desktop_name,
        fb_width,
        fb_height,
        server_is_apple,
        "RFB session authenticated and initialized"
    );

    // 4. Negotiate 32-bit little-endian BGRX (zero channel-swizzle for GPUI) + low-latency encodings
    send_set_pixel_format_bgrx(&mut writer).await?;
    send_set_encodings(&mut writer, config.quality, server_is_apple).await?;
    send_fb_update_request(&mut writer, false, fb_width as u16, fb_height as u16).await?;
    writer.flush().await?;

    let _ = event_tx.send(RfbEvent::Connected {
        desktop_name,
        width: fb_width,
        height: fb_height,
        server_is_apple,
    });

    // 5. Split concurrent writer task + UI command pump + dedicated reader loop
    let (wire_tx, mut wire_rx) = mpsc::unbounded_channel::<WireOut>();
    let observe_flag = Arc::new(AtomicBool::new(config.observe_only));
    let cur_w_atomic = Arc::new(AtomicU32::new(fb_width));
    let cur_h_atomic = Arc::new(AtomicU32::new(fb_height));

    let obs_w = Arc::clone(&observe_flag);
    let w_atomic = Arc::clone(&cur_w_atomic);
    let h_atomic = Arc::clone(&cur_h_atomic);
    let mut current_quality = config.quality;

    let writer_handle = tokio::spawn(async move {
        while let Some(first) = wire_rx.recv().await {
            // Drain all immediately queued outgoing messages into a single TCP flush,
            // coalescing redundant pointer-move updates that share the same button mask!
            let mut batch = vec![first];
            while let Ok(next) = wire_rx.try_recv() {
                if let (
                    Some(WireOut::Command(RfbCommand::Pointer {
                        buttons: prev_btn, ..
                    })),
                    WireOut::Command(RfbCommand::Pointer { buttons: cur_btn, .. }),
                ) = (batch.last(), &next)
                    && prev_btn == cur_btn
                {
                    *batch.last_mut().unwrap() = next;
                    continue;
                }
                batch.push(next);
            }

            let mut disconnect = false;
            for item in batch {
                let res = match item {
                    WireOut::Shutdown => {
                        disconnect = true;
                        Ok(())
                    }
                    WireOut::FbUpdateReq {
                        incremental,
                        width,
                        height,
                    } => send_fb_update_request(&mut writer, incremental, width, height).await,
                    WireOut::EnableContinuous {
                        enable,
                        width,
                        height,
                    } => {
                        send_enable_continuous_updates(&mut writer, enable, width, height).await
                    }
                    WireOut::Command(cmd) => match cmd {
                        RfbCommand::Pointer { x, y, buttons } => {
                            if !obs_w.load(Ordering::Relaxed) {
                                let mut buf = [0u8; 6];
                                buf[0] = 5;
                                buf[1] = buttons;
                                buf[2..4].copy_from_slice(&x.to_be_bytes());
                                buf[4..6].copy_from_slice(&y.to_be_bytes());
                                writer.write_all(&buf).await.map_err(RfbError::Io)
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::Key { keysym, down } => {
                            if !obs_w.load(Ordering::Relaxed) {
                                let mut buf = [0u8; 8];
                                buf[0] = 4;
                                buf[1] = u8::from(down);
                                buf[4..8].copy_from_slice(&keysym.to_be_bytes());
                                writer.write_all(&buf).await.map_err(RfbError::Io)
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::Clipboard(text) => {
                            if !obs_w.load(Ordering::Relaxed) {
                                send_client_cut_text(&mut writer, &text).await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::RequestFullRefresh => {
                            let w = w_atomic.load(Ordering::Relaxed) as u16;
                            let h = h_atomic.load(Ordering::Relaxed) as u16;
                            send_fb_update_request(&mut writer, false, w, h).await
                        }
                        RfbCommand::SetQuality(q) => {
                            if q != current_quality {
                                current_quality = q;
                                if let Err(err) =
                                    send_set_encodings(&mut writer, current_quality, server_is_apple)
                                        .await
                                {
                                    Err(err)
                                } else {
                                    let w = w_atomic.load(Ordering::Relaxed) as u16;
                                    let h = h_atomic.load(Ordering::Relaxed) as u16;
                                    send_fb_update_request(&mut writer, true, w, h).await
                                }
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::SetObserveOnly(obs) => {
                            obs_w.store(obs, Ordering::Relaxed);
                            Ok(())
                        }
                        RfbCommand::Disconnect => {
                            disconnect = true;
                            Ok(())
                        }
                    },
                };
                if res.is_err() || disconnect {
                    let _ = writer.flush().await;
                    let _ = writer.shutdown().await;
                    return;
                }
            }
            if writer.flush().await.is_err() {
                return;
            }
        }
    });

    // Forward UI commands into the writer channel in parallel with reading.
    let wire_tx_ui = wire_tx.clone();
    let mut decoder = DecoderState::new();
    let mut continuous_updates = false;
    let mut cur_width = fb_width;
    let mut cur_height = fb_height;
    let mut last_screen_count = 0usize;

    let mut frames_in_window = 0u32;
    let mut rects_in_window = 0u32;
    let mut last_frame_ms = 0u32;
    let mut last_encoding_name: &'static str = "Init";
    let mut stats_tick = tokio::time::interval(Duration::from_secs(1));
    stats_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let read_res: Result<(), RfbError> = loop {
        tokio::select! {
            biased;
            maybe_cmd = cmd_rx.recv() => {
                match maybe_cmd {
                    Some(RfbCommand::Disconnect) | None => {
                        let _ = wire_tx_ui.send(WireOut::Shutdown);
                        break Ok(());
                    }
                    Some(cmd) => {
                        if wire_tx_ui.send(WireOut::Command(cmd)).is_err() {
                            break Ok(());
                        }
                    }
                }
            }
            msg_res = reader.read_u8() => {
                let msg_type = match msg_res {
                    Ok(t) => t,
                    Err(e) => break Err(RfbError::Io(e)),
                };
                match msg_type {
                    // FramebufferUpdate
                    0 => {
                        let frame_t0 = Instant::now();
                        let _pad = reader.read_u8().await?;
                        let num_rects = reader.read_u16().await?;
                        let mut resized = false;

                        for _ in 0..num_rects {
                            let x = reader.read_u16().await?;
                            let y = reader.read_u16().await?;
                            let w = reader.read_u16().await?;
                            let h = reader.read_u16().await?;
                            let encoding = reader.read_i32().await?;

                            if let Some(name) = encoding_label(encoding) {
                                last_encoding_name = name;
                            }

                            let stop = decoder
                                .decode_rect(&mut reader, fb, RectHeader { x, y, w, h, encoding })
                                .await?;
                            let (new_w, new_h, screens_snapshot) = {
                                let guard = fb.lock();
                                let sc = guard.screens();
                                let snap = if sc.len() != last_screen_count {
                                    Some(sc.to_vec())
                                } else {
                                    None
                                };
                                (guard.width(), guard.height(), snap)
                            };
                            if let Some(screens) = screens_snapshot {
                                last_screen_count = screens.len();
                                let _ = event_tx.send(RfbEvent::ScreensChanged(screens));
                            }
                            if new_w != cur_width || new_h != cur_height {
                                cur_width = new_w;
                                cur_height = new_h;
                                cur_w_atomic.store(cur_width, Ordering::Relaxed);
                                cur_h_atomic.store(cur_height, Ordering::Relaxed);
                                resized = true;
                            }
                            rects_in_window = rects_in_window.saturating_add(1);
                            if stop {
                                break;
                            }
                        }

                        last_frame_ms = frame_t0.elapsed().as_millis().min(9999) as u32;
                        frames_in_window = frames_in_window.saturating_add(1);

                        if resized {
                            let _ = event_tx.send(RfbEvent::DesktopResized {
                                width: cur_width,
                                height: cur_height,
                            });
                            if continuous_updates {
                                let _ = wire_tx.send(WireOut::EnableContinuous {
                                    enable: true,
                                    width: cur_width as u16,
                                    height: cur_height as u16,
                                });
                            }
                        }

                        // Immediately ask the remote Mac for the next incremental frame
                        // BEFORE waking the UI so network & GPU work overlap cleanly!
                        if !continuous_updates {
                            if observe_flag.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            }
                            let _ = wire_tx.send(WireOut::FbUpdateReq {
                                incremental: true,
                                width: cur_width as u16,
                                height: cur_height as u16,
                            });
                        }

                        let _ = event_tx.send(RfbEvent::FrameUpdated);
                    }
                    // SetColourMapEntries (skip)
                    1 => {
                        let _pad = reader.read_u8().await?;
                        let _first = reader.read_u16().await?;
                        let count = reader.read_u16().await? as usize;
                        let mut skip = vec![0u8; count * 6];
                        reader.read_exact(&mut skip).await?;
                    }
                    // Bell
                    2 => {
                        let _ = event_tx.send(RfbEvent::Bell);
                    }
                    // ServerCutText
                    3 => {
                        let mut pad = [0u8; 3];
                        reader.read_exact(&mut pad).await?;
                        let raw_len = reader.read_i32().await?;
                        if raw_len >= 0 {
                            let len = (raw_len as usize).min(4 * 1024 * 1024);
                            let mut bytes = vec![0u8; len];
                            reader.read_exact(&mut bytes).await?;
                            let text = decode_cut_text(&bytes);
                            let _ = event_tx.send(RfbEvent::ClipboardText(text));
                        } else {
                            let ext_len = raw_len.unsigned_abs() as usize;
                            if ext_len <= 4 * 1024 * 1024 {
                                let mut payload = vec![0u8; ext_len];
                                reader.read_exact(&mut payload).await?;
                                if let Some(text) = parse_extended_clipboard(&payload) {
                                    let _ = event_tx.send(RfbEvent::ClipboardText(text));
                                }
                            }
                        }
                    }
                    // EndOfContinuousUpdates
                    150 => {
                        if !continuous_updates && !observe_flag.load(Ordering::Relaxed) {
                            continuous_updates = true;
                            let _ = wire_tx.send(WireOut::EnableContinuous {
                                enable: true,
                                width: cur_width as u16,
                                height: cur_height as u16,
                            });
                        }
                    }
                    other => {
                        warn!(msg_type = other, "Ignoring unknown RFB server message type");
                        break Err(RfbError::Protocol(format!(
                            "unknown RFB server message type {other}"
                        )));
                    }
                }
            }
            _ = stats_tick.tick() => {
                let _ = event_tx.send(RfbEvent::Stats(SessionStats {
                    fps: frames_in_window,
                    rects_per_sec: rects_in_window,
                    frame_ms: last_frame_ms,
                    encoding: last_encoding_name,
                }));
                frames_in_window = 0;
                rects_in_window = 0;
            }
        }
    };

    let _ = wire_tx.send(WireOut::Shutdown);
    let _ = writer_handle.await;
    read_res
}

fn encoding_label(enc_id: i32) -> Option<&'static str> {
    match enc_id {
        enc::RAW => Some("Raw"),
        enc::COPY_RECT => Some("CopyRect"),
        enc::RRE => Some("RRE"),
        enc::HEXTILE => Some("Hextile"),
        enc::ZLIB => Some("Zlib"),
        enc::TIGHT => Some("Tight"),
        enc::ZRLE => Some("ZRLE"),
        _ => None,
    }
}

async fn read_rfb_string<R: AsyncReadExt + Unpin>(reader: &mut R) -> Result<String, RfbError> {
    let len = reader.read_u32().await? as usize;
    let clamped = len.min(64 * 1024);
    let mut buf = vec![0u8; clamped];
    reader.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn send_set_pixel_format_bgrx<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
) -> Result<(), RfbError> {
    let mut buf = [0u8; 20];
    buf[0] = 0;
    buf[4] = 32; // bits-per-pixel
    buf[5] = 24; // depth
    buf[6] = 0; // little-endian
    buf[7] = 1; // true-colour
    buf[8..10].copy_from_slice(&255u16.to_be_bytes());
    buf[10..12].copy_from_slice(&255u16.to_be_bytes());
    buf[12..14].copy_from_slice(&255u16.to_be_bytes());
    buf[14] = 16; // red-shift
    buf[15] = 8; // green-shift
    buf[16] = 0; // blue-shift
    writer.write_all(&buf).await?;
    Ok(())
}

async fn send_set_encodings<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    quality: QualityProfile,
    server_is_apple: bool,
) -> Result<(), RfbError> {
    // On macOS `screensharingd`, ZRLE uses slow single-threaded software zlib that frequently
    // bottlenecks to ~1-2 FPS on 1080p/Retina displays. Preferring `CopyRect` + `Hextile` +
    // fast `Zlib` (level 1) / `Raw` on LAN yields dramatically higher responsiveness.
    let encodings: Vec<i32> = match quality {
        QualityProfile::LanCrisp => vec![
            enc::COPY_RECT,
            enc::RAW,
            enc::HEXTILE,
            enc::ZLIB,
            enc::ZRLE,
            enc::COMPRESSION_LEVEL_BASE + 1,
            enc::RICH_CURSOR,
            enc::CURSOR_WITH_ALPHA,
            enc::DESKTOP_SIZE,
            enc::EXTENDED_DESKTOP_SIZE,
            enc::CONTINUOUS_UPDATES,
            enc::LAST_RECT,
            enc::EXTENDED_CLIPBOARD,
        ],
        QualityProfile::Auto => {
            if server_is_apple {
                vec![
                    enc::COPY_RECT,
                    enc::HEXTILE,
                    enc::ZLIB,
                    enc::RAW,
                    enc::ZRLE,
                    enc::COMPRESSION_LEVEL_BASE + 1,
                    enc::RICH_CURSOR,
                    enc::CURSOR_WITH_ALPHA,
                    enc::DESKTOP_SIZE,
                    enc::EXTENDED_DESKTOP_SIZE,
                    enc::CONTINUOUS_UPDATES,
                    enc::LAST_RECT,
                    enc::EXTENDED_CLIPBOARD,
                ]
            } else {
                vec![
                    enc::COPY_RECT,
                    enc::TIGHT,
                    enc::ZRLE,
                    enc::ZLIB,
                    enc::HEXTILE,
                    enc::RAW,
                    enc::JPEG_QUALITY_BASE + 7,
                    enc::COMPRESSION_LEVEL_BASE + 2,
                    enc::RICH_CURSOR,
                    enc::CURSOR_WITH_ALPHA,
                    enc::DESKTOP_SIZE,
                    enc::EXTENDED_DESKTOP_SIZE,
                    enc::CONTINUOUS_UPDATES,
                    enc::LAST_RECT,
                    enc::EXTENDED_CLIPBOARD,
                ]
            }
        }
        QualityProfile::VpnBalanced => vec![
            enc::COPY_RECT,
            enc::TIGHT,
            enc::ZLIB,
            enc::HEXTILE,
            enc::ZRLE,
            enc::RAW,
            enc::JPEG_QUALITY_BASE + 5,
            enc::COMPRESSION_LEVEL_BASE + 2,
            enc::RICH_CURSOR,
            enc::CURSOR_WITH_ALPHA,
            enc::DESKTOP_SIZE,
            enc::EXTENDED_DESKTOP_SIZE,
            enc::CONTINUOUS_UPDATES,
            enc::LAST_RECT,
            enc::EXTENDED_CLIPBOARD,
        ],
        QualityProfile::LowBandwidth => vec![
            enc::COPY_RECT,
            enc::TIGHT,
            enc::ZRLE,
            enc::ZLIB,
            enc::HEXTILE,
            enc::RAW,
            enc::JPEG_QUALITY_BASE + 2,
            enc::COMPRESSION_LEVEL_BASE + 6,
            enc::RICH_CURSOR,
            enc::DESKTOP_SIZE,
            enc::EXTENDED_DESKTOP_SIZE,
            enc::LAST_RECT,
        ],
    };

    let mut buf = Vec::with_capacity(4 + encodings.len() * 4);
    buf.push(2); // SetEncodings
    buf.push(0); // padding
    buf.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for code in encodings {
        buf.extend_from_slice(&code.to_be_bytes());
    }
    writer.write_all(&buf).await?;
    Ok(())
}

async fn send_fb_update_request<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    incremental: bool,
    width: u16,
    height: u16,
) -> Result<(), RfbError> {
    let mut buf = [0u8; 10];
    buf[0] = 3;
    buf[1] = u8::from(incremental);
    buf[2..4].copy_from_slice(&0u16.to_be_bytes());
    buf[4..6].copy_from_slice(&0u16.to_be_bytes());
    buf[6..8].copy_from_slice(&width.to_be_bytes());
    buf[8..10].copy_from_slice(&height.to_be_bytes());
    writer.write_all(&buf).await?;
    Ok(())
}

async fn send_enable_continuous_updates<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    enable: bool,
    width: u16,
    height: u16,
) -> Result<(), RfbError> {
    let mut buf = [0u8; 10];
    buf[0] = 150;
    buf[1] = u8::from(enable);
    buf[2..4].copy_from_slice(&0u16.to_be_bytes());
    buf[4..6].copy_from_slice(&0u16.to_be_bytes());
    buf[6..8].copy_from_slice(&width.to_be_bytes());
    buf[8..10].copy_from_slice(&height.to_be_bytes());
    writer.write_all(&buf).await?;
    Ok(())
}

async fn send_client_cut_text<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    text: &str,
) -> Result<(), RfbError> {
    let mut encoded = Vec::with_capacity(text.len());
    for ch in text.chars() {
        let cp = ch as u32;
        if cp <= 0xff {
            encoded.push(cp as u8);
        } else {
            encoded.push(b'?');
        }
    }
    let mut header = [0u8; 8];
    header[0] = 6;
    header[4..8].copy_from_slice(&(encoded.len() as u32).to_be_bytes());
    writer.write_all(&header).await?;
    writer.write_all(&encoded).await?;
    Ok(())
}

fn decode_cut_text(bytes: &[u8]) -> String {
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        utf8.to_string()
    } else {
        bytes.iter().map(|&b| b as char).collect()
    }
}

fn parse_extended_clipboard(payload: &[u8]) -> Option<String> {
    if payload.len() < 4 {
        return None;
    }
    let flags = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    const ACTION_PROVIDE: u32 = 1 << 28;
    const FORMAT_UTF8: u32 = 1 << 0;
    if (flags & ACTION_PROVIDE) == 0 || (flags & FORMAT_UTF8) == 0 {
        return None;
    }
    let compressed = &payload[4..];
    let mut stream = Decompress::new(true);
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut pos = 0usize;
    while pos < compressed.len() {
        let before_in = stream.total_in();
        let before_out = stream.total_out();
        if stream
            .decompress(&compressed[pos..], &mut buf, FlushDecompress::Sync)
            .is_err()
        {
            return None;
        }
        let consumed = (stream.total_in() - before_in) as usize;
        let produced = (stream.total_out() - before_out) as usize;
        pos += consumed;
        if produced > 0 {
            if out.len() + produced > 4 * 1024 * 1024 {
                return None;
            }
            out.extend_from_slice(&buf[..produced]);
        }
        if consumed == 0 && produced == 0 {
            break;
        }
    }
    if out.len() < 4 {
        return None;
    }
    let text_len = u32::from_be_bytes([out[0], out[1], out[2], out[3]]) as usize;
    let body = out.get(4..4 + text_len)?;
    let trimmed = body.strip_suffix(&[0]).unwrap_or(body);
    Some(String::from_utf8_lossy(trimmed).into_owned())
}
