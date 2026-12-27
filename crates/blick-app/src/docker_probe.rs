//! Headless Docker interop & network-chaos probe (`--probe --mode=docker`).
//!
//! Invoked by `ci/docker-probe/run.sh` against ephemeral local Docker containers:
//!   1. Direct standard RFB (`TigerVNC`: VNC DES auth, live framebuffer updates, input, clipboard)
//!   2. OpenSSH `known_hosts` TOFU + Ed25519 key auth + password auth + SFTP v3 transfer roundtrip
//!   3. OpenSSH `known_hosts` MITM host-key mismatch fail-closed refusal
//!   4. RFB-over-SSH encrypted tunnel (`SshTunnel`) to an isolated VNC server on an internal network
//!   5. Degraded-link RFB over Linux `tc netem` (55 ms +/- 15 ms latency, 2% packet loss)
//!   6. Wake-on-LAN UDP magic packet end-to-end delivery

use std::fs;
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use blick_net::{SftpClient, SshConnectConfig, SshTunnel, parse_mac_address, send_wol_packet};
use blick_rfb::{ConnectionConfig, QualityProfile, RfbEvent, RfbSession};
use serde::Serialize;

#[derive(Debug, Serialize)]
struct CheckResult {
    name: String,
    passed: bool,
    elapsed_ms: u64,
    detail: String,
}

#[derive(Debug, Serialize)]
struct DockerProbeReport {
    os: &'static str,
    arch: &'static str,
    checks: Vec<CheckResult>,
}

struct DockerLabEnv {
    user: String,
    ssh_pass: String,
    vnc_pass: String,
    known_hosts: PathBuf,
    client_key: PathBuf,
    agent_sock: Option<PathBuf>,
    vnc_direct_port: u16,
    vnc_netem_port: u16,
    ssh_bastion_port: u16,
    ssh_mitm_port: u16,
    ssh_netem_port: u16,
    wol_port: u16,
    wol_log: PathBuf,
    mac_relay_active: bool,
}

impl DockerLabEnv {
    fn from_env() -> Result<Self, String> {
        let req = |k: &str| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| {
                    format!(
                        "Missing required env var `{k}` for `--mode=docker`. Run via `./ci/docker-probe/run.sh`."
                    )
                })
        };
        let port = |k: &str| -> Result<u16, String> {
            let raw = req(k)?;
            raw.trim()
                .parse::<u16>()
                .map_err(|_| format!("Invalid port in `{k}`: {raw}"))
        };
        Ok(Self {
            user: req("BLICK_DOCKER_USER")?,
            ssh_pass: req("BLICK_DOCKER_SSH_PASS")?,
            vnc_pass: req("BLICK_DOCKER_VNC_PASS")?,
            known_hosts: PathBuf::from(req("BLICK_DOCKER_KNOWN_HOSTS")?),
            client_key: PathBuf::from(req("BLICK_DOCKER_CLIENT_KEY")?),
            agent_sock: std::env::var("BLICK_DOCKER_AGENT_SOCK")
                .ok()
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from),
            vnc_direct_port: port("BLICK_DOCKER_VNC_DIRECT_PORT")?,
            vnc_netem_port: port("BLICK_DOCKER_VNC_NETEM_PORT")?,
            ssh_bastion_port: port("BLICK_DOCKER_SSH_BASTION_PORT")?,
            ssh_mitm_port: port("BLICK_DOCKER_SSH_MITM_PORT")?,
            ssh_netem_port: port("BLICK_DOCKER_SSH_NETEM_PORT")?,
            wol_port: port("BLICK_DOCKER_WOL_PORT")?,
            wol_log: PathBuf::from(req("BLICK_DOCKER_WOL_LOG")?),
            mac_relay_active: std::env::var("BLICK_MAC_RELAY_HOST")
                .ok()
                .is_some_and(|v| !v.trim().is_empty()),
        })
    }
}

