//! Async Tokio RFB `003.889` (Apple Screen Sharing) & `003.008` client engine.
//!
//! Features:
//! - Full Apple `RFB 003.889` negotiation with AES-128-CBC + SHA-1 record-layer encryption (`0x44f`)
//! - `AutoFrameBufferUpdate` (`0x09`) continuous push mode (eliminates physical-display frame stalls)
//! - Apple `0x3f3` Adaptive Quality 8x8 DCT + rolling tile cache codec, `0x3ea` RGB555 zlib, and lossless `Zlib`
//! - Native `SetDisplay` (`0x0d`) multi-display switching and `0x17` smooth scroll events
//! - 16-bit RGB565 pixel format fallback on plain `RFB 003.008` links (`VpnBalanced` / `LowBandwidth`)
//! - Split reader/writer Tokio tasks with pointer-move coalescing so input never stalls behind frames

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use flate2::{Decompress, FlushDecompress};
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, BufReader, BufWriter};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use zeroize::{Zeroize, Zeroizing};

use crate::apple_media::{
    MediaOfferState, MediaReply, MediaStreamHandle, MediaStreamParams, start_media_stream,
};
use crate::apple_proto::{
    self, ClipboardContent, VIRTUAL_OPENING_MODE, VirtualDisplayMode, VirtualDisplaySpec, cli_msg,
    compute_virtual_display_mode, map_buttons_for_889, parse_extended_server_init,
    parse_pasteboard_content, srv_msg,
};
use crate::auth::{compute_ard_auth, compute_vnc_des_response};
use crate::decoder::{DecoderState, PixelFormatMode, RectHeader, RectOutcome, enc};
use crate::file_copy::{
    self, DownloadReceiver, FileTransferDirection, MAX_FILE_COPY_PAYLOAD, ServerFileCopyMsg,
    UPLOAD_CHUNK_SIZE,
};
use crate::framebuffer::Framebuffer;
use crate::profiler::SessionProfiler;
use crate::record::{SessionReader, SessionWriter, unwrap_rekey};
use crate::rsa_auth::{
    MAX_RSA_MESSAGE_BYTES, SEC_APPLE_ASK_CONTROL, SEC_APPLE_ASK_OBSERVE, SEC_APPLE_RSA_SRP,
    encode_rsa_key_request, encode_rsa_srp_packet, normalize_rsa_fingerprint, parse_rsa_key_reply,
    parse_rsa_srp_reply,
};
use crate::srp::{
    self, MAX_SRP_MESSAGE_BYTES, SEC_APPLE_SRP, compute_srp_client_response,
    encode_srp_step1_request, parse_srp_step1_challenge, parse_srp_step2_verify,
};
use crate::{ConnectionConfig, QualityProfile, RfbCommand, RfbError, RfbEvent, SessionStats};

const SEC_NONE: u8 = 1;
const SEC_VNC_AUTH: u8 = 2;
const SEC_APPLE_DH: u8 = 30;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
/// Upper bound for RFB banner + authentication + ServerInit + record rekey (non-ask mode).
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// Upper bound while waiting for a user to approve Ask-for-Permission (`31`/`32`).
const ASK_PERMISSION_TIMEOUT: Duration = Duration::from_secs(90);
/// Active `AutoFrameBufferUpdate` interval on `RFB 003.889`: `0` pushes every display capture immediately.
const APPLE_AUTO_INTERVAL_ACTIVE_US: u32 = 0;
/// Relaxed push interval in read-only Observe mode (~4 FPS).
const APPLE_AUTO_INTERVAL_OBSERVE_US: u32 = 250_000;

/// Internal writer messages sent from both the UI command channel and the reader task.
enum WireOut {
    Command(RfbCommand),
    FbUpdateReq {
        incremental: bool,
        width: u16,
        height: u16,
    },
    AppleAutoUpdate {
        interval_us: u32,
        width: u16,
        height: u16,
    },
    AppleSetDisplayConfig {
        displays: Vec<VirtualDisplaySpec>,
        dynamic: bool,
    },
    AppleAutoPasteboard(bool),
    ApplePasteboardFetch(u32),
    AppleMediaConfig(Vec<u8>),
    AppleFileCopy(Vec<u8>),
    SendEncodings {
        quality: QualityProfile,
        high_performance: bool,
    },
    EnableContinuous {
        enable: bool,
        width: u16,
        height: u16,
    },
    FenceReply {
        flags: u32,
        payload: Vec<u8>,
    },
    Shutdown,
}

fn build_vd_specs(mode: VirtualDisplayMode, count: u8, hdr: bool) -> Vec<VirtualDisplaySpec> {
    let n = usize::from(count.clamp(1, 2));
    (0..n).map(|_| VirtualDisplaySpec { mode, hdr }).collect()
}

/// Run the full RFB session lifecycle on a Tokio task.
pub async fn run_session(
    config: ConnectionConfig,
    fb: Arc<Mutex<Framebuffer>>,
    mut cmd_rx: mpsc::UnboundedReceiver<RfbCommand>,
    event_tx: mpsc::UnboundedSender<RfbEvent>,
    profiler: Arc<SessionProfiler>,
) {
    match run_session_inner(&config, &fb, &mut cmd_rx, &event_tx, &profiler).await {
        Err(RfbError::HostKeyMismatch {
            expected, actual, ..
        }) => {
            warn!(
                host = %config.host,
                port = config.port,
                expected = %expected,
                actual = %actual,
                "Aborted RFB session due to RSA host key mismatch"
            );
            profiler.error(format!(
                "RSA host key mismatch (expected {expected}, got {actual})"
            ));
            profiler.flush_summary();
            let _ = event_tx.send(RfbEvent::HostKeyMismatch { expected, actual });
        }
        Err(err) => {
            warn!(host = %config.host, port = config.port, error = %err, "RFB session ended with error");
            profiler.error(err.to_string());
            profiler.flush_summary();
            let _ = event_tx.send(RfbEvent::Error(err.to_string()));
        }
        Ok(()) => {
            profiler.milestone("disconnected", "clean shutdown");
            profiler.flush_summary();
            let _ = event_tx.send(RfbEvent::Disconnected);
        }
    }
}

/// Resolves only when the UI explicitly requests `Disconnect` or drops the command channel,
/// draining harmless early commands (pointer moves, clipboard sync, resizes) sent while the
/// TCP connect or authentication handshake is still in flight.
async fn wait_for_disconnect(cmd_rx: &mut mpsc::UnboundedReceiver<RfbCommand>) {
    loop {
        match cmd_rx.recv().await {
            None | Some(RfbCommand::Disconnect) => return,
            Some(_) => {}
        }
    }
}

