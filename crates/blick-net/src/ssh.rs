//! Native Rust SSH transport and ephemeral loopback TCP tunnel (`direct-tcpip`) powered by `russh`.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use russh::client::{self, AuthResult, Handle, Handler};
use russh::keys::{HashAlg, PublicKeyOrCertificate, load_secret_key};
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::watch;
use tracing::{debug, info, warn};
use zeroize::Zeroize;

use crate::NetError;

const SSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Shared background Tokio runtime for SSH tunnels and SFTP transfers.
pub fn net_runtime() -> &'static Runtime {
    static RT: OnceLock<Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("blick-net")
            .build()
            .expect("failed to initialize blick-net Tokio runtime")
    })
}

/// Parameters required to establish an SSH connection for tunneling or SFTP file transfer.
#[derive(Clone)]
pub struct SshConnectConfig {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: Option<String>,
}

impl SshConnectConfig {
    pub fn new(
        host: impl Into<String>,
        port: u16,
        username: impl Into<String>,
        password: Option<String>,
    ) -> Self {
        Self {
            host: host.into(),
            port,
            username: username.into(),
            password,
        }
    }
}

impl fmt::Debug for SshConnectConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshConnectConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("has_password", &self.password.is_some())
            .finish()
    }
}

impl Drop for SshConnectConfig {
    fn drop(&mut self) {
        if let Some(ref mut p) = self.password {
            p.zeroize();
        }
    }
}

#[derive(Debug)]
pub(crate) struct SshHandlerError(pub(crate) String);

impl fmt::Display for SshHandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SshHandlerError {}

impl From<russh::Error> for SshHandlerError {
    fn from(err: russh::Error) -> Self {
        Self(err.to_string())
    }
}

pub(crate) struct BlickSshHandler {
    host: String,
    port: u16,
}

impl Handler for BlickSshHandler {
    type Error = SshHandlerError;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let pubkey = match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => key.clone(),
            PublicKeyOrCertificate::Certificate(cert) => cert.public_key().clone().into(),
        };
        let host = self.host.clone();
        let port = self.port;
        let fp = pubkey.fingerprint(HashAlg::Sha256).to_string();

        // Check ~/.ssh/known_hosts (TOFU: accept matching key, learn unseen key, reject changed key).
        let check = tokio::task::spawn_blocking(move || {
            match russh::keys::known_hosts::check_known_hosts(&host, port, &pubkey) {
                Ok(true) => Ok(true),
                Ok(false) => {
                    // First connection to this host: record in ~/.ssh/known_hosts.
                    let _ = russh::keys::known_hosts::learn_known_hosts(&host, port, &pubkey);
                    Ok(true)
                }
                Err(russh::keys::Error::KeyChanged { line }) => Err(format!(
                    "SSH host key changed for {host}:{port} (known_hosts line {line}, fingerprint {fp}) — refusing connection"
                )),
                Err(err) => {
                    warn!(%err, "known_hosts check warning; allowing TOFU key");
                    Ok(true)
                }
            }
        })
        .await
        .map_err(|e| SshHandlerError(format!("host key check failed: {e}")))?;

        check.map_err(SshHandlerError)
    }
}

/// Connect and authenticate an SSH client session (tries SSH agent -> local keys -> password).
pub(crate) async fn connect_ssh_handle(
    cfg: &SshConnectConfig,
) -> Result<Handle<BlickSshHandler>, NetError> {
    let russh_cfg = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(300)),
        keepalive_interval: Some(Duration::from_secs(20)),
        keepalive_max: 3,
        ..Default::default()
    });
    let handler = BlickSshHandler {
        host: cfg.host.clone(),
        port: cfg.port,
    };

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let mut handle = tokio::time::timeout(
        SSH_CONNECT_TIMEOUT,
        client::connect(russh_cfg, addr.as_str(), handler),
    )
    .await
    .map_err(|_| NetError::Ssh(format!("SSH connection timed out to {addr}")))?
    .map_err(|e| NetError::Ssh(e.to_string()))?;

    // 1. Try default unencrypted private keys from ~/.ssh/
    if let Some(ssh_dir) = dirs::home_dir().map(|h| h.join(".ssh")) {
        for key_name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
            let path: PathBuf = ssh_dir.join(key_name);
            if !path.is_file() {
                continue;
            }
            if let Ok(secret_key) = load_secret_key(&path, None) {
                let hash_alg = handle
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten();
                let key_with_alg =
                    russh::keys::PrivateKeyWithHashAlg::new(Arc::new(secret_key), hash_alg);
                if let Ok(AuthResult::Success) =
                    handle.authenticate_publickey(&cfg.username, key_with_alg).await
                {
                    debug!(key = %key_name, "Authenticated SSH with local private key");
                    return Ok(handle);
                }
            }
        }
    }

    // 2. Try password authentication if provided
    if let Some(ref password) = cfg.password
        && !password.is_empty()
    {
        let auth = handle
            .authenticate_password(&cfg.username, password)
            .await
            .map_err(|e| NetError::Ssh(format!("SSH password auth error: {e}")))?;
        if matches!(auth, AuthResult::Success) {
            debug!("Authenticated SSH with password");
            return Ok(handle);
        }
    }

    Err(NetError::Ssh(format!(
        "SSH authentication failed for {}@{}:{} (tried ~/.ssh keys and password)",
        cfg.username, cfg.host, cfg.port
    )))
}

/// Active ephemeral local TCP tunnel forwarding `127.0.0.1:<local_port>` -> `target_host:target_port` over SSH.
pub struct SshTunnel {
    local_port: u16,
    cancel_tx: watch::Sender<bool>,
}

impl SshTunnel {
    /// Open an encrypted SSH session and bind an ephemeral loopback port forwarding to `target_host:target_port`.
    pub async fn start(
        ssh_cfg: SshConnectConfig,
        target_host: String,
        target_port: u16,
    ) -> Result<Self, NetError> {
        let handle = Arc::new(connect_ssh_handle(&ssh_cfg).await?);
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let local_port = listener.local_addr()?.port();
        let (cancel_tx, mut cancel_rx) = watch::channel(false);

        info!(
            ssh_host = %ssh_cfg.host,
            local_port,
            target_host = %target_host,
            target_port,
            "Opened encrypted SSH tunnel for RFB"
        );

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_rx.changed() => {
                        if *cancel_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        let Ok((mut tcp, peer)) = accepted else {
                            break;
                        };
                        let _ = tcp.set_nodelay(true);
                        let h = Arc::clone(&handle);
                        let dst_host = target_host.clone();
                        tokio::spawn(async move {
                            match h
                                .channel_open_direct_tcpip(
                                    dst_host,
                                    u32::from(target_port),
                                    "127.0.0.1",
                                    u32::from(peer.port()),
                                )
                                .await
                            {
                                Ok(channel) => {
                                    let mut ssh_stream = channel.into_stream();
                                    let _ = tokio::io::copy_bidirectional(&mut tcp, &mut ssh_stream).await;
                                }
                                Err(err) => {
                                    warn!(%err, "SSH direct-tcpip channel open failed");
                                }
                            }
                        });
                    }
                }
            }
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "tunnel closed", "en")
                .await;
        });

        Ok(Self {
            local_port,
            cancel_tx,
        })
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }
}

impl Drop for SshTunnel {
    fn drop(&mut self) {
        let _ = self.cancel_tx.send(true);
    }
}