pub fn run_docker_probe(_args: &[String]) -> i32 {
    let env = match DockerLabEnv::from_env() {
        Ok(e) => e,
        Err(msg) => {
            eprintln!("{msg}");
            return 2;
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(err) => {
            eprintln!("Failed to start Tokio runtime: {err}");
            return 1;
        }
    };

    println!(
        "=== Blick Docker Interop & Network Chaos Probe ===\nOS: {}/{} | Direct VNC: 127.0.0.1:{} | SSH Bastion: 127.0.0.1:{} | Netem: 127.0.0.1:{}",
        std::env::consts::OS,
        std::env::consts::ARCH,
        env.vnc_direct_port,
        env.ssh_bastion_port,
        env.vnc_netem_port
    );

    let checks = rt.block_on(async {
        let mut results = Vec::new();
        results.push(check_vnc_direct(&env).await);
        results.push(check_ssh_tofu_and_sftp(&env).await);
        results.push(check_ssh_agent_auth(&env).await);
        results.push(check_ssh_mitm_refusal(&env).await);
        results.push(check_rfb_over_ssh_tunnel(&env).await);
        results.push(check_netem_rfb(&env).await);
        results.push(check_netem_sftp_pipeline(&env).await);
        results.push(check_wol_delivery(&env).await);
        results
    });

    println!("\n=== Docker Probe Summary ===");
    let mut failed = 0usize;
    for c in &checks {
        let tag = if c.passed { "PASS" } else { "FAIL" };
        if !c.passed {
            failed += 1;
        }
        println!("  [{tag}] {:<26} ({:>4} ms) {}", c.name, c.elapsed_ms, c.detail);
    }

    let report = DockerProbeReport {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        checks,
    };
    let out_path = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Blick")
        .join("profiles")
        .join("docker-probe-latest.json");
    if let Some(parent) = out_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_string_pretty(&report)
        && fs::write(&out_path, json).is_ok()
    {
        println!("\nSaved Docker probe report: {}", out_path.display());
    }

    if failed == 0 { 0 } else { 1 }
}

async fn run_vnc_session_check(
    name: &str,
    host: &str,
    port: u16,
    vnc_pass: &str,
    duration: Duration,
    send_input_and_clip: bool,
) -> CheckResult {
    let t0 = Instant::now();
    let mut cfg = ConnectionConfig::new(
        host.to_string(),
        port,
        None,
        Some(vnc_pass.to_string()),
    );
    cfg.quality = QualityProfile::Auto;
    cfg.virtual_display = false;
    cfg.high_performance = false;

    let (session, mut rx) = RfbSession::connect(cfg);

    let mut connected_name: Option<String> = None;
    let mut dims = (0u32, 0u32);
    let mut frames = 0u64;
    let mut non_black_pixels = 0usize;
    let mut last_encoding = String::from("RFB");
    let mut error: Option<String> = None;
    let mut sent_inputs = false;

    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(rem.min(Duration::from_millis(250)), rx.recv()).await {
            Ok(Some(RfbEvent::Connected {
                desktop_name,
                width,
                height,
                ..
            })) => {
                connected_name = Some(desktop_name);
                dims = (width, height);
            }
            Ok(Some(RfbEvent::Stats(stats))) => {
                last_encoding = stats.encoding.to_string();
            }
            Ok(Some(RfbEvent::FrameUpdated)) => {
                frames += 1;
                let delta = session.pull_delta();
                if delta.fb_width > 0 && delta.fb_height > 0 {
                    dims = (delta.fb_width, delta.fb_height);
                }
                for tile in &delta.dirty_tiles {
                    non_black_pixels += tile
                        .bgra
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .step_by(64)
                        .filter(|px| px[0] != 0 || px[1] != 0 || px[2] != 0)
                        .count();
                }
                if send_input_and_clip && !sent_inputs {
                    session.send_pointer(320, 240, 0);
                    session.send_key(0x0061, true);
                    session.send_key(0x0061, false);
                    session.send_clipboard("blick-docker-clipboard".to_string());
                    sent_inputs = true;
                }
                if frames >= 3 && non_black_pixels > 0 && (!send_input_and_clip || sent_inputs) {
                    break;
                }
            }
            Ok(Some(RfbEvent::DesktopResized { width, height })) => {
                dims = (width, height);
            }
            Ok(Some(RfbEvent::Error(msg))) => {
                error = Some(msg);
                break;
            }
            Ok(Some(RfbEvent::Disconnected)) => {
                error = Some("unexpected disconnect".into());
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => {
                error = Some("event channel closed early".into());
                break;
            }
            Err(_) => {}
        }
    }

    session.disconnect();
    let elapsed_ms = t0.elapsed().as_millis() as u64;

    if let Some(err) = error {
        return CheckResult {
            name: name.to_string(),
            passed: false,
            elapsed_ms,
            detail: format!("error={err}"),
        };
    }

    let passed = connected_name.is_some()
        && dims.0 > 0
        && dims.1 > 0
        && frames >= 1
        && non_black_pixels > 0
        && last_encoding != "Init"
        && last_encoding != "RFB";
    CheckResult {
        name: name.to_string(),
        passed,
        elapsed_ms,
        detail: format!(
            "desktop={:?} {}x{} frames={} enc={} non_black_samples={}",
            connected_name.unwrap_or_default(),
            dims.0,
            dims.1,
            frames,
            last_encoding,
            non_black_pixels
        ),
    }
}

async fn check_vnc_direct(env: &DockerLabEnv) -> CheckResult {
    run_vnc_session_check(
        "vnc_direct_tigervnc",
        "127.0.0.1",
        env.vnc_direct_port,
        &env.vnc_pass,
        Duration::from_secs(6),
        true,
    )
    .await
}

async fn check_ssh_tofu_and_sftp(env: &DockerLabEnv) -> CheckResult {
    let t0 = Instant::now();
    let step = async {
        // 1. First connect using Ed25519 key -> learns unseen bastion host key via TOFU
        let cfg_key = SshConnectConfig::new("127.0.0.1", env.ssh_bastion_port, &env.user, None)
            .with_known_hosts_path(&env.known_hosts)
            .with_identity_file(&env.client_key);
        let mut sftp = SftpClient::connect(&cfg_key)
            .await
            .map_err(|e| format!("key-auth TOFU connect failed: {e}"))?;

        let home = sftp
            .realpath(".")
            .await
            .map_err(|e| format!("realpath failed: {e}"))?;
        let work_dir = format!("{home}/probe-work");
        let entries = sftp
            .list_dir(&work_dir)
            .await
            .map_err(|e| format!("list_dir failed: {e}"))?;
        if !entries.iter().any(|e| e.name == "seed.txt" && !e.is_dir) {
            return Err("seed.txt missing in remote probe-work directory".into());
        }

        // Verify seed download
        let tmp_dir = std::env::temp_dir().join(format!("blick-sftp-probe-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).map_err(|e| format!("mkdir temp failed: {e}"))?;

        let seed_local = tmp_dir.join("seed.txt");
        sftp.download_file(&format!("{work_dir}/seed.txt"), &seed_local)
            .await
            .map_err(|e| format!("seed download failed: {e}"))?;
        let seed_body =
            fs::read_to_string(&seed_local).map_err(|e| format!("read seed failed: {e}"))?;
        if seed_body != "BLICK_DOCKER_SEED_OK\n" {
            let _ = fs::remove_dir_all(&tmp_dir);
            return Err(format!("unexpected seed content: {seed_body:?}"));
        }

        // Upload 96 KiB deterministic payload and download back byte-for-byte
        let payload: Vec<u8> = (0..(96 * 1024))
            .map(|i| ((i * 37 + 13) & 0xff) as u8)
            .collect();
        let up_local = tmp_dir.join("upload-96k.bin");
        let down_local = tmp_dir.join("download-96k.bin");
        fs::write(&up_local, &payload).map_err(|e| format!("write payload failed: {e}"))?;
        let remote_bin = format!("{work_dir}/roundtrip-96k.bin");
        let uploaded = sftp
            .upload_file(&up_local, &remote_bin)
            .await
            .map_err(|e| format!("upload failed: {e}"))?;
        let downloaded = sftp
            .download_file(&remote_bin, &down_local)
            .await
            .map_err(|e| format!("download failed: {e}"))?;
        let fetched = fs::read(&down_local).map_err(|e| format!("read download failed: {e}"))?;
        let _ = fs::remove_dir_all(&tmp_dir);
        if uploaded != payload.len() as u64
            || downloaded != payload.len() as u64
            || fetched != payload
        {
            return Err(format!(
                "96 KiB roundtrip mismatch (up={uploaded} down={downloaded})"
            ));
        }
        drop(sftp);

        // 2. Second connect using password auth against the now-learned known_hosts entry
        let cfg_pass = SshConnectConfig::new(
            "127.0.0.1",
            env.ssh_bastion_port,
            &env.user,
            Some(env.ssh_pass.clone()),
        )
        .with_known_hosts_path(&env.known_hosts)
        .with_identity_file(PathBuf::from("/nonexistent-key-forces-password"));
        let mut sftp_pass = SftpClient::connect(&cfg_pass)
            .await
            .map_err(|e| format!("password-auth known_hosts match failed: {e}"))?;
        let _ = sftp_pass
            .realpath(".")
            .await
            .map_err(|e| format!("password-auth realpath failed: {e}"))?;

        Ok::<String, String>(format!(
            "tofu+key+pass ok, home={home}, 96KiB SFTP byte_match=true"
        ))
    }
    .await;

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    match step {
        Ok(detail) => CheckResult {
            name: "ssh_tofu_and_sftp_v3".into(),
            passed: true,
            elapsed_ms,
            detail,
        },
        Err(err) => CheckResult {
            name: "ssh_tofu_and_sftp_v3".into(),
            passed: false,
            elapsed_ms,
            detail: err,
        },
    }
}

async fn check_ssh_agent_auth(env: &DockerLabEnv) -> CheckResult {
    let t0 = Instant::now();
    let Some(ref sock) = env.agent_sock else {
        return CheckResult {
            name: "ssh_agent_auth".into(),
            passed: true,
            elapsed_ms: 0,
            detail: "skipped (no BLICK_DOCKER_AGENT_SOCK on this platform)".into(),
        };
    };

    // Pass NO password and a nonexistent identity_file so authentication MUST succeed via ssh-agent.
    let cfg = SshConnectConfig::new("127.0.0.1", env.ssh_bastion_port, &env.user, None)
        .with_known_hosts_path(&env.known_hosts)
        .with_identity_file(PathBuf::from("/nonexistent-key-forces-agent"))
        .with_agent_socket(sock);

    match SftpClient::connect(&cfg).await {
        Ok(mut sftp) => match sftp.realpath(".").await {
            Ok(home) => CheckResult {
                name: "ssh_agent_auth".into(),
                passed: true,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                detail: format!("passphrase-protected key signed via ssh-agent (home={home})"),
            },
            Err(err) => CheckResult {
                name: "ssh_agent_auth".into(),
                passed: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                detail: format!("connected via agent but realpath failed: {err}"),
            },
        },
        Err(err) => CheckResult {
            name: "ssh_agent_auth".into(),
            passed: false,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            detail: format!("ssh-agent auth failed: {err}"),
        },
    }
}

async fn check_netem_sftp_pipeline(env: &DockerLabEnv) -> CheckResult {
    let t0 = Instant::now();
    let step = async {
        let cfg = SshConnectConfig::new("127.0.0.1", env.ssh_netem_port, &env.user, None)
            .with_known_hosts_path(&env.known_hosts)
            .with_identity_file(&env.client_key);
        let mut sftp = SftpClient::connect(&cfg)
            .await
            .map_err(|e| format!("netem SFTP connect failed: {e}"))?;
        let home = sftp
            .realpath(".")
            .await
            .map_err(|e| format!("netem realpath failed: {e}"))?;
        let remote_path = format!("{home}/probe-work/netem-512k.bin");

        let size = 512 * 1024usize;
        let payload: Vec<u8> = (0..size).map(|i| ((i * 73 + 19) & 0xff) as u8).collect();
        let tmp_dir =
            std::env::temp_dir().join(format!("blick-netem-sftp-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).map_err(|e| format!("mkdir failed: {e}"))?;
        let up_local = tmp_dir.join("up.bin");
        let down_local = tmp_dir.join("down.bin");
        fs::write(&up_local, &payload).map_err(|e| format!("write failed: {e}"))?;

        let t_up = Instant::now();
        let up_bytes = sftp
            .upload_file(&up_local, &remote_path)
            .await
            .map_err(|e| format!("netem upload failed: {e}"))?;
        let up_ms = t_up.elapsed().as_millis().max(1) as u64;

        let t_down = Instant::now();
        let down_bytes = sftp
            .download_file(&remote_path, &down_local)
            .await
            .map_err(|e| format!("netem download failed: {e}"))?;
        let down_ms = t_down.elapsed().as_millis().max(1) as u64;

        let fetched = fs::read(&down_local).map_err(|e| format!("read failed: {e}"))?;
        let _ = fs::remove_dir_all(&tmp_dir);
        if up_bytes != size as u64 || down_bytes != size as u64 || fetched != payload {
            return Err(format!(
                "512 KiB netem roundtrip mismatch (up={up_bytes} down={down_bytes})"
            ));
        }
        let up_kbs = (size as u64 * 1000) / (up_ms * 1024);
        let down_kbs = (size as u64 * 1000) / (down_ms * 1024);
        Ok::<String, String>(format!(
            "512KiB up={up_ms}ms ({up_kbs} KiB/s) down={down_ms}ms ({down_kbs} KiB/s) byte_match=true"
        ))
    }
    .await;

    let elapsed_ms = t0.elapsed().as_millis() as u64;
    match step {
        Ok(detail) => CheckResult {
            name: "netem_sftp_pipelined".into(),
            passed: true,
            elapsed_ms,
            detail,
        },
        Err(err) => CheckResult {
            name: "netem_sftp_pipelined".into(),
            passed: false,
            elapsed_ms,
            detail: err,
        },
    }
}

async fn check_ssh_mitm_refusal(env: &DockerLabEnv) -> CheckResult {
    let t0 = Instant::now();
    let cfg = SshConnectConfig::new(
        "127.0.0.1",
        env.ssh_mitm_port,
        &env.user,
        Some(env.ssh_pass.clone()),
    )
    .with_known_hosts_path(&env.known_hosts)
    .with_identity_file(&env.client_key);

    let res = SftpClient::connect(&cfg).await;
    let elapsed_ms = t0.elapsed().as_millis() as u64;
    match res {
        Ok(_) => CheckResult {
            name: "ssh_mitm_key_refusal".into(),
            passed: false,
            elapsed_ms,
            detail: "SECURITY FAILURE: connected despite mismatched known_hosts key".into(),
        },
        Err(err) => {
            let msg = err.to_string();
            let rejected_mismatch =
                msg.contains("host key changed") || msg.contains("refusing connection");
            CheckResult {
                name: "ssh_mitm_key_refusal".into(),
                passed: rejected_mismatch,
                elapsed_ms,
                detail: if rejected_mismatch {
                    "rejected mismatched host key before auth".into()
                } else {
                    format!("failed with unexpected error: {msg}")
                },
            }
        }
    }
}

async fn check_rfb_over_ssh_tunnel(env: &DockerLabEnv) -> CheckResult {
    let t0 = Instant::now();
    let ssh_cfg = SshConnectConfig::new("127.0.0.1", env.ssh_bastion_port, &env.user, None)
        .with_known_hosts_path(&env.known_hosts)
        .with_identity_file(&env.client_key);

    let tunnel = match SshTunnel::start(ssh_cfg, "vnc-isolated".to_string(), 5900).await {
        Ok(t) => t,
        Err(err) => {
            return CheckResult {
                name: "rfb_over_ssh_tunnel".into(),
                passed: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                detail: format!("failed to start SSH tunnel: {err}"),
            };
        }
    };

    let mut res = run_vnc_session_check(
        "rfb_over_ssh_tunnel",
        "127.0.0.1",
        tunnel.local_port(),
        &env.vnc_pass,
        Duration::from_secs(7),
        false,
    )
    .await;
    res.elapsed_ms = t0.elapsed().as_millis() as u64;
    drop(tunnel);
    res
}

async fn check_netem_rfb(env: &DockerLabEnv) -> CheckResult {
    if env.mac_relay_active {
        // When invoked with `--mac-relay`, verify raw TCP reachability through the netem relay
        // without requiring Mac credentials in Docker env.
        let t0 = Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::TcpStream::connect(("127.0.0.1", env.vnc_netem_port)),
        )
        .await;
        let elapsed_ms = t0.elapsed().as_millis() as u64;
        return match res {
            Ok(Ok(_)) => CheckResult {
                name: "netem_degraded_rfb".into(),
                passed: true,
                elapsed_ms,
                detail: format!("mac-relay reachable through tc netem on port {}", env.vnc_netem_port),
            },
            Ok(Err(e)) => CheckResult {
                name: "netem_degraded_rfb".into(),
                passed: false,
                elapsed_ms,
                detail: format!("mac-relay connect failed: {e}"),
            },
            Err(_) => CheckResult {
                name: "netem_degraded_rfb".into(),
                passed: false,
                elapsed_ms,
                detail: "mac-relay connect timed out".into(),
            },
        };
    }

    run_vnc_session_check(
        "netem_degraded_rfb",
        "127.0.0.1",
        env.vnc_netem_port,
        &env.vnc_pass,
        Duration::from_secs(8),
        true,
    )
    .await
}

async fn check_wol_delivery(env: &DockerLabEnv) -> CheckResult {
    let t0 = Instant::now();
    let target_mac_str = "aa:bb:cc:dd:ee:ff";
    let mac = match parse_mac_address(target_mac_str) {
        Ok(m) => m,
        Err(e) => {
            return CheckResult {
                name: "wol_magic_packet".into(),
                passed: false,
                elapsed_ms: 0,
                detail: e.to_string(),
            };
        }
    };

    // Send 3 packets spaced 50ms apart to avoid any transient UDP drop on container bridge init.
    for _ in 0..3 {
        if let Err(err) = send_wol_packet(mac, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)), env.wol_port)
        {
            return CheckResult {
                name: "wol_magic_packet".into(),
                passed: false,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                detail: format!("send_wol_packet failed: {err}"),
            };
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(&env.wol_log)
            && contents.lines().any(|l| l.trim().eq_ignore_ascii_case(target_mac_str))
        {
            return CheckResult {
                name: "wol_magic_packet".into(),
                passed: true,
                elapsed_ms: t0.elapsed().as_millis() as u64,
                detail: format!("102-byte magic packet verified for {target_mac_str}"),
            };
        }
        tokio::time::sleep(Duration::from_millis(80)).await;
    }

    CheckResult {
        name: "wol_magic_packet".into(),
        passed: false,
        elapsed_ms: t0.elapsed().as_millis() as u64,
        detail: format!("timed out waiting for magic packet in {}", env.wol_log.display()),
    }
}