async fn run_session_inner(
    config: &ConnectionConfig,
    fb: &Arc<Mutex<Framebuffer>>,
    cmd_rx: &mut mpsc::UnboundedReceiver<RfbCommand>,
    event_tx: &mpsc::UnboundedSender<RfbEvent>,
    profiler: &Arc<SessionProfiler>,
) -> Result<(), RfbError> {
    profiler.milestone("connect_start", format!("{}:{}", config.host, config.port));
    let _ = event_tx.send(RfbEvent::Status(format!(
        "Connecting to {}:{}…",
        config.host, config.port
    )));

    let addr = format!("{}:{}", config.host, config.port);
    let stream = tokio::select! {
        res = tokio::time::timeout(CONNECT_TIMEOUT, connect_happy_eyeballs(&addr)) => {
            res.map_err(|_| RfbError::Timeout(addr.clone()))?
                .map_err(RfbError::Io)?
        }
        _ = wait_for_disconnect(cmd_rx) => {
            return Ok(());
        }
    };
    let _ = stream.set_nodelay(true);
    let peer_addr = stream.peer_addr().ok();
    profiler.milestone(
        "tcp_connected",
        format!("{addr} -> {}", peer_addr.map(|a| a.to_string()).unwrap_or_default()),
    );

    let (read_half, write_half) = stream.into_split();
    let mut reader = SessionReader::new(BufReader::with_capacity(1024 * 1024, read_half));
    let mut writer = SessionWriter::new(BufWriter::with_capacity(64 * 1024, write_half));

    let hs_timeout = if config.ask_for_permission {
        ASK_PERMISSION_TIMEOUT
    } else {
        HANDSHAKE_TIMEOUT
    };
    let hs_fut = async {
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

        let has_user = config
            .username
            .as_deref()
            .is_some_and(|u| !u.trim().is_empty());
        let has_pass = config
            .password
            .as_deref()
            .is_some_and(|p| !p.is_empty());

        // Negotiate Apple RFB 003.889 whenever talking to a Mac with macOS credentials or
        // Ask-for-Permission guest access (`DHAskUser` 31/32).
        let mut apple_889 = server_is_apple && (config.ask_for_permission || (has_user && has_pass));
        debug!(
            banner = %banner_str.trim(),
            server_is_apple,
            apple_889,
            "RFB server banner received"
        );

        if apple_889 {
            writer.write_all(b"RFB 003.889\n").await?;
        } else {
            writer.write_all(b"RFB 003.008\n").await?;
        }
        writer.flush().await?;
        profiler.milestone(
            "banner_negotiated",
            format!("server={} apple_889={apple_889}", banner_str.trim()),
        );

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

        let has_pinned_rsa = config
            .expected_rsa_fingerprint
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        if has_pinned_rsa
            && !config.ask_for_permission
            && (!has_user || !has_pass || !offered.contains(&SEC_APPLE_RSA_SRP))
        {
            return Err(RfbError::AuthFailed(
                "This Mac has a pinned RSA host key, but the server did not offer RSA-SRP (Type 33). Refusing to downgrade authentication — reset the RSA pin in Edit Host if the server configuration changed."
                    .to_string(),
            ));
        }

        let chosen = if config.ask_for_permission {
            if config.observe_only && offered.contains(&SEC_APPLE_ASK_OBSERVE) {
                SEC_APPLE_ASK_OBSERVE
            } else if !config.observe_only && offered.contains(&SEC_APPLE_ASK_CONTROL) {
                SEC_APPLE_ASK_CONTROL
            } else if offered.contains(&SEC_APPLE_ASK_OBSERVE) {
                SEC_APPLE_ASK_OBSERVE
            } else if offered.contains(&SEC_APPLE_ASK_CONTROL) {
                SEC_APPLE_ASK_CONTROL
            } else {
                return Err(RfbError::AuthFailed(
                    "Remote Mac does not allow Ask-for-Permission guest access (enable 'Anyone may request permission to control screen' in macOS Screen Sharing settings)."
                        .to_string(),
                ));
            }
        } else if has_user && has_pass && offered.contains(&SEC_APPLE_RSA_SRP) {
            SEC_APPLE_RSA_SRP
        } else if has_user && has_pass && offered.contains(&SEC_APPLE_SRP) {
            SEC_APPLE_SRP
        } else if has_user && has_pass && offered.contains(&SEC_APPLE_DH) {
            SEC_APPLE_DH
        } else if has_pass && offered.contains(&SEC_VNC_AUTH) {
            SEC_VNC_AUTH
        } else if config.allow_no_auth && offered.contains(&SEC_NONE) {
            SEC_NONE
        } else if offered.contains(&SEC_APPLE_RSA_SRP)
            || offered.contains(&SEC_APPLE_SRP)
            || offered.contains(&SEC_APPLE_DH)
        {
            return Err(RfbError::AuthFailed(
                "This Mac requires a macOS username and password (or enable Ask for Permission)."
                    .to_string(),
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

        if !matches!(
            chosen,
            SEC_APPLE_RSA_SRP
                | SEC_APPLE_SRP
                | SEC_APPLE_DH
                | SEC_APPLE_ASK_OBSERVE
                | SEC_APPLE_ASK_CONTROL
        ) {
            apple_889 = false;
        }

        writer.write_all(&[chosen]).await?;
        writer.flush().await?;

        let mut ard_wrap_key: Option<Zeroizing<[u8; 16]>> = None;
        let mut host_rsa_fingerprint: Option<String> = None;
        let mut waiting_for_permission = false;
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
            SEC_APPLE_RSA_SRP => {
                let user = config.username.as_deref().unwrap_or_default();
                let pass = Zeroizing::new(config.password.as_deref().unwrap_or_default().to_string());

                // Step 0: fetch the remote Mac's RSA host public key.
                let key_req = encode_rsa_key_request();
                writer.write_all(&key_req).await?;
                writer.flush().await?;

                let key_reply_len = reader.read_u32().await? as usize;
                if !(7..=MAX_RSA_MESSAGE_BYTES).contains(&key_reply_len) {
                    return Err(RfbError::Protocol(format!(
                        "invalid RSA key reply length ({key_reply_len} bytes)"
                    )));
                }
                let mut key_reply_buf = vec![0u8; key_reply_len];
                reader.read_exact(&mut key_reply_buf).await?;
                let host_rsa_key = parse_rsa_key_reply(&key_reply_buf)?;
                let actual_fp = host_rsa_key.fingerprint_colon_hex();
                debug!(
                    rsa_bits = host_rsa_key.n.bits(),
                    fingerprint = %actual_fp,
                    "Received RFB 003.889 RSA host public key (Type 33)"
                );
                if let Some(ref expected_raw) = config.expected_rsa_fingerprint {
                    let expected = normalize_rsa_fingerprint(expected_raw);
                    if !expected.is_empty() && expected != actual_fp {
                        return Err(RfbError::HostKeyMismatch {
                            host: config.host.clone(),
                            expected,
                            actual: actual_fp,
                        });
                    }
                }
                host_rsa_fingerprint = Some(actual_fp);

                // Step 1: RSAES-PKCS1-v1_5 encrypt the SASL-SRP Step 1 request body (hiding username).
                let step1_framed = encode_srp_step1_request(user)?;
                let step1_body = &step1_framed[4..];
                let step1_ct = host_rsa_key.encrypt_pkcs1_v15(step1_body)?;
                let step1_pkt = encode_rsa_srp_packet(&step1_ct)?;
                writer.write_all(&step1_pkt).await?;
                writer.flush().await?;

                // Step 1 reply: read server SendLengthDataResponse containing SRP Step 1 challenge.
                let ch_reply_len = reader.read_u32().await? as usize;
                if !(6..=MAX_RSA_MESSAGE_BYTES).contains(&ch_reply_len) {
                    return Err(RfbError::Protocol(format!(
                        "invalid RSA-SRP challenge reply length ({ch_reply_len} bytes)"
                    )));
                }
                let mut ch_reply_buf = vec![0u8; ch_reply_len];
                reader.read_exact(&mut ch_reply_buf).await?;
                let ch_srp = parse_rsa_srp_reply(&ch_reply_buf)?;
                let challenge = parse_srp_step1_challenge(ch_srp)?;
                debug!(
                    prime_bits = challenge.n.bits(),
                    salt_len = challenge.salt.len(),
                    iterations = challenge.iterations,
                    options = %challenge.server_options,
                    "Received RFB 003.889 RSA-SRP Type 33 challenge"
                );

                // Offload PBKDF2-HMAC-SHA512 + 4096-bit SRP-6a math to a blocking thread.
                let (step2_framed, pending_verify) = tokio::task::spawn_blocking(move || {
                    compute_srp_client_response(&challenge, &pass)
                })
                .await
                .map_err(|e| RfbError::Crypto(format!("RSA-SRP worker task failed: {e}")))??;

                // Step 2: send plaintext SASL-SRP Step 2 body inside RSA1 opcode=2 packet.
                let step2_pkt = encode_rsa_srp_packet(&step2_framed[4..])?;
                writer.write_all(&step2_pkt).await?;
                writer.flush().await?;

                // Step 2 reply: read server SendLengthDataResponse containing SRP Step 2 verify.
                let v_reply_len = reader.read_u32().await? as usize;
                if v_reply_len == 1 {
                    return Err(RfbError::AuthFailed(
                        "Authentication rejected by remote Mac (check credentials and Screen Sharing / Remote Management permissions)".to_string(),
                    ));
                }
                if !(6..=MAX_RSA_MESSAGE_BYTES).contains(&v_reply_len) {
                    return Err(RfbError::Protocol(format!(
                        "invalid RSA-SRP verification reply length ({v_reply_len} bytes)"
                    )));
                }
                let mut v_reply_buf = vec![0u8; v_reply_len];
                reader.read_exact(&mut v_reply_buf).await?;
                let v_srp = parse_rsa_srp_reply(&v_reply_buf)?;
                if v_srp.is_empty() {
                    // Server sends an empty opcode=2 reply immediately before SecurityResult=1 on bad password.
                    let _ = reader.read_u32().await;
                    return Err(RfbError::AuthFailed(
                        "Authentication rejected by remote Mac (check credentials and Screen Sharing / Remote Management permissions)".to_string(),
                    ));
                }
                let server_verify = parse_srp_step2_verify(v_srp)?;
                let wrap_key = pending_verify.verify_server(&server_verify)?;
                debug!(
                    ttl = server_verify.ttl,
                    "RFB 003.889 RSA-SRP Type 33 mutual authentication verified"
                );
                ard_wrap_key = Some(wrap_key);
            }
            SEC_APPLE_SRP => {
                let user = config.username.as_deref().unwrap_or_default();
                let pass = Zeroizing::new(config.password.as_deref().unwrap_or_default().to_string());

                // Step 1: send client identity buffer (`"%s%s%s%o"`).
                let step1_req = encode_srp_step1_request(user)?;
                writer.write_all(&step1_req).await?;
                writer.flush().await?;

                // Step 1 reply: read server challenge (`"%c%m%m%o%m%q%s"`).
                let ch_len = reader.read_u32().await? as usize;
                if !(4..=MAX_SRP_MESSAGE_BYTES).contains(&ch_len) {
                    return Err(RfbError::Protocol(format!(
                        "invalid SRP challenge length ({ch_len} bytes)"
                    )));
                }
                let mut ch_buf = vec![0u8; ch_len];
                reader.read_exact(&mut ch_buf).await?;
                let challenge = parse_srp_step1_challenge(&ch_buf)?;
                debug!(
                    prime_bits = challenge.n.bits(),
                    salt_len = challenge.salt.len(),
                    iterations = challenge.iterations,
                    options = %challenge.server_options,
                    "Received RFB 003.889 SRP Type 36 challenge"
                );

                // Offload PBKDF2-HMAC-SHA512 + 4096-bit SRP-6a math to a blocking thread.
                let (step2_wire, pending_verify) = tokio::task::spawn_blocking(move || {
                    compute_srp_client_response(&challenge, &pass)
                })
                .await
                .map_err(|e| RfbError::Crypto(format!("SRP worker task failed: {e}")))??;

                // Step 2: send client public key A + proof M1 + options + cIV.
                writer.write_all(&step2_wire).await?;
                writer.flush().await?;

                // Step 2 reply: read server verification (`"%o%o%s%u"`) or reject on early SecurityResult.
                let verify_len = reader.read_u32().await? as usize;
                if verify_len == 1 {
                    // Server sent RFB SecurityResult = 1 (auth failed) directly without Step 2 reply.
                    return Err(RfbError::AuthFailed(
                        "Authentication rejected by remote Mac (check credentials and Screen Sharing / Remote Management permissions)".to_string(),
                    ));
                }
                if !(4..=MAX_SRP_MESSAGE_BYTES).contains(&verify_len) {
                    return Err(RfbError::Protocol(format!(
                        "invalid SRP verification length ({verify_len} bytes)"
                    )));
                }
                let mut verify_buf = vec![0u8; verify_len];
                reader.read_exact(&mut verify_buf).await?;
                let server_verify = parse_srp_step2_verify(&verify_buf)?;
                let wrap_key = pending_verify.verify_server(&server_verify)?;
                debug!(
                    ttl = server_verify.ttl,
                    "RFB 003.889 SRP Type 36 mutual authentication verified"
                );
                let _ = srp::SEC_APPLE_SRP;
                ard_wrap_key = Some(wrap_key);
            }
            SEC_APPLE_DH | SEC_APPLE_ASK_OBSERVE | SEC_APPLE_ASK_CONTROL => {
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

                let (user, pass) = if chosen == SEC_APPLE_DH {
                    (
                        config.username.as_deref().unwrap_or_default(),
                        config.password.as_deref().unwrap_or_default(),
                    )
                } else {
                    waiting_for_permission = true;
                    let requester = config
                        .requester_name
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| config.username.as_deref().filter(|s| !s.trim().is_empty()))
                        .unwrap_or("Blick");
                    (requester, "")
                };
                let ard = compute_ard_auth(generator, &prime, &server_pub, user, pass)?;

                writer.write_all(&ard.encrypted_credentials).await?;
                writer.write_all(&ard.client_public_key).await?;
                writer.flush().await?;
                ard_wrap_key = Some(ard.wrap_key);

                if waiting_for_permission {
                    let mode_label = if chosen == SEC_APPLE_ASK_OBSERVE {
                        "observe"
                    } else {
                        "control"
                    };
                    let _ = event_tx.send(RfbEvent::Status(format!(
                        "Waiting for user on remote Mac to accept {mode_label} request…"
                    )));
                }
            }
            _ => unreachable!(),
        }

        // SecurityResult
        let sec_result = reader.read_u32().await?;
        if sec_result != 0 {
            let reason = if waiting_for_permission {
                "Screen sharing permission request was declined or timed out on the remote Mac."
                    .to_string()
            } else if apple_889 {
                "Authentication rejected by remote Mac (check credentials and Screen Sharing / Remote Management permissions)".to_string()
            } else {
                read_rfb_string(&mut reader)
                    .await
                    .unwrap_or_else(|_| "Authentication rejected by remote Mac".to_string())
            };
            return Err(RfbError::AuthFailed(reason));
        }
        profiler.milestone("auth_ok", format!("security_type={chosen}"));

        // 3. ClientInit & ServerInit
        if apple_889 {
            writer.write_all(&[0x81u8]).await?; // shared + Apple extended ServerInit
        } else {
            writer.write_all(&[1u8]).await?; // shared = true
        }
        writer.flush().await?;

        let fb_width = reader.read_u16().await? as u32;
        let fb_height = reader.read_u16().await? as u32;
        let mut server_pf = [0u8; 16];
        reader.read_exact(&mut server_pf).await?;
        let name_len = reader.read_u32().await? as usize;
        if name_len > 64 * 1024 {
            return Err(RfbError::Protocol(format!(
                "ServerInit desktop name length too large ({name_len} bytes)"
            )));
        }
        let mut name_raw = vec![0u8; name_len];
        reader.read_exact(&mut name_raw).await?;

        let mut apple_supports_scroll = false;
        let mut apple_supports_display = false;
        let mut supports_virtual_display = false;
        let mut supports_file_copy = false;
        let mut supports_keyboard_sync = false;
        let mut supports_curtain = false;
        let mut supports_drag_drop = false;
        let mut supports_assist_cursor = false;
        let mut supports_hid_report = false;
        let mut encrypted = false;
        let mut v2_key_session_key: Option<Zeroizing<[u8; 16]>> = ard_wrap_key.clone();

        let desktop_name = if apple_889 {
            let ext = parse_extended_server_init(&name_raw);
            apple_supports_scroll = ext.supports_client_msg(cli_msg::INPUT_EVENT_2);
            apple_supports_display = ext.supports_client_msg(cli_msg::SET_DISPLAY);
            supports_virtual_display = ext.supports_client_msg(cli_msg::SET_DISPLAY_CONFIGURATION);
            supports_file_copy = ext.supports_client_msg(cli_msg::FILE_COPY);
            supports_keyboard_sync = ext.supports_client_msg(cli_msg::SET_KEYBOARD_INPUT_SOURCE);
            supports_curtain = ext.supports_client_msg(cli_msg::CHANGE_SESSION_VISIBILITY);
            supports_drag_drop = ext.supports_client_msg(cli_msg::DROP_EVENT);
            supports_assist_cursor = ext.supports_client_msg(cli_msg::ASSIST_CURSOR);
            supports_hid_report = ext.supports_client_msg(cli_msg::HID_REPORT);
            let supports_enc = ext.supports_client_msg(cli_msg::SET_ENCRYPTION);
            debug!(
                name = %ext.desktop_name,
                flags = format_args!("{:#x}", ext.flags),
                supports_enc,
                apple_supports_scroll,
                apple_supports_display,
                supports_virtual_display,
                supports_file_copy,
                supports_keyboard_sync,
                supports_curtain,
                supports_drag_drop,
                "Parsed Apple RFB 003.889 extended ServerInit"
            );

            // Cleartext prelude before record-layer encryption.
            writer.write_all(&apple_proto::viewer_info()).await?;
            writer
                .write_all(&apple_proto::set_mode(config.observe_only))
                .await?;
            writer.write_all(&apple_proto::auto_pasteboard(true)).await?;

            if supports_enc && let Some(ref wrap_key) = ard_wrap_key {
                let _ = event_tx.send(RfbEvent::Status(
                    "Negotiating encrypted record layer…".to_string(),
                ));
                writer.write_all(&apple_proto::set_encryption_start()).await?;
                writer
                    .write_all(&apple_proto::set_encryption_enable_inbound())
                    .await?;
                writer.flush().await?;

                // Wait for cleartext `0x44f` rekey rectangle (stepping over any MiscStatus `0x14`).
                let (mut key, mut iv) = read_initial_rekey(&mut reader, wrap_key).await?;
                reader.enable_encryption(&key, iv);
                writer.enable_encryption(&key, iv);
                v2_key_session_key = Some(Zeroizing::new(key));
                key.zeroize();
                iv.zeroize();
                encrypted = true;
                profiler.milestone("rekey_done", "AES-128-CBC+SHA1 record layer active");
                debug!("Apple RFB 003.889 AES-128-CBC + SHA-1 record layer active");
            } else {
                writer.flush().await?;
            }
            ext.desktop_name
        } else {
            String::from_utf8_lossy(&name_raw).into_owned()
        };

        Ok::<_, RfbError>((
            server_is_apple,
            apple_889,
            host_rsa_fingerprint,
            fb_width,
            fb_height,
            apple_supports_scroll,
            apple_supports_display,
            supports_virtual_display,
            supports_file_copy,
            supports_keyboard_sync,
            supports_curtain,
            supports_drag_drop,
            supports_assist_cursor,
            supports_hid_report,
            encrypted,
            v2_key_session_key,
            desktop_name,
        ))
    };

    let (
        server_is_apple,
        apple_889,
        host_rsa_fingerprint,
        fb_width,
        fb_height,
        apple_supports_scroll,
        apple_supports_display,
        supports_virtual_display,
        supports_file_copy,
        supports_keyboard_sync,
        supports_curtain,
        supports_drag_drop,
        supports_assist_cursor,
        supports_hid_report,
        encrypted,
        v2_key_session_key,
        desktop_name,
    ) = tokio::select! {
        res = tokio::time::timeout(hs_timeout, hs_fut) => {
            res.map_err(|_| RfbError::Timeout(format!("{addr} during authentication handshake")))??
        }
        _ = wait_for_disconnect(cmd_rx) => {
            return Ok(());
        }
    };

    {
        let mut guard = fb.lock();
        guard.resize(fb_width, fb_height);
    }

    // 4. Negotiate pixel format + encodings + single-step virtual display + update arming
    let use_virtual_display = apple_889 && config.virtual_display && supports_virtual_display;
    let initial_vd_mode = if use_virtual_display {
        Some(
            config
                .initial_viewport
                .map(|(w, h, s)| compute_virtual_display_mode(w, h, s))
                .unwrap_or(VIRTUAL_OPENING_MODE),
        )
    } else {
        None
    };
    let pixel_format = if !apple_889
        && matches!(
            config.quality,
            QualityProfile::VpnBalanced | QualityProfile::LowBandwidth
        ) {
        PixelFormatMode::Rgb565Le16
    } else {
        PixelFormatMode::Bgrx32
    };

    let mut vd_hdr = config.hdr;
    let mut vd_count = config.virtual_display_count.clamp(1, 2);
    // Create the virtual display(s) at the window's exact target size & Retina density.
    // Initial creation uses `dynamic = false` so subsequent `dynamic = true` resizes take effect.
    if let Some(mode) = initial_vd_mode {
        profiler.vd_resize_sent(
            mode.scaled.0,
            mode.scaled.1,
            mode.pixels.0,
            mode.pixels.1,
            false,
        );
        let specs = build_vd_specs(mode, vd_count, vd_hdr);
        writer
            .write_all(&apple_proto::set_display_configurations(&specs, false))
            .await?;
    }

    let mut hp_enabled = use_virtual_display && config.high_performance && peer_addr.is_some();
    let hp_fallback_flag = Arc::new(AtomicBool::new(false));
    let hp_frames_counter = Arc::new(AtomicU32::new(0));
    let mut media_handle: Option<MediaStreamHandle> = None;
    let mut active_media_codec = config.preferred_media_codec;
    let mut active_media_hdr = false;
    let mut active_media_streams: u8 = 1;

    send_set_pixel_format(&mut writer, pixel_format).await?;
    send_set_encodings(&mut writer, config.quality, server_is_apple, apple_889, hp_enabled).await?;

    if apple_889 {
        let interval = if config.observe_only {
            APPLE_AUTO_INTERVAL_OBSERVE_US
        } else {
            APPLE_AUTO_INTERVAL_ACTIVE_US
        };
        if let Some(mode) = initial_vd_mode {
            writer
                .write_all(&apple_proto::auto_framebuffer_update(
                    interval,
                    mode.pixels.0,
                    mode.pixels.1,
                ))
                .await?;
            send_fb_update_request(&mut writer, false, mode.pixels.0, mode.pixels.1).await?;
        } else {
            writer
                .write_all(&apple_proto::auto_framebuffer_update(
                    interval,
                    fb_width as u16,
                    fb_height as u16,
                ))
                .await?;
            send_fb_update_request(&mut writer, false, fb_width as u16, fb_height as u16).await?;
        }
    } else {
        send_fb_update_request(&mut writer, false, fb_width as u16, fb_height as u16).await?;
    }
    writer.flush().await?;

    info!(
        host = %config.host,
        desktop_name = %desktop_name,
        fb_width,
        fb_height,
        server_is_apple,
        apple_889,
        encrypted,
        use_virtual_display,
        ?pixel_format,
        "RFB session authenticated and initialized"
    );

    let _ = event_tx.send(RfbEvent::Connected {
        desktop_name,
        width: fb_width,
        height: fb_height,
        server_is_apple,
        apple_889,
        encrypted,
        supports_virtual_display,
        supports_file_copy,
        supports_keyboard_sync,
        supports_curtain,
        supports_drag_drop,
        supports_assist_cursor,
        supports_hid_report,
        host_rsa_fingerprint,
    });

    // 5. Split concurrent writer task + dedicated reader loop
    let (wire_tx, mut wire_rx) = mpsc::unbounded_channel::<WireOut>();
    let observe_flag = Arc::new(AtomicBool::new(config.observe_only));
    let cur_w_atomic = Arc::new(AtomicU32::new(fb_width));
    let cur_h_atomic = Arc::new(AtomicU32::new(fb_height));

    let obs_w = Arc::clone(&observe_flag);
    let w_atomic = Arc::clone(&cur_w_atomic);
    let h_atomic = Arc::clone(&cur_h_atomic);
    let mut current_quality = config.quality;
    let mut writer_hp = hp_enabled;

    let writer_handle = tokio::spawn(async move {
        let mut last_buttons: u8 = 0;
        let mut curtain_engaged = false;
        while let Some(first) = wire_rx.recv().await {
            // Coalesce bursty pointer moves & consecutive smooth scroll deltas into one record flush.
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
                if let (
                    Some(WireOut::Command(RfbCommand::Scroll {
                        dx_points: pdx,
                        dy_points: pdy,
                        continuous: pc,
                        scroll_phase: psp,
                        momentum_phase: pmp,
                        ..
                    })),
                    WireOut::Command(RfbCommand::Scroll {
                        dx_points: cdx,
                        dy_points: cdy,
                        x,
                        y,
                        continuous: cc,
                        scroll_phase: csp,
                        momentum_phase: cmp,
                    }),
                ) = (batch.last(), &next)
                    && pc == cc
                    && psp == csp
                    && pmp == cmp
                    && !matches!(
                        *csp,
                        apple_proto::scroll_phase::BEGAN
                            | apple_proto::scroll_phase::ENDED
                            | apple_proto::scroll_phase::CANCELLED
                    )
                {
                    *batch.last_mut().unwrap() = WireOut::Command(RfbCommand::Scroll {
                        dx_points: pdx.saturating_add(*cdx),
                        dy_points: pdy.saturating_add(*cdy),
                        x: *x,
                        y: *y,
                        continuous: *cc,
                        scroll_phase: *csp,
                        momentum_phase: *cmp,
                    });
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
                    WireOut::AppleAutoUpdate {
                        interval_us,
                        width,
                        height,
                    } => {
                        writer
                            .write_all(&apple_proto::auto_framebuffer_update(
                                interval_us,
                                width,
                                height,
                            ))
                            .await
                    }
                    WireOut::AppleSetDisplayConfig { displays, dynamic } => {
                        let msg = apple_proto::set_display_configurations(&displays, dynamic);
                        writer.write_all(&msg).await
                    }
                    WireOut::AppleAutoPasteboard(enabled) => {
                        writer
                            .write_all(&apple_proto::auto_pasteboard(enabled))
                            .await
                    }
                    WireOut::ApplePasteboardFetch(req_id) => {
                        writer
                            .write_all(&apple_proto::pasteboard_fetch(req_id))
                            .await
                    }
                    WireOut::AppleMediaConfig(msg) => writer.write_all(&msg).await,
                    WireOut::AppleFileCopy(msg) => writer.write_all(&msg).await,
                    WireOut::SendEncodings {
                        quality,
                        high_performance,
                    } => {
                        current_quality = quality;
                        writer_hp = high_performance;
                        send_set_encodings(
                            &mut writer,
                            current_quality,
                            server_is_apple,
                            apple_889,
                            writer_hp,
                        )
                        .await
                    }
                    WireOut::EnableContinuous {
                        enable,
                        width,
                        height,
                    } => {
                        send_enable_continuous_updates(&mut writer, enable, width, height).await
                    }
                    WireOut::FenceReply { flags, payload } => {
                        send_fence_reply(&mut writer, flags, &payload).await
                    }
                    WireOut::Command(cmd) => match cmd {
                        RfbCommand::Pointer { x, y, buttons } => {
                            last_buttons = buttons;
                            if !obs_w.load(Ordering::Relaxed) {
                                let wire_buttons = if apple_889 {
                                    map_buttons_for_889(buttons)
                                } else {
                                    buttons
                                };
                                let mut buf = [0u8; 6];
                                buf[0] = 5;
                                buf[1] = wire_buttons;
                                buf[2..4].copy_from_slice(&x.to_be_bytes());
                                buf[4..6].copy_from_slice(&y.to_be_bytes());
                                writer.write_all(&buf).await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::Scroll {
                            dx_points,
                            dy_points,
                            x,
                            y,
                            continuous,
                            scroll_phase,
                            momentum_phase,
                        } => {
                            let has_phase = scroll_phase != 0 || momentum_phase != 0;
                            if obs_w.load(Ordering::Relaxed)
                                || (dx_points == 0 && dy_points == 0 && !has_phase)
                            {
                                Ok(())
                            } else if apple_889 && apple_supports_scroll {
                                let msg = apple_proto::scroll_wheel_event_with_phase(
                                    dx_points,
                                    dy_points,
                                    x,
                                    y,
                                    continuous,
                                    scroll_phase,
                                    momentum_phase,
                                    0,
                                );
                                writer.write_all(&msg).await
                            } else if dx_points != 0 || dy_points != 0 {
                                send_legacy_wheel_pulses(
                                    &mut writer,
                                    dx_points,
                                    dy_points,
                                    x,
                                    y,
                                    if apple_889 {
                                        map_buttons_for_889(last_buttons)
                                    } else {
                                        last_buttons
                                    },
                                )
                                .await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::Pinch {
                            magnification,
                            x,
                            y,
                            phase,
                        } => {
                            if !obs_w.load(Ordering::Relaxed) && apple_889 && apple_supports_scroll {
                                let msg = apple_proto::pinch_gesture_event(
                                    magnification,
                                    x,
                                    y,
                                    phase,
                                );
                                writer.write_all(&msg).await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::Key {
                            keysym,
                            down,
                            mac_keycode,
                        } => {
                            if !obs_w.load(Ordering::Relaxed) {
                                if apple_889
                                    && apple_supports_scroll
                                    && let Some(ref key_bytes) = v2_key_session_key
                                    && let Some(kc) = mac_keycode
                                {
                                    let msg = apple_proto::v2_key_event(
                                        key_bytes, keysym, kc, 0, down,
                                    );
                                    writer.write_all(&msg).await
                                } else {
                                    let mut buf = [0u8; 8];
                                    buf[0] = 4;
                                    buf[1] = u8::from(down);
                                    buf[4..8].copy_from_slice(&keysym.to_be_bytes());
                                    writer.write_all(&buf).await
                                }
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::SetKeyboardInputSource(source_id) => {
                            if !obs_w.load(Ordering::Relaxed)
                                && apple_889
                                && supports_keyboard_sync
                            {
                                match apple_proto::set_keyboard_input_source(&source_id) {
                                    Ok(msg) => writer.write_all(&msg).await,
                                    Err(err) => {
                                        warn!(%err, "Skipping invalid SetKeyboardInputSource");
                                        Ok(())
                                    }
                                }
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::SetCurtainMode { enabled, message } => {
                            if !obs_w.load(Ordering::Relaxed) && apple_889 && supports_curtain {
                                match apple_proto::change_session_visibility(
                                    enabled,
                                    message.as_deref(),
                                ) {
                                    Ok(msg) => {
                                        let r = writer.write_all(&msg).await;
                                        if r.is_ok() {
                                            curtain_engaged = enabled;
                                        }
                                        r
                                    }
                                    Err(err) => {
                                        warn!(%err, "Skipping invalid SetCurtainMode");
                                        Ok(())
                                    }
                                }
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::Clipboard(text) => {
                            if !obs_w.load(Ordering::Relaxed) {
                                if apple_889 {
                                    match apple_proto::build_pasteboard_text(0, &text) {
                                        Ok(msg) => writer.write_all(&msg).await,
                                        Err(_) => Ok(()),
                                    }
                                } else {
                                    send_client_cut_text(&mut writer, &text).await
                                }
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::ClipboardImagePng(png) => {
                            if !obs_w.load(Ordering::Relaxed) && apple_889 {
                                match apple_proto::build_pasteboard_content(
                                    0,
                                    &ClipboardContent::ImagePng(png),
                                ) {
                                    Ok(msg) => writer.write_all(&msg).await,
                                    Err(err) => {
                                        warn!(%err, "Skipping outbound clipboard image");
                                        Ok(())
                                    }
                                }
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
                                if let Err(err) = send_set_encodings(
                                    &mut writer,
                                    current_quality,
                                    server_is_apple,
                                    apple_889,
                                    writer_hp,
                                )
                                .await
                                {
                                    Err(err)
                                } else {
                                    let w = w_atomic.load(Ordering::Relaxed) as u16;
                                    let h = h_atomic.load(Ordering::Relaxed) as u16;
                                    send_fb_update_request(&mut writer, false, w, h).await
                                }
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::SetObserveOnly(obs) => {
                            obs_w.store(obs, Ordering::Relaxed);
                            if apple_889 {
                                let _ = writer.write_all(&apple_proto::set_mode(obs)).await;
                                let w = w_atomic.load(Ordering::Relaxed) as u16;
                                let h = h_atomic.load(Ordering::Relaxed) as u16;
                                let interval = if obs {
                                    APPLE_AUTO_INTERVAL_OBSERVE_US
                                } else {
                                    APPLE_AUTO_INTERVAL_ACTIVE_US
                                };
                                writer
                                    .write_all(&apple_proto::auto_framebuffer_update(
                                        interval, w, h,
                                    ))
                                    .await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::SelectDisplay(display_id) => {
                            if apple_889 && apple_supports_display {
                                writer.write_all(&apple_proto::set_display(display_id)).await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::StartRemoteDrag { drag_id, file_urls } => {
                            if !obs_w.load(Ordering::Relaxed) && apple_889 && supports_drag_drop {
                                match apple_proto::build_drop_event_file_urls(drag_id, &file_urls) {
                                    Ok(msg) => writer.write_all(&msg).await,
                                    Err(err) => {
                                        warn!(%err, "Skipping outbound remote drag start");
                                        Ok(())
                                    }
                                }
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::CancelRemoteDrag(drag_id) => {
                            if !obs_w.load(Ordering::Relaxed) && apple_889 && supports_drag_drop {
                                writer
                                    .write_all(&apple_proto::build_drop_event_cancel(drag_id))
                                    .await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::QueryRemoteDrag(drag_id) => {
                            if !obs_w.load(Ordering::Relaxed) && apple_889 {
                                writer
                                    .write_all(&apple_proto::build_drag_event(drag_id))
                                    .await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::AssistCursor {
                            enabled,
                            x,
                            y,
                            flags,
                        } => {
                            if apple_889 && supports_assist_cursor {
                                writer
                                    .write_all(&apple_proto::assist_cursor(enabled, x, y, flags))
                                    .await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::HidReport { display_id, report } => {
                            if !obs_w.load(Ordering::Relaxed)
                                && apple_889
                                && supports_hid_report
                                && let Ok(pkt) = apple_proto::build_hid_report(display_id, &report)
                            {
                                writer.write_all(&pkt).await
                            } else {
                                Ok(())
                            }
                        }
                        RfbCommand::ResizeVirtualDisplay { .. }
                        | RfbCommand::SetHighPerformance(_)
                        | RfbCommand::SetHdr(_)
                        | RfbCommand::SetVirtualDisplayCount(_)
                        | RfbCommand::UploadPath { .. }
                        | RfbCommand::DownloadPath { .. }
                        | RfbCommand::CancelFileTransfer(_) => Ok(()),
                        RfbCommand::Disconnect => {
                            disconnect = true;
                            Ok(())
                        }
                    },
                };
                if res.is_err() || disconnect {
                    if disconnect
                        && curtain_engaged
                        && apple_889
                        && supports_curtain
                        && let Ok(unhide) = apple_proto::change_session_visibility(false, None)
                    {
                        let _ = writer.write_all(&unhide).await;
                        let _ = writer.flush().await;
                    }
                    let _ = writer.shutdown().await;
                    return;
                }
            }
            if writer.flush().await.is_err() {
                return;
            }
        }
    });

    let wire_tx_ui = wire_tx.clone();
    let mut decoder = DecoderState::new(pixel_format);
    let mut continuous_updates = false;
    let mut cur_width = fb_width;
    let mut cur_height = fb_height;
    let mut last_screens: Vec<crate::RemoteScreen> = Vec::new();

    // Virtual Display (0x1d) state machine: at most 1 configuration in flight, safe 1x1 pre-arming.
    let mut vd_opening_pending = false;
    let mut vd_resize_in_flight: Option<Instant> = if initial_vd_mode.is_some() {
        Some(Instant::now())
    } else {
        None
    };
    let mut vd_active_mode: Option<VirtualDisplayMode> = initial_vd_mode;
    let mut vd_queued_mode: Option<VirtualDisplayMode> = None;
    let mut pasteboard_req_seq = 0u32;
    let mut reader_quality = config.quality;
    let mut upload_cancels: HashMap<u32, Arc<AtomicBool>> = HashMap::new();
    let mut upload_meta: HashMap<u32, (String, u64)> = HashMap::new();
    let mut active_downloads: HashMap<u32, (DownloadReceiver, Instant)> = HashMap::new();

    let mut frames_in_window = 0u32;
    let mut rects_in_window = 0u32;
    let mut last_frame_ms = 0u32;
    let mut last_encoding_name: &'static str = if apple_889 { "ARD 889" } else { "Init" };
    let mut reported_encoding_name: &'static str = last_encoding_name;
    let mut fbu_seq = 0u64;
    let mut last_fbu_at: Option<Instant> = None;
    let mut saw_first_layout = false;
    let mut saw_first_pixels = false;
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
                    Some(RfbCommand::ResizeVirtualDisplay {
                        width_points,
                        height_points,
                        scale_factor,
                    }) => {
                        if use_virtual_display {
                            let target = compute_virtual_display_mode(
                                width_points,
                                height_points,
                                scale_factor,
                            );
                            if vd_active_mode != Some(target) {
                                let busy = vd_opening_pending
                                    || vd_resize_in_flight
                                        .is_some_and(|t| t.elapsed() < Duration::from_secs(5));
                                if busy {
                                    vd_queued_mode = Some(target);
                                } else {
                                    vd_queued_mode = None;
                                    vd_active_mode = Some(target);
                                    vd_resize_in_flight = Some(Instant::now());
                                    let interval = if observe_flag.load(Ordering::Relaxed) {
                                        APPLE_AUTO_INTERVAL_OBSERVE_US
                                    } else {
                                        APPLE_AUTO_INTERVAL_ACTIVE_US
                                    };
                                    // Safe 1x1 pre-arm before shrink/resize so ScreensharingAgent never crashes.
                                    profiler.vd_resize_sent(
                                        target.scaled.0,
                                        target.scaled.1,
                                        target.pixels.0,
                                        target.pixels.1,
                                        true,
                                    );
                                    let _ = wire_tx_ui.send(WireOut::AppleAutoUpdate {
                                        interval_us: interval,
                                        width: 1,
                                        height: 1,
                                    });
                                    if let Some(h) = media_handle.take() {
                                        h.stop().await;
                                    }
                                    let _ = wire_tx_ui.send(WireOut::AppleSetDisplayConfig {
                                        displays: build_vd_specs(target, vd_count, vd_hdr),
                                        dynamic: true,
                                    });
                                }
                            }
                        }
                    }
                    Some(RfbCommand::SetHdr(enable)) => {
                        if use_virtual_display && vd_hdr != enable {
                            vd_hdr = enable;
                            let target = vd_active_mode.unwrap_or(VIRTUAL_OPENING_MODE);
                            vd_resize_in_flight = Some(Instant::now());
                            let interval = if observe_flag.load(Ordering::Relaxed) {
                                APPLE_AUTO_INTERVAL_OBSERVE_US
                            } else {
                                APPLE_AUTO_INTERVAL_ACTIVE_US
                            };
                            let _ = wire_tx_ui.send(WireOut::AppleAutoUpdate {
                                interval_us: interval,
                                width: 1,
                                height: 1,
                            });
                            if let Some(h) = media_handle.take() {
                                h.stop().await;
                            }
                            let _ = wire_tx_ui.send(WireOut::AppleSetDisplayConfig {
                                displays: build_vd_specs(target, vd_count, vd_hdr),
                                dynamic: true,
                            });
                        }
                    }
                    Some(RfbCommand::SetVirtualDisplayCount(count)) => {
                        let next_count = count.clamp(1, 2);
                        if use_virtual_display && vd_count != next_count {
                            vd_count = next_count;
                            let target = vd_active_mode.unwrap_or(VIRTUAL_OPENING_MODE);
                            vd_resize_in_flight = Some(Instant::now());
                            let interval = if observe_flag.load(Ordering::Relaxed) {
                                APPLE_AUTO_INTERVAL_OBSERVE_US
                            } else {
                                APPLE_AUTO_INTERVAL_ACTIVE_US
                            };
                            let _ = wire_tx_ui.send(WireOut::AppleAutoUpdate {
                                interval_us: interval,
                                width: 1,
                                height: 1,
                            });
                            if let Some(h) = media_handle.take() {
                                h.stop().await;
                            }
                            let _ = wire_tx_ui.send(WireOut::AppleSetDisplayConfig {
                                displays: build_vd_specs(target, vd_count, vd_hdr),
                                dynamic: false,
                            });
                        }
                    }
                    Some(RfbCommand::SetHighPerformance(enable)) => {
                        if use_virtual_display && peer_addr.is_some() {
                            if enable && !hp_enabled {
                                hp_enabled = true;
                                hp_fallback_flag.store(false, Ordering::Release);
                                if let Some(h) = media_handle.take() {
                                    h.stop().await;
                                }
                                let _ = wire_tx_ui.send(WireOut::SendEncodings {
                                    quality: reader_quality,
                                    high_performance: true,
                                });
                                let interval = if observe_flag.load(Ordering::Relaxed) {
                                    APPLE_AUTO_INTERVAL_OBSERVE_US
                                } else {
                                    APPLE_AUTO_INTERVAL_ACTIVE_US
                                };
                                let _ = wire_tx_ui.send(WireOut::AppleAutoUpdate {
                                    interval_us: interval,
                                    width: cur_width as u16,
                                    height: cur_height as u16,
                                });
                            } else if !enable && hp_enabled {
                                hp_enabled = false;
                                hp_fallback_flag.store(false, Ordering::Release);
                                if let Some(h) = media_handle.take() {
                                    h.stop().await;
                                }
                                let _ = wire_tx_ui.send(WireOut::SendEncodings {
                                    quality: reader_quality,
                                    high_performance: false,
                                });
                                let interval = if observe_flag.load(Ordering::Relaxed) {
                                    APPLE_AUTO_INTERVAL_OBSERVE_US
                                } else {
                                    APPLE_AUTO_INTERVAL_ACTIVE_US
                                };
                                let _ = wire_tx_ui.send(WireOut::AppleAutoUpdate {
                                    interval_us: interval,
                                    width: cur_width as u16,
                                    height: cur_height as u16,
                                });
                                let _ = wire_tx_ui.send(WireOut::FbUpdateReq {
                                    incremental: false,
                                    width: cur_width as u16,
                                    height: cur_height as u16,
                                });
                            }
                        }
                    }
                    Some(RfbCommand::SetQuality(q)) => {
                        reader_quality = q;
                        if wire_tx_ui.send(WireOut::Command(RfbCommand::SetQuality(q))).is_err() {
                            break Ok(());
                        }
                    }
                    Some(RfbCommand::UploadPath {
                        transfer_id,
                        local_path,
                        remote_dest_dir,
                    }) => {
                        let display_name = local_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("file")
                            .to_string();
                        if !apple_889 || !supports_file_copy {
                            let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                transfer_id,
                                direction: FileTransferDirection::Upload,
                                final_name: display_name,
                                local_path: None,
                                error: Some(
                                    "Remote host does not advertise RFB 003.889 File Copy".to_string(),
                                ),
                            });
                        } else if observe_flag.load(Ordering::Relaxed) {
                            let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                transfer_id,
                                direction: FileTransferDirection::Upload,
                                final_name: display_name,
                                local_path: None,
                                error: Some(
                                    "Cannot upload files while in Observe-only mode".to_string(),
                                ),
                            });
                        } else {
                            let cancel = Arc::new(AtomicBool::new(false));
                            upload_cancels.insert(transfer_id, Arc::clone(&cancel));
                            upload_meta.insert(transfer_id, (display_name.clone(), 0));
                            let wtx = wire_tx_ui.clone();
                            let etx = event_tx.clone();
                            tokio::spawn(async move {
                                run_rfb_upload_task(
                                    transfer_id,
                                    local_path,
                                    remote_dest_dir,
                                    display_name,
                                    cancel,
                                    wtx,
                                    etx,
                                )
                                .await;
                            });
                        }
                    }
                    Some(RfbCommand::DownloadPath {
                        transfer_id,
                        remote_path,
                        local_dest_dir,
                    }) => {
                        let fallback_name = remote_path
                            .trim_end_matches('/')
                            .rsplit('/')
                            .next()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("download")
                            .to_string();
                        if !apple_889 || !supports_file_copy {
                            let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                transfer_id,
                                direction: FileTransferDirection::Download,
                                final_name: fallback_name,
                                local_path: None,
                                error: Some(
                                    "Remote host does not advertise RFB 003.889 File Copy".to_string(),
                                ),
                            });
                        } else {
                            match file_copy::build_start_send(transfer_id, &remote_path) {
                                Ok(msg) => {
                                    active_downloads.insert(
                                        transfer_id,
                                        (
                                            DownloadReceiver::new(
                                                transfer_id,
                                                local_dest_dir,
                                                fallback_name,
                                            ),
                                            Instant::now(),
                                        ),
                                    );
                                    let _ = wire_tx_ui.send(WireOut::AppleFileCopy(msg));
                                }
                                Err(err) => {
                                    let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                        transfer_id,
                                        direction: FileTransferDirection::Download,
                                        final_name: fallback_name,
                                        local_path: None,
                                        error: Some(err.to_string()),
                                    });
                                }
                            }
                        }
                    }
                    Some(RfbCommand::CancelFileTransfer(transfer_id)) => {
                        if let Some(cancel) = upload_cancels.remove(&transfer_id) {
                            cancel.store(true, Ordering::Relaxed);
                            upload_meta.remove(&transfer_id);
                        }
                        if let Some((rx, _)) = active_downloads.remove(&transfer_id) {
                            let _ = wire_tx_ui.send(WireOut::AppleFileCopy(
                                file_copy::build_control(transfer_id, file_copy::cmd::STOP),
                            ));
                            let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                transfer_id,
                                direction: FileTransferDirection::Download,
                                final_name: rx.root_name,
                                local_path: None,
                                error: Some("Transfer cancelled".to_string()),
                            });
                        }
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
                        let mut apple_layout_info: Option<(bool, f32)> = None;
                        let mut drew_pixels = false;
                        let mut fbu_wire_bytes = 0u64;
                        let mut fbu_pixels = 0u64;
                        let mut fbu_read_us = 0u64;
                        let mut fbu_decode_us = 0u64;
                        let mut fbu_blit_us = 0u64;
                        let mut fbu_detail: &'static str = "";

                        for _ in 0..num_rects {
                            let x = reader.read_u16().await?;
                            let y = reader.read_u16().await?;
                            let w = reader.read_u16().await?;
                            let h = reader.read_u16().await?;
                            let encoding = reader.read_i32().await?;

                            let outcome = decoder
                                .decode_rect(&mut reader, fb, RectHeader { x, y, w, h, encoding })
                                .await?;
                            fbu_wire_bytes =
                                fbu_wire_bytes.saturating_add(decoder.last_wire_bytes());
                            let (r_us, d_us, b_us) = decoder.last_stage_us();
                            fbu_read_us = fbu_read_us.saturating_add(r_us);
                            fbu_decode_us = fbu_decode_us.saturating_add(d_us);
                            fbu_blit_us = fbu_blit_us.saturating_add(b_us);
                            if !decoder.last_detail().is_empty() {
                                fbu_detail = decoder.last_detail();
                            }
                            if let Some(name) = encoding_label(encoding, pixel_format) {
                                last_encoding_name = name;
                                if decoder.last_wrote_pixels() {
                                    drew_pixels = true;
                                    fbu_pixels =
                                        fbu_pixels.saturating_add(u64::from(w) * u64::from(h));
                                }
                            }

                            // Only lock `fb` to inspect geometry/screens on layout pseudo-encodings.
                            if matches!(
                                encoding,
                                enc::APPLE_DISPLAY_LAYOUT
                                    | enc::DESKTOP_SIZE
                                    | enc::EXTENDED_DESKTOP_SIZE
                            ) {
                                let (new_w, new_h, screens_changed) = {
                                    let guard = fb.lock();
                                    let sc = guard.screens();
                                    let changed = if sc != last_screens.as_slice() {
                                        Some(sc.to_vec())
                                    } else {
                                        None
                                    };
                                    (guard.width(), guard.height(), changed)
                                };
                                if let Some(screens) = screens_changed {
                                    last_screens = screens.clone();
                                    let _ = event_tx.send(RfbEvent::ScreensChanged(screens));
                                }
                                if new_w != cur_width || new_h != cur_height {
                                    cur_width = new_w;
                                    cur_height = new_h;
                                    cur_w_atomic.store(cur_width, Ordering::Relaxed);
                                    cur_h_atomic.store(cur_height, Ordering::Relaxed);
                                    resized = true;
                                }
                            }

                            rects_in_window = rects_in_window.saturating_add(1);
                            match outcome {
                                RectOutcome::StopRects => break,
                                RectOutcome::DisplayLayout {
                                    is_virtual,
                                    density,
                                    ..
                                } => {
                                    apple_layout_info = Some((is_virtual, density));
                                    profiler.display_layout(
                                        cur_width,
                                        cur_height,
                                        is_virtual,
                                        density,
                                        last_screens.len(),
                                    );
                                    if !saw_first_layout {
                                        saw_first_layout = true;
                                        profiler.milestone(
                                            "first_layout",
                                            format!(
                                                "{cur_width}x{cur_height} virtual={is_virtual} density={density:.1}x"
                                            ),
                                        );
                                    }
                                }
                                RectOutcome::MediaReply(reply) => {
                                    match reply {
                                        MediaReply::Ports {
                                            audio_port,
                                            video_port,
                                            video1_hdr,
                                            video2_port,
                                            video2_hdr,
                                        } => {
                                            if hp_enabled && let Some(peer) = peer_addr {
                                                let (w1, h1) = vd_active_mode
                                                    .map(|m| m.pixels)
                                                    .unwrap_or((cur_width as u16, cur_height as u16));
                                                let video2_dims = video2_port.map(|_| {
                                                    last_screens
                                                        .get(1)
                                                        .map(|s| (s.width, s.height))
                                                        .unwrap_or((w1, h1))
                                                });
                                                // macOS often sends a duplicate Ports reply right after
                                                // layout arming; keep the active UDP stream bound on those ports.
                                                if media_handle.as_ref().is_some_and(|h| {
                                                    h.matches(
                                                        video_port,
                                                        video1_hdr,
                                                        video2_port,
                                                        video2_hdr,
                                                        audio_port,
                                                        w1,
                                                        h1,
                                                    )
                                                }) {
                                                    debug!(
                                                        video_port,
                                                        ?video2_port,
                                                        audio_port,
                                                        "Ignoring duplicate MediaReply::Ports for active stream"
                                                    );
                                                } else {
                                                    if let Some(h) = media_handle.take() {
                                                        h.stop().await;
                                                    }
                                                    hp_fallback_flag.store(false, Ordering::Release);
                                                    let codec = config.preferred_media_codec;
                                                    active_media_codec = codec;
                                                    active_media_hdr = video1_hdr;
                                                    active_media_streams =
                                                        if video2_port.is_some() { 2 } else { 1 };
                                                    let mut display_dims = vec![(w1, h1)];
                                                    if let Some(d2) = video2_dims {
                                                        display_dims.push(d2);
                                                    }
                                                    match MediaOfferState::generate(codec) {
                                                        Ok(offer) => {
                                                            let config_msg = offer
                                                                .build_config_message_for_displays(
                                                                    &display_dims,
                                                                    1,
                                                                );
                                                            match start_media_stream(MediaStreamParams {
                                                                peer_addr: peer,
                                                                video_port,
                                                                video1_hdr,
                                                                video2_port,
                                                                video2_dims,
                                                                video2_hdr,
                                                                audio_port,
                                                                width: w1,
                                                                height: h1,
                                                                tiles_per_frame: 1,
                                                                offer,
                                                                event_tx: event_tx.clone(),
                                                                on_fallback: Arc::clone(&hp_fallback_flag),
                                                                frames_counter: Arc::clone(&hp_frames_counter),
                                                            })
                                                            .await
                                                            {
                                                                Ok(handle) => {
                                                                    media_handle = Some(handle);
                                                                    let _ = wire_tx.send(
                                                                        WireOut::AppleMediaConfig(
                                                                            config_msg,
                                                                        ),
                                                                    );
                                                                }
                                                                Err(err) => {
                                                                    warn!(error = %err, "Failed to start High Performance UDP stream; falling back");
                                                                    hp_enabled = false;
                                                                    let _ = wire_tx.send(
                                                                        WireOut::SendEncodings {
                                                                            quality: reader_quality,
                                                                            high_performance: false,
                                                                        },
                                                                    );
                                                                    let _ = wire_tx.send(
                                                                        WireOut::FbUpdateReq {
                                                                            incremental: false,
                                                                            width: cur_width as u16,
                                                                            height: cur_height as u16,
                                                                        },
                                                                    );
                                                                    let _ = event_tx.send(
                                                                        RfbEvent::MediaStreamFallback(
                                                                            err.to_string(),
                                                                        ),
                                                                    );
                                                                }
                                                            }
                                                        }
                                                        Err(err) => {
                                                            warn!(error = %err, "Media offer generation failed");
                                                            hp_enabled = false;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        MediaReply::Answer { videos } => {
                                            info!(
                                                videos,
                                                hdr = active_media_hdr,
                                                codec = active_media_codec.label(),
                                                "High Performance media stream accepted by remote Mac"
                                            );
                                            last_encoding_name = match (active_media_codec, active_media_hdr) {
                                                (crate::MediaCodec::Hevc, true) => "HP HEVC HDR",
                                                (crate::MediaCodec::Hevc, false) => "HP HEVC",
                                                (crate::MediaCodec::H264, _) => "HP H.264",
                                            };
                                            if last_encoding_name != reported_encoding_name {
                                                reported_encoding_name = last_encoding_name;
                                                let _ = event_tx.send(RfbEvent::Stats(SessionStats {
                                                    fps: frames_in_window,
                                                    rects_per_sec: rects_in_window,
                                                    frame_ms: last_frame_ms,
                                                    encoding: last_encoding_name,
                                                }));
                                            }
                                            let _ = wire_tx.send(WireOut::SendEncodings {
                                                quality: reader_quality,
                                                high_performance: true,
                                            });
                                            let _ = event_tx.send(RfbEvent::MediaStreamActive {
                                                codec: active_media_codec,
                                                hdr: active_media_hdr,
                                                video_streams: (videos.min(2) as u8).max(active_media_streams),
                                            });
                                        }
                                        MediaReply::Error { kind, sub_code } => {
                                            warn!(
                                                kind,
                                                sub_code,
                                                "Remote Mac rejected High Performance media stream; falling back to Adaptive DCT"
                                            );
                                            hp_enabled = false;
                                            if let Some(h) = media_handle.take() {
                                                h.stop().await;
                                            }
                                            let _ = wire_tx.send(WireOut::SendEncodings {
                                                quality: reader_quality,
                                                high_performance: false,
                                            });
                                            let _ = wire_tx.send(WireOut::FbUpdateReq {
                                                incremental: false,
                                                width: cur_width as u16,
                                                height: cur_height as u16,
                                            });
                                            let _ = event_tx.send(RfbEvent::MediaStreamFallback(
                                                format!(
                                                    "Remote Mac rejected High Performance mode ({kind}/{sub_code})"
                                                ),
                                            ));
                                        }
                                        MediaReply::Other(code) => {
                                            debug!(code, "Ignoring unknown 1010 media reply code");
                                        }
                                    }
                                }
                                RectOutcome::KeyboardInputSource(src) => {
                                    debug!(
                                        source = %src.input_source_id,
                                        flags = format_args!("{:#x}", src.flags),
                                        "Received remote Mac keyboard input source (0x455)"
                                    );
                                    let _ = event_tx.send(RfbEvent::KeyboardInputSourceChanged {
                                        input_source_id: src.input_source_id,
                                        flags: src.flags,
                                    });
                                }
                                RectOutcome::Continue => {}
                            }
                        }

                        if drew_pixels {
                            let fbu_us = frame_t0.elapsed().as_micros() as u64;
                            let inter_ms = last_fbu_at
                                .map(|prev| prev.elapsed().as_millis() as u64)
                                .unwrap_or(0);
                            last_fbu_at = Some(Instant::now());
                            fbu_seq = fbu_seq.saturating_add(1);
                            last_frame_ms = (fbu_us / 1000).min(9999) as u32;
                            frames_in_window = frames_in_window.saturating_add(1);
                            if !saw_first_pixels && fbu_pixels > 0 {
                                saw_first_pixels = true;
                                profiler.milestone(
                                    "first_frame_decoded",
                                    format!(
                                        "{last_encoding_name}/{fbu_detail} {fbu_pixels}px in {fbu_us}us ({fbu_wire_bytes}B)"
                                    ),
                                );
                            }
                            profiler.frame_decoded(
                                fbu_seq,
                                inter_ms,
                                fbu_us,
                                fbu_read_us,
                                fbu_decode_us,
                                fbu_blit_us,
                                fbu_wire_bytes,
                                u32::from(num_rects),
                                fbu_pixels,
                                last_encoding_name,
                                fbu_detail,
                            );
                        }

                        if resized {
                            let _ = event_tx.send(RfbEvent::DesktopResized {
                                width: cur_width,
                                height: cur_height,
                            });
                            if !apple_889 && continuous_updates {
                                let _ = wire_tx.send(WireOut::EnableContinuous {
                                    enable: true,
                                    width: cur_width as u16,
                                    height: cur_height as u16,
                                });
                            }
                        }

                        // AppleDisplayLayout (0x451) clears update arming on macOS screensharingd —
                        // re-arm AutoFrameBufferUpdate (0x09) and advance Virtual Display transitions!
                        if apple_889 {
                            if let Some((is_virtual, density)) = apple_layout_info {
                                let _ = event_tx.send(RfbEvent::DisplayModeChanged {
                                    on_virtual_display: is_virtual,
                                    density,
                                });
                                if is_virtual {
                                    let _ = wire_tx.send(WireOut::AppleAutoPasteboard(true));
                                }
                                let interval = if observe_flag.load(Ordering::Relaxed) {
                                    APPLE_AUTO_INTERVAL_OBSERVE_US
                                } else {
                                    APPLE_AUTO_INTERVAL_ACTIVE_US
                                };

                                if vd_opening_pending {
                                    vd_opening_pending = false;
                                }
                                vd_resize_in_flight = None;

                                if use_virtual_display
                                    && let Some(next_mode) = vd_queued_mode.take()
                                    && (u32::from(next_mode.pixels.0) != cur_width
                                        || u32::from(next_mode.pixels.1) != cur_height)
                                {
                                    vd_active_mode = Some(next_mode);
                                    vd_resize_in_flight = Some(Instant::now());
                                    let _ = wire_tx.send(WireOut::AppleAutoUpdate {
                                        interval_us: interval,
                                        width: 1,
                                        height: 1,
                                    });
                                    let _ = wire_tx.send(WireOut::AppleSetDisplayConfig {
                                        displays: build_vd_specs(next_mode, vd_count, vd_hdr),
                                        dynamic: true,
                                    });
                                } else {
                                    let _ = wire_tx.send(WireOut::AppleAutoUpdate {
                                        interval_us: interval,
                                        width: cur_width as u16,
                                        height: cur_height as u16,
                                    });
                                    let _ = wire_tx.send(WireOut::FbUpdateReq {
                                        incremental: false,
                                        width: cur_width as u16,
                                        height: cur_height as u16,
                                    });
                                }
                            }
                        } else if !continuous_updates {
                            if observe_flag.load(Ordering::Relaxed) {
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            }
                            let _ = wire_tx.send(WireOut::FbUpdateReq {
                                incremental: true,
                                width: cur_width as u16,
                                height: cur_height as u16,
                            });
                        }

                        if drew_pixels && fbu_pixels > 0 {
                            if last_encoding_name != reported_encoding_name {
                                reported_encoding_name = last_encoding_name;
                                let _ = event_tx.send(RfbEvent::Stats(SessionStats {
                                    fps: frames_in_window,
                                    rects_per_sec: rects_in_window,
                                    frame_ms: last_frame_ms,
                                    encoding: last_encoding_name,
                                }));
                            }
                            let _ = event_tx.send(RfbEvent::FrameUpdated);
                        }
                    }
                    // SetColourMapEntries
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
                            let len = raw_len as usize;
                            if len <= 4 * 1024 * 1024 {
                                let mut bytes = vec![0u8; len];
                                reader.read_exact(&mut bytes).await?;
                                let text = decode_cut_text(&bytes);
                                let _ = event_tx.send(RfbEvent::ClipboardText(text));
                            } else if len <= 64 * 1024 * 1024 {
                                skip_exact(&mut reader, len).await?;
                            } else {
                                break Err(RfbError::Protocol(format!(
                                    "ServerCutText payload too large ({len} bytes)"
                                )));
                            }
                        } else {
                            let ext_len = raw_len.unsigned_abs() as usize;
                            if ext_len <= 4 * 1024 * 1024 {
                                let mut payload = vec![0u8; ext_len];
                                reader.read_exact(&mut payload).await?;
                                if let Some(text) = parse_extended_clipboard(&payload) {
                                    let _ = event_tx.send(RfbEvent::ClipboardText(text));
                                }
                            } else if ext_len <= 64 * 1024 * 1024 {
                                skip_exact(&mut reader, ext_len).await?;
                            } else {
                                break Err(RfbError::Protocol(format!(
                                    "Extended ServerCutText payload too large ({ext_len} bytes)"
                                )));
                            }
                        }
                    }
                    // Apple MiscStatus (0x14): 7 bytes follow message type
                    srv_msg::MISC_STATUS => {
                        let mut body = [0u8; 7];
                        reader.read_exact(&mut body).await?;
                        let cmd = u16::from_be_bytes([body[5], body[6]]);
                        debug!(cmd, "Apple MiscStatus");
                        // Command 2 = remote Mac pasteboard changed -> fetch latest clipboard!
                        if cmd == 2 && apple_889 {
                            pasteboard_req_seq = pasteboard_req_seq.wrapping_add(1);
                            let _ = wire_tx.send(WireOut::ApplePasteboardFetch(pasteboard_req_seq));
                        }
                    }
                    // Apple FileDropDestination (0x1e): 11-byte header [pad(3), session_id, path_len] + UTF-8 path
                    srv_msg::FILE_DROP_DESTINATION => {
                        let mut hdr = [0u8; 11];
                        reader.read_exact(&mut hdr).await?;
                        let session_id = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]);
                        let path_len = u32::from_be_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]) as usize;
                        if path_len > 16 * 1024 {
                            break Err(RfbError::Protocol(format!(
                                "Apple file drop destination path too large ({path_len} bytes)"
                            )));
                        }
                        let mut path_buf = vec![0u8; path_len];
                        reader.read_exact(&mut path_buf).await?;
                        if let Some(dest_path) = apple_proto::parse_file_drop_destination(&path_buf) {
                            debug!(session_id, dest_path = %dest_path, "Received Apple 0x1e drop destination");
                            let _ = event_tx.send(RfbEvent::RemoteDropDestination {
                                session_id,
                                dest_path,
                            });
                        }
                    }
                    // Apple PasteboardData (0x1f): 15-byte header + compressed archive
                    srv_msg::PASTEBOARD_DATA => {
                        let mut hdr = [0u8; 15];
                        reader.read_exact(&mut hdr).await?;
                        let uncomp_len = u32::from_be_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]);
                        let comp_len = u32::from_be_bytes([hdr[11], hdr[12], hdr[13], hdr[14]]) as usize;
                        if comp_len > 100 * 1024 * 1024 {
                            break Err(RfbError::Protocol("Apple pasteboard archive too large".to_string()));
                        }
                        if comp_len <= 32 * 1024 * 1024 && uncomp_len <= 32 * 1024 * 1024 {
                            let mut comp_buf = vec![0u8; comp_len];
                            reader.read_exact(&mut comp_buf).await?;
                            match parse_pasteboard_content(uncomp_len, &comp_buf) {
                                Some(ClipboardContent::Text(text)) => {
                                    let _ = event_tx.send(RfbEvent::ClipboardText(text));
                                }
                                Some(ClipboardContent::ImagePng(png)) => {
                                    let _ = event_tx.send(RfbEvent::ClipboardImagePng(png));
                                }
                                None => {}
                            }
                        } else {
                            skip_exact(&mut reader, comp_len).await?;
                        }
                    }
                    // Apple ServerSentDrag (0x20): 15-byte header [pad(3), session_id, uncomp_len, comp_len] + zlib scrap
                    srv_msg::SERVER_SENT_DRAG => {
                        let mut hdr = [0u8; 15];
                        reader.read_exact(&mut hdr).await?;
                        let session_id = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]);
                        let uncomp_len = u32::from_be_bytes([hdr[7], hdr[8], hdr[9], hdr[10]]);
                        let comp_len = u32::from_be_bytes([hdr[11], hdr[12], hdr[13], hdr[14]]) as usize;
                        if comp_len > 32 * 1024 * 1024 {
                            break Err(RfbError::Protocol("Apple drag payload too large".to_string()));
                        }
                        let mut comp_buf = vec![0u8; comp_len];
                        if comp_len > 0 {
                            reader.read_exact(&mut comp_buf).await?;
                        }
                        if let Some(payload) =
                            apple_proto::parse_server_sent_drag(session_id, uncomp_len, &comp_buf)
                        {
                            debug!(
                                session_id,
                                file_count = payload.file_paths.len(),
                                has_icon = payload.icon_png.is_some(),
                                "Received Apple 0x20 ServerSentDrag"
                            );
                            let _ = event_tx.send(RfbEvent::RemoteDragReceived(payload));
                        }
                    }
                    // Apple FileCopy (0x22): 5-byte [pad, messageSize: u32 BE] + payload
                    srv_msg::FILE_COPY => {
                        let _pad = reader.read_u8().await?;
                        let msg_size = reader.read_u32().await? as usize;
                        if msg_size > 4 * 1024 * 1024 {
                            break Err(RfbError::Protocol(format!(
                                "Apple FileCopy message too large ({msg_size} bytes)"
                            )));
                        }
                        let mut payload = vec![0u8; msg_size];
                        reader.read_exact(&mut payload).await?;
                        if msg_size <= MAX_FILE_COPY_PAYLOAD + 4096
                            && let Ok(fc_msg) = file_copy::parse_server_file_copy(&payload)
                        {
                            match fc_msg {
                                ServerFileCopyMsg::Progress {
                                    session_id,
                                    percent,
                                } => {
                                    let (name, total) = upload_meta
                                        .get(&session_id)
                                        .cloned()
                                        .unwrap_or_else(|| ("file".to_string(), 0));
                                    let pct = if percent <= 1.0 && percent > 0.0 {
                                        percent * 100.0
                                    } else {
                                        percent.clamp(0.0, 100.0)
                                    };
                                    let _ = event_tx.send(RfbEvent::FileTransferProgress {
                                        transfer_id: session_id,
                                        direction: FileTransferDirection::Upload,
                                        name,
                                        bytes_done: ((pct / 100.0) * total as f64) as u64,
                                        total_bytes: total,
                                        percent: pct,
                                    });
                                }
                                ServerFileCopyMsg::EndStatus {
                                    session_id,
                                    error_code,
                                    final_name,
                                } => {
                                    upload_cancels.remove(&session_id);
                                    let fallback = upload_meta
                                        .remove(&session_id)
                                        .map(|(n, _)| n)
                                        .unwrap_or_default();
                                    let name = if final_name.is_empty() {
                                        fallback
                                    } else {
                                        final_name
                                    };
                                    let error = if error_code == 0 {
                                        None
                                    } else {
                                        Some(format!("Remote Mac file copy error {error_code}"))
                                    };
                                    let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                        transfer_id: session_id,
                                        direction: FileTransferDirection::Upload,
                                        final_name: name,
                                        local_path: None,
                                        error,
                                    });
                                }
                                ServerFileCopyMsg::ItemInfo {
                                    session_id,
                                    total_bytes,
                                    ..
                                } => {
                                    if let Some((rx, last_emit)) =
                                        active_downloads.get_mut(&session_id)
                                    {
                                        rx.on_item_info(total_bytes);
                                        *last_emit = Instant::now();
                                        let _ = event_tx.send(RfbEvent::FileTransferProgress {
                                            transfer_id: session_id,
                                            direction: FileTransferDirection::Download,
                                            name: rx.root_name.clone(),
                                            bytes_done: 0,
                                            total_bytes,
                                            percent: 0.0,
                                        });
                                    }
                                }
                                ServerFileCopyMsg::NewItem {
                                    session_id,
                                    item_type,
                                    level,
                                    name,
                                    data_size,
                                    rsrc_size,
                                    posix_mode,
                                    modified,
                                    ..
                                } => {
                                    let mut failed: Option<String> = None;
                                    if let Some((rx, _)) = active_downloads.get_mut(&session_id)
                                        && let Err(err) = rx.on_new_item(
                                            item_type, level, &name, data_size, rsrc_size,
                                            posix_mode, modified,
                                        )
                                    {
                                        failed = Some(err.to_string());
                                    }
                                    if let Some(err) = failed
                                        && let Some((rx, _)) = active_downloads.remove(&session_id)
                                    {
                                        let _ = wire_tx.send(WireOut::AppleFileCopy(
                                            file_copy::build_control(
                                                session_id,
                                                file_copy::cmd::STOP,
                                            ),
                                        ));
                                        let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                            transfer_id: session_id,
                                            direction: FileTransferDirection::Download,
                                            final_name: rx.root_name,
                                            local_path: None,
                                            error: Some(err),
                                        });
                                    }
                                }
                                ServerFileCopyMsg::FileData { session_id, data } => {
                                    let mut failed: Option<String> = None;
                                    if let Some((rx, last_emit)) =
                                        active_downloads.get_mut(&session_id)
                                    {
                                        if let Err(err) = rx.on_raw_data(&data) {
                                            failed = Some(err.to_string());
                                        } else if last_emit.elapsed() >= Duration::from_millis(80)
                                            || rx.bytes_received >= rx.total_bytes
                                        {
                                            *last_emit = Instant::now();
                                            let _ =
                                                event_tx.send(RfbEvent::FileTransferProgress {
                                                    transfer_id: session_id,
                                                    direction: FileTransferDirection::Download,
                                                    name: rx.root_name.clone(),
                                                    bytes_done: rx.bytes_received,
                                                    total_bytes: rx.total_bytes,
                                                    percent: rx.percent(),
                                                });
                                        }
                                    }
                                    if let Some(err) = failed
                                        && let Some((rx, _)) = active_downloads.remove(&session_id)
                                    {
                                        let _ = wire_tx.send(WireOut::AppleFileCopy(
                                            file_copy::build_control(
                                                session_id,
                                                file_copy::cmd::STOP,
                                            ),
                                        ));
                                        let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                            transfer_id: session_id,
                                            direction: FileTransferDirection::Download,
                                            final_name: rx.root_name,
                                            local_path: None,
                                            error: Some(err),
                                        });
                                    }
                                }
                                ServerFileCopyMsg::CompressedFileData {
                                    session_id,
                                    compression_type,
                                    uncompressed_len,
                                    compressed,
                                } => {
                                    let mut failed: Option<String> = None;
                                    if let Some((rx, last_emit)) =
                                        active_downloads.get_mut(&session_id)
                                    {
                                        if let Err(err) = rx.on_compressed_data(
                                            compression_type,
                                            uncompressed_len,
                                            &compressed,
                                        ) {
                                            failed = Some(err.to_string());
                                        } else if last_emit.elapsed() >= Duration::from_millis(80)
                                            || rx.bytes_received >= rx.total_bytes
                                        {
                                            *last_emit = Instant::now();
                                            let _ =
                                                event_tx.send(RfbEvent::FileTransferProgress {
                                                    transfer_id: session_id,
                                                    direction: FileTransferDirection::Download,
                                                    name: rx.root_name.clone(),
                                                    bytes_done: rx.bytes_received,
                                                    total_bytes: rx.total_bytes,
                                                    percent: rx.percent(),
                                                });
                                        }
                                    }
                                    if let Some(err) = failed
                                        && let Some((rx, _)) = active_downloads.remove(&session_id)
                                    {
                                        let _ = wire_tx.send(WireOut::AppleFileCopy(
                                            file_copy::build_control(
                                                session_id,
                                                file_copy::cmd::STOP,
                                            ),
                                        ));
                                        let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                            transfer_id: session_id,
                                            direction: FileTransferDirection::Download,
                                            final_name: rx.root_name,
                                            local_path: None,
                                            error: Some(err),
                                        });
                                    }
                                }
                                ServerFileCopyMsg::EndSession {
                                    session_id,
                                    error_code,
                                } => {
                                    if let Some((rx, _)) = active_downloads.remove(&session_id) {
                                        let error = if error_code == 0 {
                                            None
                                        } else {
                                            Some(format!(
                                                "Remote Mac download error {error_code}"
                                            ))
                                        };
                                        let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                            transfer_id: session_id,
                                            direction: FileTransferDirection::Download,
                                            final_name: rx.root_name,
                                            local_path: if error.is_none() {
                                                rx.root_path
                                            } else {
                                                None
                                            },
                                            error,
                                        });
                                    }
                                }
                                ServerFileCopyMsg::Stop { session_id } => {
                                    if let Some(cancel) = upload_cancels.remove(&session_id) {
                                        cancel.store(true, Ordering::Relaxed);
                                        let name = upload_meta
                                            .remove(&session_id)
                                            .map(|(n, _)| n)
                                            .unwrap_or_default();
                                        let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                            transfer_id: session_id,
                                            direction: FileTransferDirection::Upload,
                                            final_name: name,
                                            local_path: None,
                                            error: Some("Remote Mac aborted upload".to_string()),
                                        });
                                    }
                                    if let Some((rx, _)) = active_downloads.remove(&session_id) {
                                        let _ = event_tx.send(RfbEvent::FileTransferCompleted {
                                            transfer_id: session_id,
                                            direction: FileTransferDirection::Download,
                                            final_name: rx.root_name,
                                            local_path: None,
                                            error: Some("Remote Mac aborted download".to_string()),
                                        });
                                    }
                                }
                                ServerFileCopyMsg::Unknown { session_id, cmd } => {
                                    debug!(session_id, cmd, "Unhandled Apple FileCopy subcommand");
                                }
                            }
                        }
                    }
                    // Apple UserRequest (0x23): 17-byte header + trailing length
                    srv_msg::USER_REQUEST => {
                        let mut hdr = [0u8; 17];
                        reader.read_exact(&mut hdr).await?;
                        let total = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
                        let rest = total.saturating_sub(14);
                        skip_exact(&mut reader, rest).await?;
                    }
                    // EndOfContinuousUpdates
                    150 => {
                        if !apple_889 && !continuous_updates && !observe_flag.load(Ordering::Relaxed) {
                            continuous_updates = true;
                            let _ = wire_tx.send(WireOut::EnableContinuous {
                                enable: true,
                                width: cur_width as u16,
                                height: cur_height as u16,
                            });
                        }
                    }
                    // RFB Fence (pseudo-encoding -312, RFC 6143 / TigerVNC congestion control)
                    248 => {
                        let mut hdr = [0u8; 8];
                        reader.read_exact(&mut hdr).await?;
                        let flags = u32::from_be_bytes([hdr[3], hdr[4], hdr[5], hdr[6]]);
                        let payload_len = usize::from(hdr[7]);
                        if payload_len > 64 {
                            break Err(RfbError::Protocol(format!(
                                "RFB Fence payload length {payload_len} exceeds 64-byte spec limit"
                            )));
                        }
                        let mut payload = vec![0u8; payload_len];
                        if payload_len > 0 {
                            reader.read_exact(&mut payload).await?;
                        }
                        // Bit 31 (0x8000_0000) is the Request flag: echo back with Request cleared.
                        if (flags & 0x8000_0000) != 0 {
                            let _ = wire_tx.send(WireOut::FenceReply {
                                flags: flags & !0x8000_0000,
                                payload,
                            });
                        }
                    }
                    other => {
                        warn!(msg_type = other, "Unknown RFB server message type");
                        break Err(RfbError::Protocol(format!(
                            "unknown RFB server message type {other:#x}"
                        )));
                    }
                }
            }
            _ = stats_tick.tick() => {
                if hp_enabled && hp_fallback_flag.swap(false, Ordering::AcqRel) {
                    hp_enabled = false;
                    if let Some(h) = media_handle.take() {
                        h.stop().await;
                    }
                    let _ = wire_tx.send(WireOut::SendEncodings {
                        quality: reader_quality,
                        high_performance: false,
                    });
                    let interval = if observe_flag.load(Ordering::Relaxed) {
                        APPLE_AUTO_INTERVAL_OBSERVE_US
                    } else {
                        APPLE_AUTO_INTERVAL_ACTIVE_US
                    };
                    let _ = wire_tx.send(WireOut::AppleAutoUpdate {
                        interval_us: interval,
                        width: cur_width as u16,
                        height: cur_height as u16,
                    });
                    let _ = wire_tx.send(WireOut::FbUpdateReq {
                        incremental: false,
                        width: cur_width as u16,
                        height: cur_height as u16,
                    });
                }
                let hp_fps = hp_frames_counter.swap(0, Ordering::Relaxed);
                let _ = event_tx.send(RfbEvent::Stats(SessionStats {
                    fps: frames_in_window.saturating_add(hp_fps),
                    rects_per_sec: rects_in_window,
                    frame_ms: last_frame_ms,
                    encoding: last_encoding_name,
                }));
                frames_in_window = 0;
                rects_in_window = 0;
            }
        }
    };

    if let Some(h) = media_handle.take() {
        h.stop().await;
    }
    let _ = wire_tx.send(WireOut::Shutdown);
    let _ = writer_handle.await;
    read_res
}

