//! Native Rust SSH transport and ephemeral loopback TCP tunnel (`direct-tcpip`) powered by `russh`.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use russh::client::{self, AuthResult, Handle, Handler, KeyboardInteractiveAuthResponse};
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::{AgentClient, AgentStream};
use russh::keys::{HashAlg, PublicKeyOrCertificate, load_secret_key};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;
use tokio::sync::{mpsc, watch};
use tracing::{debug, info, warn};
use zeroize::Zeroize;

use crate::NetError;

const SSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(6);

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
    /// Optional explicit `known_hosts` file path (defaults to `~/.ssh/known_hosts`).
    pub known_hosts_path: Option<PathBuf>,
    /// Optional explicit private key file to use instead of probing `~/.ssh/`.
    pub identity_file: Option<PathBuf>,
    /// Optional explicit SSH agent socket path (Unix) to authenticate with.
    pub agent_socket: Option<PathBuf>,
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
            known_hosts_path: None,
            identity_file: None,
            agent_socket: None,
        }
    }

    pub fn with_known_hosts_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.known_hosts_path = Some(path.into());
        self
    }

    pub fn with_identity_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.identity_file = Some(path.into());
        self
    }

    pub fn with_agent_socket(mut self, path: impl Into<PathBuf>) -> Self {
        self.agent_socket = Some(path.into());
        self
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
    known_hosts_path: Option<PathBuf>,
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
        let known_hosts_path = self.known_hosts_path.clone();
        let fp = pubkey.fingerprint(HashAlg::Sha256).to_string();

        // Check known_hosts (TOFU: accept matching key, learn unseen key, reject changed key).
        let check = tokio::task::spawn_blocking(move || {
            if !is_safe_known_hosts_token(&host) {
                return Err(format!(
                    "SSH host {host:?} contains invalid characters for known_hosts verification"
                ));
            }
            let check_res = match &known_hosts_path {
                Some(path) => {
                    russh::keys::known_hosts::check_known_hosts_path(&host, port, &pubkey, path)
                }
                None => russh::keys::known_hosts::check_known_hosts(&host, port, &pubkey),
            };
            let learn = || match &known_hosts_path {
                Some(path) => {
                    let _ = russh::keys::known_hosts::learn_known_hosts_path(
                        &host, port, &pubkey, path,
                    );
                }
                None => {
                    let _ = russh::keys::known_hosts::learn_known_hosts(&host, port, &pubkey);
                }
            };
            match check_res {
                Ok(true) => Ok(true),
                Ok(false) => {
                    // First connection to this host: record in known_hosts.
                    learn();
                    Ok(true)
                }
                Err(russh::keys::Error::KeyChanged { line }) => Err(format!(
                    "SSH host key changed for {host}:{port} (known_hosts line {line}, fingerprint {fp}) — refusing connection"
                )),
                Err(russh::keys::Error::IO(ref io_err))
                    if io_err.kind() == std::io::ErrorKind::NotFound =>
                {
                    // known_hosts does not exist yet: learn first key via TOFU.
                    learn();
                    Ok(true)
                }
                Err(err) => Err(format!(
                    "SSH known_hosts verification failed for {host}:{port} ({err}) — refusing connection"
                )),
            }
        })
        .await
        .map_err(|e| SshHandlerError(format!("host key check failed: {e}")))?;

        check.map_err(SshHandlerError)
    }
}

fn is_safe_known_hosts_token(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 255
        && !host
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b',' | b'#' | b'*' | b'?' | b'!'))
}

/// Race all resolved IP addresses (IPv4 first with 25 ms Happy Eyeballs stagger) so dead
/// mDNS IPv6 link-local addresses never stall SSH/SFTP connects.
async fn connect_tcp_happy_eyeballs(addr: &str) -> std::io::Result<TcpStream> {
    let mut addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(addr).await?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AddrNotAvailable,
            format!("no addresses resolved for {addr}"),
        ));
    }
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
            let _ = tx_c.send(TcpStream::connect(sock_addr).await).await;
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
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "all SSH connect attempts failed")
    }))
}

async fn try_agent_identities<S>(
    handle: &mut Handle<BlickSshHandler>,
    username: &str,
    mut agent: AgentClient<S>,
) -> bool
where
    S: AgentStream + AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let Ok(identities) = agent.request_identities().await else {
        return false;
    };
    if identities.is_empty() {
        return false;
    }
    let rsa_hash = handle
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten();
    for identity in identities {
        let key = match identity {
            AgentIdentity::PublicKey { key, .. } => key,
            AgentIdentity::Certificate { certificate, .. } => certificate.public_key().clone().into(),
        };
        let hash_alg = if key.algorithm().is_rsa() {
            rsa_hash
        } else {
            None
        };
        if let Ok(AuthResult::Success) = handle
            .authenticate_publickey_with(username, key, hash_alg, &mut agent)
            .await
        {
            debug!("Authenticated SSH via ssh-agent");
            return true;
        }
    }
    false
}