/// Race all resolved IP addresses (preferring IPv4 first with 25 ms Happy Eyeballs stagger)
/// so unreachable mDNS IPv6 link-local or stale secondary interfaces never stall connects for 5-10s.
async fn connect_happy_eyeballs(addr: &str) -> std::io::Result<TcpStream> {
    let mut addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(addr).await?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("no addresses resolved for {addr}"),
        ));
    }
    // Prefer IPv4 LAN/VPN addresses before IPv6 link-local addresses while still racing all of them.
    addrs.sort_by_key(|a| if a.is_ipv4() { 0u8 } else { 1u8 });
    if addrs.len() == 1 {
        return TcpStream::connect(addrs[0]).await;
    }

    let (tx, mut rx) = mpsc::channel::<std::io::Result<TcpStream>>(addrs.len());
    let mut tasks = Vec::with_capacity(addrs.len());
    for (idx, sock_addr) in addrs.into_iter().enumerate() {
        let tx_c = tx.clone();
        tasks.push(tokio::spawn(async move {
            if idx > 0 {
                tokio::time::sleep(Duration::from_millis((idx as u64) * 25)).await;
            }
            let res = TcpStream::connect(sock_addr).await;
            let _ = tx_c.send(res).await;
        }));
    }
    drop(tx);

    let mut last_err = None;
    while let Some(res) = rx.recv().await {
        match res {
            Ok(stream) => {
                for t in tasks {
                    t.abort();
                }
                return Ok(stream);
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "all connect attempts failed")
    }))
}

/// Wait in cleartext for the server's initial `0x44f` rekey update, stepping over any
/// `MiscStatus` (`0x14`) notifications sent during setup.
async fn read_initial_rekey<R: AsyncRead + Unpin>(
    reader: &mut R,
    wrap_key: &[u8; 16],
) -> Result<([u8; 16], [u8; 16]), RfbError> {
    for _ in 0..16 {
        let msg_type = reader.read_u8().await?;
        match msg_type {
            srv_msg::MISC_STATUS => {
                let mut body = [0u8; 7];
                reader.read_exact(&mut body).await?;
            }
            0 => {
                let _pad = reader.read_u8().await?;
                let num_rects = reader.read_u16().await?;
                if num_rects != 1 {
                    return Err(RfbError::Protocol(format!(
                        "expected 1 rect in initial rekey update, got {num_rects}"
                    )));
                }
                let _x = reader.read_u16().await?;
                let _y = reader.read_u16().await?;
                let _w = reader.read_u16().await?;
                let _h = reader.read_u16().await?;
                let encoding = reader.read_i32().await?;
                if encoding != enc::APPLE_REKEY {
                    return Err(RfbError::Protocol(format!(
                        "expected 0x44f rekey encoding, got {encoding:#x}"
                    )));
                }
                let mut payload = [0u8; 36];
                reader.read_exact(&mut payload).await?;
                let (_gen, key, iv) = unwrap_rekey(wrap_key, &payload)?;
                return Ok((key, iv));
            }
            other => {
                return Err(RfbError::Protocol(format!(
                    "unexpected message {other:#x} while waiting for 0x44f rekey"
                )));
            }
        }
    }
    Err(RfbError::Protocol(
        "timed out waiting for initial 0x44f rekey".to_string(),
    ))
}