async fn try_authenticate_with_agent(
    handle: &mut Handle<BlickSshHandler>,
    cfg: &SshConnectConfig,
) -> bool {
    let agent_timeout = Duration::from_millis(500);
    #[cfg(unix)]
    {
        if let Some(ref sock) = cfg.agent_socket {
            if let Ok(Ok(agent)) =
                tokio::time::timeout(agent_timeout, AgentClient::connect_uds(sock)).await
            {
                return try_agent_identities(handle, &cfg.username, agent).await;
            }
            return false;
        }
        if let Ok(Ok(agent)) = tokio::time::timeout(agent_timeout, AgentClient::connect_env()).await
        {
            return try_agent_identities(handle, &cfg.username, agent).await;
        }
        false
    }
    #[cfg(windows)]
    {
        if let Ok(Ok(agent)) = tokio::time::timeout(
            agent_timeout,
            AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent"),
        )
        .await
            && try_agent_identities(handle, &cfg.username, agent).await
        {
            return true;
        }
        if let Ok(Ok(agent)) =
            tokio::time::timeout(agent_timeout, AgentClient::connect_pageant()).await
            && try_agent_identities(handle, &cfg.username, agent).await
        {
            return true;
        }
        false
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (handle, cfg, agent_timeout);
        false
    }
}

/// Connect and authenticate an SSH client session (tries ssh-agent -> local keys -> password -> keyboard-interactive).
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
        known_hosts_path: cfg.known_hosts_path.clone(),
    };

    let addr = format!("{}:{}", cfg.host, cfg.port);
    let tcp = tokio::time::timeout(SSH_CONNECT_TIMEOUT, connect_tcp_happy_eyeballs(&addr))
        .await
        .map_err(|_| {
            NetError::Ssh(format!(
                "Timed out connecting to SSH on {addr}. Enable \"Remote Login\" in macOS System Settings → General → Sharing (and allow SSH in Firewall) to use SFTP File Transfer."
            ))
        })?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::ConnectionRefused {
                NetError::Ssh(format!(
                    "SSH connection refused on {addr}. Enable \"Remote Login\" in macOS System Settings → General → Sharing to use SFTP File Transfer."
                ))
            } else {
                NetError::Ssh(format!("SSH connect failed to {addr}: {e}"))
            }
        })?;

    let mut handle = tokio::time::timeout(
        SSH_CONNECT_TIMEOUT,
        client::connect_stream(russh_cfg, tcp, handler),
    )
    .await
    .map_err(|_| NetError::Ssh(format!("SSH handshake timed out with {addr}")))?
    .map_err(|e| NetError::Ssh(e.to_string()))?;

    // 0. Try SSH agent (explicit socket, SSH_AUTH_SOCK on Unix, or OpenSSH Agent / Pageant on Windows)
    // unless an explicit identity_file was supplied without an agent socket.
    if (cfg.agent_socket.is_some() || cfg.identity_file.is_none())
        && try_authenticate_with_agent(&mut handle, cfg).await
    {
        return Ok(handle);
    }

    // 1. Try explicit identity file or default unencrypted private keys from ~/.ssh/
    let key_candidates: Vec<PathBuf> = if let Some(ref explicit) = cfg.identity_file {
        vec![explicit.clone()]
    } else if let Some(ssh_dir) = dirs::home_dir().map(|h| h.join(".ssh")) {
        ["id_ed25519", "id_ecdsa", "id_rsa"]
            .into_iter()
            .map(|name| ssh_dir.join(name))
            .collect()
    } else {
        Vec::new()
    };
    for path in key_candidates {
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
                debug!(key = %path.display(), "Authenticated SSH with private key");
                return Ok(handle);
            }
        }
    }

    // 2. Try password authentication, then keyboard-interactive (macOS sshd default via PAM)
    if let Some(ref password) = cfg.password
        && !password.is_empty()
    {
        if let Ok(AuthResult::Success) = handle.authenticate_password(&cfg.username, password).await
        {
            debug!("Authenticated SSH with password");
            return Ok(handle);
        }

        if let Ok(mut resp) = handle
            .authenticate_keyboard_interactive_start(&cfg.username, None)
            .await
        {
            for _ in 0..4 {
                match resp {
                    KeyboardInteractiveAuthResponse::Success => {
                        debug!("Authenticated SSH with keyboard-interactive (PAM)");
                        return Ok(handle);
                    }
                    KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                        // Only answer non-echoing password prompts (never send passwords into
                        // echoing prompts that could be logged by a remote PAM module).
                        if prompts.len() > 2 || prompts.iter().any(|p| p.echo) {
                            break;
                        }
                        let mut answers: Vec<String> =
                            prompts.iter().map(|_| password.clone()).collect();
                        let res = handle
                            .authenticate_keyboard_interactive_respond(answers.clone())
                            .await;
                        for a in &mut answers {
                            a.zeroize();
                        }
                        match res {
                            Ok(next) => resp = next,
                            Err(_) => break,
                        }
                    }
                    KeyboardInteractiveAuthResponse::Failure { .. } => break,
                }
            }
        }
    }

    Err(NetError::Ssh(format!(
        "SSH authentication failed for {}@{}:{} (tried ~/.ssh keys, password, and keyboard-interactive)",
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