async fn skip_exact<R: AsyncRead + Unpin>(reader: &mut R, mut len: usize) -> Result<(), RfbError> {
    let mut buf = [0u8; 4096];
    while len > 0 {
        let chunk = len.min(buf.len());
        reader.read_exact(&mut buf[..chunk]).await?;
        len -= chunk;
    }
    Ok(())
}

fn encoding_label(enc_id: i32, pf: PixelFormatMode) -> Option<&'static str> {
    match enc_id {
        enc::APPLE_ADAPTIVE => Some("Apple DCT"),
        enc::APPLE_ZLIB_RGB555 => Some("Apple 555"),
        enc::RAW => Some(if pf == PixelFormatMode::Rgb565Le16 {
            "Raw 16b"
        } else {
            "Raw"
        }),
        enc::COPY_RECT => Some("CopyRect"),
        enc::RRE => Some("RRE"),
        enc::HEXTILE => Some("Hextile"),
        enc::ZLIB => Some(if pf == PixelFormatMode::Rgb565Le16 {
            "Zlib 16b"
        } else {
            "Zlib"
        }),
        enc::TIGHT => Some("Tight"),
        enc::ZRLE => Some(if pf == PixelFormatMode::Rgb565Le16 {
            "ZRLE 16b"
        } else {
            "ZRLE"
        }),
        _ => None,
    }
}

async fn read_rfb_string<R: AsyncRead + Unpin>(reader: &mut R) -> Result<String, RfbError> {
    let len = reader.read_u32().await? as usize;
    if len > 64 * 1024 {
        return Err(RfbError::Protocol(format!(
            "RFB string length too large ({len} bytes)"
        )));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

async fn send_set_pixel_format<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut SessionWriter<W>,
    mode: PixelFormatMode,
) -> Result<(), RfbError> {
    let mut buf = [0u8; 20];
    buf[0] = 0; // SetPixelFormat
    match mode {
        PixelFormatMode::Bgrx32 => {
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
        }
        PixelFormatMode::Rgb565Le16 => {
            buf[4] = 16; // bits-per-pixel
            buf[5] = 16; // depth
            buf[6] = 0; // little-endian
            buf[7] = 1; // true-colour
            buf[8..10].copy_from_slice(&31u16.to_be_bytes()); // red-max (5 bits)
            buf[10..12].copy_from_slice(&63u16.to_be_bytes()); // green-max (6 bits)
            buf[12..14].copy_from_slice(&31u16.to_be_bytes()); // blue-max (5 bits)
            buf[14] = 11; // red-shift
            buf[15] = 5; // green-shift
            buf[16] = 0; // blue-shift
        }
    }
    writer.write_all(&buf).await
}

async fn send_set_encodings<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut SessionWriter<W>,
    quality: QualityProfile,
    server_is_apple: bool,
    apple_889: bool,
    high_performance: bool,
) -> Result<(), RfbError> {
    let encodings: Vec<i32> = if apple_889 {
        // On Apple RFB 003.889, macOS picks the FIRST codec listed from {1010, 0x3f3, 0x3ea, Zlib, ZRLE}.
        // Advertising BOTH `0x451` (AppleDisplayLayout) and `0x44d` (DisplayInfo) causes macOS
        // to send rich display layouts, and `0x450` enables cached cursor shapes.
        let mut list = Vec::with_capacity(16);
        if high_performance {
            list.push(enc::APPLE_MEDIA_STREAM);
        }
        match quality {
            QualityProfile::Auto | QualityProfile::VpnBalanced => list.extend_from_slice(&[
                enc::APPLE_ADAPTIVE,
                enc::ZRLE,
                enc::COPY_RECT,
            ]),
            QualityProfile::LanCrisp => list.extend_from_slice(&[
                enc::ZLIB,
                enc::ZRLE,
                enc::COPY_RECT,
            ]),
            QualityProfile::LowBandwidth => list.extend_from_slice(&[
                enc::APPLE_ZLIB_RGB555,
                enc::APPLE_ADAPTIVE,
                enc::ZRLE,
                enc::COPY_RECT,
            ]),
        }
        list.extend_from_slice(&[
            enc::APPLE_DISPLAY_LAYOUT,
            enc::APPLE_DISPLAY_INFO,
            enc::APPLE_CURSOR_CACHE,
            enc::APPLE_CURSOR_POS,
            enc::APPLE_VENDOR_KEYSYMS,
            enc::APPLE_KEYBOARD_SOURCE,
            enc::DESKTOP_SIZE,
            enc::LAST_RECT,
        ]);
        list
    } else {
        match quality {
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
                enc::FENCE,
                enc::CONTINUOUS_UPDATES,
                enc::LAST_RECT,
                enc::EXTENDED_CLIPBOARD,
            ],
            QualityProfile::Auto => {
                if server_is_apple {
                    vec![
                        enc::COPY_RECT,
                        enc::ZLIB,
                        enc::HEXTILE,
                        enc::RAW,
                        enc::ZRLE,
                        enc::COMPRESSION_LEVEL_BASE + 1,
                        enc::RICH_CURSOR,
                        enc::CURSOR_WITH_ALPHA,
                        enc::DESKTOP_SIZE,
                        enc::EXTENDED_DESKTOP_SIZE,
                        enc::FENCE,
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
                        enc::FENCE,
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
                enc::ZRLE,
                enc::HEXTILE,
                enc::RAW,
                enc::JPEG_QUALITY_BASE + 5,
                enc::COMPRESSION_LEVEL_BASE + 2,
                enc::RICH_CURSOR,
                enc::CURSOR_WITH_ALPHA,
                enc::DESKTOP_SIZE,
                enc::EXTENDED_DESKTOP_SIZE,
                enc::FENCE,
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
                enc::FENCE,
                enc::CONTINUOUS_UPDATES,
                enc::LAST_RECT,
            ],
        }
    };

    let mut buf = Vec::with_capacity(4 + encodings.len() * 4);
    buf.push(2); // SetEncodings
    buf.push(0); // padding
    buf.extend_from_slice(&(encodings.len() as u16).to_be_bytes());
    for code in encodings {
        buf.extend_from_slice(&code.to_be_bytes());
    }
    writer.write_all(&buf).await
}

async fn send_fb_update_request<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut SessionWriter<W>,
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
    writer.write_all(&buf).await
}

async fn send_enable_continuous_updates<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut SessionWriter<W>,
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
    writer.write_all(&buf).await
}

async fn send_fence_reply<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut SessionWriter<W>,
    flags: u32,
    payload: &[u8],
) -> Result<(), RfbError> {
    let len = payload.len().min(64);
    let mut buf = Vec::with_capacity(9 + len);
    buf.push(248);
    buf.extend_from_slice(&[0u8; 3]);
    buf.extend_from_slice(&flags.to_be_bytes());
    buf.push(len as u8);
    buf.extend_from_slice(&payload[..len]);
    writer.write_all(&buf).await
}

async fn send_legacy_wheel_pulses<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut SessionWriter<W>,
    dx_points: i32,
    dy_points: i32,
    x: u16,
    y: u16,
    held_buttons: u8,
) -> Result<(), RfbError> {
    let v_ticks = (dy_points.abs() / 10).clamp(if dy_points != 0 { 1 } else { 0 }, 5);
    if v_ticks > 0 {
        let bit = if dy_points > 0 { 1 << 3 } else { 1 << 4 };
        for _ in 0..v_ticks {
            let mut down = [0u8; 6];
            down[0] = 5;
            down[1] = held_buttons | bit;
            down[2..4].copy_from_slice(&x.to_be_bytes());
            down[4..6].copy_from_slice(&y.to_be_bytes());
            let mut up = down;
            up[1] = held_buttons;
            writer.write_all(&down).await?;
            writer.write_all(&up).await?;
        }
    }
    let h_ticks = (dx_points.abs() / 10).clamp(if dx_points != 0 { 1 } else { 0 }, 5);
    if h_ticks > 0 {
        let bit = if dx_points > 0 { 1 << 5 } else { 1 << 6 };
        for _ in 0..h_ticks {
            let mut down = [0u8; 6];
            down[0] = 5;
            down[1] = held_buttons | bit;
            down[2..4].copy_from_slice(&x.to_be_bytes());
            down[4..6].copy_from_slice(&y.to_be_bytes());
            let mut up = down;
            up[1] = held_buttons;
            writer.write_all(&down).await?;
            writer.write_all(&up).await?;
        }
    }
    Ok(())
}

async fn send_client_cut_text<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut SessionWriter<W>,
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
    writer.write_all(&encoded).await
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

async fn run_rfb_upload_task(
    transfer_id: u32,
    local_path: PathBuf,
    remote_dest_dir: String,
    display_name: String,
    cancel: Arc<AtomicBool>,
    wire_tx: mpsc::UnboundedSender<WireOut>,
    event_tx: mpsc::UnboundedSender<RfbEvent>,
) {
    let fail = |msg: String, send_stop: bool| {
        if send_stop {
            let _ = wire_tx.send(WireOut::AppleFileCopy(file_copy::build_control(
                transfer_id,
                file_copy::cmd::STOP,
            )));
        }
        let _ = event_tx.send(RfbEvent::FileTransferCompleted {
            transfer_id,
            direction: FileTransferDirection::Upload,
            final_name: display_name.clone(),
            local_path: None,
            error: Some(msg),
        });
    };

    let scan_path = local_path.clone();
    let scan = match tokio::task::spawn_blocking(move || file_copy::scan_local_upload(&scan_path))
        .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(err)) => {
            fail(err.to_string(), false);
            return;
        }
        Err(err) => {
            fail(format!("upload scan failed: {err}"), false);
            return;
        }
    };
    let (entries, total_bytes, file_count, folder_count) = scan;
    let is_single_file = folder_count == 0 && file_count == 1;

    let start_msg = match file_copy::build_start_receive(transfer_id, &remote_dest_dir) {
        Ok(m) => m,
        Err(err) => {
            fail(err.to_string(), false);
            return;
        }
    };
    if wire_tx.send(WireOut::AppleFileCopy(start_msg)).is_err() {
        return;
    }

    let info_msg =
        file_copy::build_item_info(transfer_id, is_single_file, total_bytes, file_count, folder_count);
    if wire_tx.send(WireOut::AppleFileCopy(info_msg)).is_err() {
        return;
    }
    let _ = event_tx.send(RfbEvent::FileTransferProgress {
        transfer_id,
        direction: FileTransferDirection::Upload,
        name: display_name.clone(),
        bytes_done: 0,
        total_bytes,
        percent: 0.0,
    });

    let mut bytes_done = 0u64;
    let mut last_emit = Instant::now();
    let mut chunk_buf = vec![0u8; UPLOAD_CHUNK_SIZE];

    for entry in entries {
        if cancel.load(Ordering::Relaxed) {
            fail("Transfer cancelled".to_string(), true);
            return;
        }
        let kind = if entry.is_dir {
            file_copy::item_type::FOLDER
        } else {
            file_copy::item_type::FILE
        };
        let item_msg = match file_copy::build_new_item_with_timestamps(
            transfer_id,
            kind,
            entry.level,
            &entry.name,
            entry.size,
            entry.posix_mode,
            entry.timestamps,
        ) {
            Ok(m) => m,
            Err(err) => {
                fail(err.to_string(), true);
                return;
            }
        };
        if wire_tx.send(WireOut::AppleFileCopy(item_msg)).is_err() {
            return;
        }
        if entry.is_dir || entry.size == 0 {
            continue;
        }

        let mut file = match tokio::fs::File::open(&entry.local_path).await {
            Ok(f) => f,
            Err(err) => {
                fail(format!("Failed to read {}: {err}", entry.name), true);
                return;
            }
        };
        let mut remaining = entry.size;
        while remaining > 0 {
            if cancel.load(Ordering::Relaxed) {
                fail("Transfer cancelled".to_string(), true);
                return;
            }
            let want = (remaining as usize).min(chunk_buf.len());
            let n = match file.read(&mut chunk_buf[..want]).await {
                Ok(0) => {
                    fail(format!("Unexpected EOF reading {}", entry.name), true);
                    return;
                }
                Ok(n) => n,
                Err(err) => {
                    fail(format!("Read error on {}: {err}", entry.name), true);
                    return;
                }
            };
            let data_msg = match file_copy::build_file_data(transfer_id, &chunk_buf[..n]) {
                Ok(m) => m,
                Err(err) => {
                    fail(err.to_string(), true);
                    return;
                }
            };
            if wire_tx.send(WireOut::AppleFileCopy(data_msg)).is_err() {
                return;
            }
            remaining -= n as u64;
            bytes_done += n as u64;
            if last_emit.elapsed() >= Duration::from_millis(80) || bytes_done >= total_bytes {
                last_emit = Instant::now();
                let percent = if total_bytes == 0 {
                    100.0
                } else {
                    ((bytes_done as f64 / total_bytes as f64) * 100.0).clamp(0.0, 99.5)
                };
                let _ = event_tx.send(RfbEvent::FileTransferProgress {
                    transfer_id,
                    direction: FileTransferDirection::Upload,
                    name: display_name.clone(),
                    bytes_done,
                    total_bytes,
                    percent,
                });
            }
            // Yield so interactive pointer/keyboard packets can interleave cleanly.
            tokio::task::yield_now().await;
        }
    }

    let _ = wire_tx.send(WireOut::AppleFileCopy(file_copy::build_end_session(
        transfer_id,
        0,
    )));
}
