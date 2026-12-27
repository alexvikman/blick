//! Pure-Rust SFTP v3 client over `russh` for browsing, uploading, and downloading files to remote Macs.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

use russh::client::Handle;
use russh::ChannelStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::NetError;
use crate::ssh::{BlickSshHandler, SshConnectConfig, connect_ssh_handle};

const SSH_FXP_INIT: u8 = 1;
const SSH_FXP_VERSION: u8 = 2;
const SSH_FXP_OPEN: u8 = 3;
const SSH_FXP_CLOSE: u8 = 4;
const SSH_FXP_READ: u8 = 5;
const SSH_FXP_WRITE: u8 = 6;
const SSH_FXP_OPENDIR: u8 = 11;
const SSH_FXP_READDIR: u8 = 12;
const SSH_FXP_REALPATH: u8 = 16;
const SSH_FXP_STATUS: u8 = 101;
const SSH_FXP_HANDLE: u8 = 102;
const SSH_FXP_DATA: u8 = 103;
const SSH_FXP_NAME: u8 = 104;

const SSH_FX_OK: u32 = 0;
const SSH_FX_EOF: u32 = 1;

const SSH_FXF_READ: u32 = 0x01;
const SSH_FXF_WRITE: u32 = 0x02;
const SSH_FXF_CREAT: u32 = 0x08;
const SSH_FXF_TRUNC: u32 = 0x10;

const ATTR_SIZE: u32 = 0x01;
const ATTR_UIDGID: u32 = 0x02;
const ATTR_PERMS: u32 = 0x04;
const ATTR_ACMODTIME: u32 = 0x08;
const ATTR_EXTENDED: u32 = 0x8000_0000;

const CHUNK_SIZE: usize = 32 * 1024;
const PIPELINE_DEPTH: usize = 12;
const MAX_PACKET_BYTES: usize = 4 * 1024 * 1024;
const MAX_DIR_ENTRIES: usize = 20_000;

/// A single remote file or directory returned by SFTP `READDIR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SftpEntry {
    pub name: String,
    pub full_path: String,
    pub size: u64,
    pub is_dir: bool,
}

/// Interactive SFTP v3 session over an authenticated `russh` connection.
pub struct SftpClient {
    _handle: Handle<BlickSshHandler>,
    stream: ChannelStream<russh::client::Msg>,
    next_id: u32,
}

impl SftpClient {
    /// Connect to a remote Mac over SSH and start the SFTP v3 subsystem.
    pub async fn connect(cfg: &SshConnectConfig) -> Result<Self, NetError> {
        let handle = connect_ssh_handle(cfg).await?;
        let channel = handle
            .channel_open_session()
            .await
            .map_err(|e| NetError::Sftp(format!("failed to open SSH session channel: {e}")))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| NetError::Sftp(format!("failed to start SFTP subsystem: {e}")))?;

        let mut client = Self {
            _handle: handle,
            stream: channel.into_stream(),
            next_id: 1,
        };

        // Send SSH_FXP_INIT (version 3)
        let mut init = Vec::with_capacity(5);
        init.push(SSH_FXP_INIT);
        init.extend_from_slice(&3u32.to_be_bytes());
        client.write_packet(&init).await?;

        let (pkt_type, _) = client.read_packet().await?;
        if pkt_type != SSH_FXP_VERSION {
            return Err(NetError::Sftp(format!(
                "expected SFTP VERSION packet, got {pkt_type}"
            )));
        }

        Ok(client)
    }

    /// Resolve a remote path (e.g. `"."` for the user's home directory).
    pub async fn realpath(&mut self, path: &str) -> Result<String, NetError> {
        let id = self.alloc_id();
        let mut pkt = Vec::new();
        pkt.push(SSH_FXP_REALPATH);
        pkt.extend_from_slice(&id.to_be_bytes());
        put_str(&mut pkt, path);
        self.write_packet(&pkt).await?;

        let (ty, body) = self.read_packet().await?;
        if ty != SSH_FXP_NAME {
            return Err(parse_status_err(ty, &body));
        }
        let mut cur = Cursor::new(&body);
        let _resp_id = cur.read_u32()?;
        let count = cur.read_u32()?;
        if count == 0 {
            return Err(NetError::Sftp("empty realpath response".to_string()));
        }
        cur.read_string()
    }

    /// List entries inside a remote directory (sorted directories first, alphabetically).
    pub async fn list_dir(&mut self, dir_path: &str) -> Result<Vec<SftpEntry>, NetError> {
        let id = self.alloc_id();
        let mut open = Vec::new();
        open.push(SSH_FXP_OPENDIR);
        open.extend_from_slice(&id.to_be_bytes());
        put_str(&mut open, dir_path);
        self.write_packet(&open).await?;

        let (ty, body) = self.read_packet().await?;
        if ty != SSH_FXP_HANDLE {
            return Err(parse_status_err(ty, &body));
        }
        let mut cur = Cursor::new(&body);
        let _resp_id = cur.read_u32()?;
        let dir_handle = cur.read_bytes()?;

        let mut entries = Vec::new();
        loop {
            let rid = self.alloc_id();
            let mut req = Vec::new();
            req.push(SSH_FXP_READDIR);
            req.extend_from_slice(&rid.to_be_bytes());
            put_bytes(&mut req, &dir_handle);
            self.write_packet(&req).await?;

            let (rty, rbody) = self.read_packet().await?;
            match rty {
                SSH_FXP_NAME => {
                    let mut c = Cursor::new(&rbody);
                    let _id = c.read_u32()?;
                    let count = c.read_u32()?;
                    for _ in 0..count {
                        let name = c.read_string()?;
                        let _longname = c.read_string()?;
                        let (size, is_dir) = c.read_attrs()?;
                        if !is_safe_sftp_entry_name(&name) {
                            continue;
                        }
                        if entries.len() >= MAX_DIR_ENTRIES {
                            break;
                        }
                        let full_path = join_remote(dir_path, &name);
                        entries.push(SftpEntry {
                            name,
                            full_path,
                            size,
                            is_dir,
                        });
                    }
                    if entries.len() >= MAX_DIR_ENTRIES {
                        break;
                    }
                }
                SSH_FXP_STATUS => {
                    let mut c = Cursor::new(&rbody);
                    let _id = c.read_u32()?;
                    let code = c.read_u32()?;
                    if code == SSH_FX_EOF {
                        break;
                    }
                    return Err(parse_status_err(rty, &rbody));
                }
                other => {
                    return Err(NetError::Sftp(format!(
                        "unexpected SFTP packet {other} during readdir"
                    )));
                }
            }
        }

        let _ = self.close_handle(&dir_handle).await;
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    /// Upload a local file to `remote_path`, returning total bytes written.
    pub async fn upload_file(&mut self, local_path: &Path, remote_path: &str) -> Result<u64, NetError> {
        let mut file = tokio::fs::File::open(local_path).await?;
        let id = self.alloc_id();
        let mut open = Vec::new();
        open.push(SSH_FXP_OPEN);
        open.extend_from_slice(&id.to_be_bytes());
        put_str(&mut open, remote_path);
        open.extend_from_slice(&(SSH_FXF_WRITE | SSH_FXF_CREAT | SSH_FXF_TRUNC).to_be_bytes());
        open.extend_from_slice(&0u32.to_be_bytes()); // empty attrs flags
        self.write_packet(&open).await?;

        let (ty, body) = self.read_packet().await?;
        if ty != SSH_FXP_HANDLE {
            return Err(parse_status_err(ty, &body));
        }
        let mut cur = Cursor::new(&body);
        let _id = cur.read_u32()?;
        let handle = cur.read_bytes()?;

        let mut buf = vec![0u8; CHUNK_SIZE];
        let mut offset = 0u64;
        let mut eof = false;
        let mut in_flight: HashSet<u32> = HashSet::with_capacity(PIPELINE_DEPTH);

        while !eof || !in_flight.is_empty() {
            let mut sent_any = false;
            while !eof && in_flight.len() < PIPELINE_DEPTH {
                let n = file.read(&mut buf).await?;
                if n == 0 {
                    eof = true;
                    break;
                }
                let wid = self.alloc_id();
                let mut req = Vec::with_capacity(24 + handle.len() + n);
                req.push(SSH_FXP_WRITE);
                req.extend_from_slice(&wid.to_be_bytes());
                put_bytes(&mut req, &handle);
                req.extend_from_slice(&offset.to_be_bytes());
                put_bytes(&mut req, &buf[..n]);
                self.write_packet_unflushed(&req).await?;
                in_flight.insert(wid);
                offset += n as u64;
                sent_any = true;
            }
            if sent_any {
                self.stream.flush().await?;
            }
            if in_flight.is_empty() {
                break;
            }

            let (rty, rbody) = self.read_packet().await?;
            if rty != SSH_FXP_STATUS {
                let _ = self.close_handle(&handle).await;
                return Err(NetError::Sftp(format!("expected STATUS after WRITE, got {rty}")));
            }
            let mut rc = Cursor::new(&rbody);
            let rid = rc.read_u32()?;
            let code = rc.read_u32()?;
            if !in_flight.remove(&rid) {
                let _ = self.close_handle(&handle).await;
                return Err(NetError::Sftp(format!(
                    "unexpected SFTP WRITE status request id {rid}"
                )));
            }
            if code != SSH_FX_OK {
                let _ = self.close_handle(&handle).await;
                return Err(parse_status_err(rty, &rbody));
            }
        }

        self.close_handle(&handle).await?;
        Ok(offset)
    }

    /// Download `remote_path` to `local_path`, returning total bytes saved.
    pub async fn download_file(&mut self, remote_path: &str, local_path: &Path) -> Result<u64, NetError> {
        let id = self.alloc_id();
        let mut open = Vec::new();
        open.push(SSH_FXP_OPEN);
        open.extend_from_slice(&id.to_be_bytes());
        put_str(&mut open, remote_path);
        open.extend_from_slice(&SSH_FXF_READ.to_be_bytes());
        open.extend_from_slice(&0u32.to_be_bytes());
        self.write_packet(&open).await?;

        let (ty, body) = self.read_packet().await?;
        if ty != SSH_FXP_HANDLE {
            return Err(parse_status_err(ty, &body));
        }
        let mut cur = Cursor::new(&body);
        let _id = cur.read_u32()?;
        let handle = cur.read_bytes()?;

        // Create atomically with `create_new(true)` so a symlink or existing file is never clobbered.
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut out_file = match opts.open(local_path).await {
            Ok(f) => f,
            Err(err) => {
                let _ = self.close_handle(&handle).await;
                return Err(NetError::Io(err));
            }
        };

        // Pipeline up to PIPELINE_DEPTH reads (384 KiB window) while reordering any out-of-order
        // replies and cleanly handling mid-file short reads.
        let mut next_read_offset = 0u64;
        let mut next_write_offset = 0u64;
        let mut saw_eof_at: Option<u64> = None;
        let mut pending: HashMap<u32, (u64, usize)> = HashMap::with_capacity(PIPELINE_DEPTH);
        let mut completed: BTreeMap<u64, Vec<u8>> = BTreeMap::new();

        loop {
            let mut sent_any = false;
            while saw_eof_at.is_none() && pending.len() < PIPELINE_DEPTH {
                let rid = self.alloc_id();
                let mut req = Vec::with_capacity(28 + handle.len());
                req.push(SSH_FXP_READ);
                req.extend_from_slice(&rid.to_be_bytes());
                put_bytes(&mut req, &handle);
                req.extend_from_slice(&next_read_offset.to_be_bytes());
                req.extend_from_slice(&(CHUNK_SIZE as u32).to_be_bytes());
                self.write_packet_unflushed(&req).await?;
                pending.insert(rid, (next_read_offset, CHUNK_SIZE));
                next_read_offset = next_read_offset.saturating_add(CHUNK_SIZE as u64);
                sent_any = true;
            }
            if sent_any {
                self.stream.flush().await?;
            }
            if pending.is_empty() {
                break;
            }

            let (rty, rbody) = self.read_packet().await?;
            match rty {
                SSH_FXP_DATA => {
                    let mut c = Cursor::new(&rbody);
                    let rid = c.read_u32()?;
                    let data = c.read_bytes()?;
                    let Some((req_off, req_len)) = pending.remove(&rid) else {
                        let _ = self.close_handle(&handle).await;
                        return Err(NetError::Sftp(format!(
                            "unexpected SFTP READ data request id {rid}"
                        )));
                    };
                    if data.is_empty() {
                        saw_eof_at = Some(saw_eof_at.map_or(req_off, |prev| prev.min(req_off)));
                    } else {
                        let got = data.len();
                        completed.insert(req_off, data);
                        // If a server returned a short read before EOF, request the missing tail
                        // so subsequent pipelined chunks stay contiguous.
                        if got < req_len && saw_eof_at.is_none_or(|eof_off| req_off + got as u64 <= eof_off) {
                            let tail_off = req_off + got as u64;
                            let tail_len = req_len - got;
                            let tid = self.alloc_id();
                            let mut treq = Vec::with_capacity(28 + handle.len());
                            treq.push(SSH_FXP_READ);
                            treq.extend_from_slice(&tid.to_be_bytes());
                            put_bytes(&mut treq, &handle);
                            treq.extend_from_slice(&tail_off.to_be_bytes());
                            treq.extend_from_slice(&(tail_len as u32).to_be_bytes());
                            self.write_packet(&treq).await?;
                            pending.insert(tid, (tail_off, tail_len));
                        }
                    }
                }
                SSH_FXP_STATUS => {
                    let mut c = Cursor::new(&rbody);
                    let rid = c.read_u32()?;
                    let code = c.read_u32()?;
                    let Some((req_off, _)) = pending.remove(&rid) else {
                        let _ = self.close_handle(&handle).await;
                        return Err(NetError::Sftp(format!(
                            "unexpected SFTP READ status request id {rid}"
                        )));
                    };
                    if code == SSH_FX_EOF {
                        saw_eof_at = Some(saw_eof_at.map_or(req_off, |prev| prev.min(req_off)));
                    } else {
                        let _ = self.close_handle(&handle).await;
                        return Err(parse_status_err(rty, &rbody));
                    }
                }
                other => {
                    let _ = self.close_handle(&handle).await;
                    return Err(NetError::Sftp(format!("unexpected packet {other} on READ")));
                }
            }

            while let Some(chunk) = completed.remove(&next_write_offset) {
                out_file.write_all(&chunk).await?;
                next_write_offset += chunk.len() as u64;
            }
        }

        while let Some(chunk) = completed.remove(&next_write_offset) {
            out_file.write_all(&chunk).await?;
            next_write_offset += chunk.len() as u64;
        }

        out_file.flush().await?;
        self.close_handle(&handle).await?;
        Ok(next_write_offset)
    }

    async fn close_handle(&mut self, handle: &[u8]) -> Result<(), NetError> {
        let id = self.alloc_id();
        let mut req = Vec::new();
        req.push(SSH_FXP_CLOSE);
        req.extend_from_slice(&id.to_be_bytes());
        put_bytes(&mut req, handle);
        self.write_packet(&req).await?;
        let _ = self.read_packet().await?;
        Ok(())
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1);
        id
    }

    async fn write_packet_unflushed(&mut self, payload: &[u8]) -> Result<(), NetError> {
        let len = payload.len() as u32;
        let mut framed = Vec::with_capacity(4 + payload.len());
        framed.extend_from_slice(&len.to_be_bytes());
        framed.extend_from_slice(payload);
        self.stream.write_all(&framed).await?;
        Ok(())
    }

    async fn write_packet(&mut self, payload: &[u8]) -> Result<(), NetError> {
        self.write_packet_unflushed(payload).await?;
        self.stream.flush().await?;
        Ok(())
    }

    async fn read_packet(&mut self) -> Result<(u8, Vec<u8>), NetError> {
        let len = self.stream.read_u32().await? as usize;
        if len == 0 || len > MAX_PACKET_BYTES {
            return Err(NetError::Sftp(format!("invalid SFTP packet length {len}")));
        }
        let mut buf = vec![0u8; len];
        self.stream.read_exact(&mut buf).await?;
        let pkt_type = buf[0];
        Ok((pkt_type, buf[1..].to_vec()))
    }
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

/// Validate a single filename component returned by an SFTP server.
pub fn is_safe_sftp_entry_name(name: &str) -> bool {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.len() > 255
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
        || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        || name.ends_with('.')
        || name.ends_with(' ')
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn join_remote(base: &str, name: &str) -> String {
    if base.ends_with('/') {
        format!("{base}{name}")
    } else {
        format!("{base}/{name}")
    }
}

fn parse_status_err(pkt_type: u8, body: &[u8]) -> NetError {
    if pkt_type == SSH_FXP_STATUS {
        let mut c = Cursor::new(body);
        if let (Ok(_id), Ok(code)) = (c.read_u32(), c.read_u32()) {
            let msg = c.read_string().unwrap_or_else(|_| format!("SFTP status {code}"));
            return NetError::Sftp(msg);
        }
    }
    NetError::Sftp(format!("SFTP protocol error (packet {pkt_type})"))
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn read_u32(&mut self) -> Result<u32, NetError> {
        let end = self
            .pos
            .checked_add(4)
            .ok_or_else(|| NetError::Sftp("SFTP packet offset overflow".to_string()))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| NetError::Sftp("unexpected EOF in SFTP packet".to_string()))?;
        self.pos = end;
        Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, NetError> {
        let end = self
            .pos
            .checked_add(8)
            .ok_or_else(|| NetError::Sftp("SFTP packet offset overflow".to_string()))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| NetError::Sftp("unexpected EOF in SFTP packet".to_string()))?;
        self.pos = end;
        Ok(u64::from_be_bytes([
            slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
        ]))
    }

    fn read_bytes(&mut self) -> Result<Vec<u8>, NetError> {
        let len = self.read_u32()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| NetError::Sftp("SFTP byte length overflow".to_string()))?;
        let slice = self
            .buf
            .get(self.pos..end)
            .ok_or_else(|| NetError::Sftp("unexpected EOF reading SFTP bytes".to_string()))?;
        self.pos = end;
        Ok(slice.to_vec())
    }

    fn read_string(&mut self) -> Result<String, NetError> {
        let bytes = self.read_bytes()?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn read_attrs(&mut self) -> Result<(u64, bool), NetError> {
        let flags = self.read_u32()?;
        let mut size = 0u64;
        let mut is_dir = false;
        if (flags & ATTR_SIZE) != 0 {
            size = self.read_u64()?;
        }
        if (flags & ATTR_UIDGID) != 0 {
            let _uid = self.read_u32()?;
            let _gid = self.read_u32()?;
        }
        if (flags & ATTR_PERMS) != 0 {
            let perms = self.read_u32()?;
            is_dir = (perms & 0o170000) == 0o040000;
        }
        if (flags & ATTR_ACMODTIME) != 0 {
            let _atime = self.read_u32()?;
            let _mtime = self.read_u32()?;
        }
        if (flags & ATTR_EXTENDED) != 0 {
            let count = self.read_u32()?;
            for _ in 0..count.min(256) {
                let _k = self.read_bytes()?;
                let _v = self.read_bytes()?;
            }
        }
        Ok((size, is_dir))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_unsafe_sftp_entry_names_and_overflow_packets() {
        assert!(is_safe_sftp_entry_name("report.pdf"));
        assert!(!is_safe_sftp_entry_name("."));
        assert!(!is_safe_sftp_entry_name(".."));
        assert!(!is_safe_sftp_entry_name("../.ssh/authorized_keys"));
        assert!(!is_safe_sftp_entry_name("dir\\evil.bat"));
        assert!(!is_safe_sftp_entry_name("CON.txt"));
        assert!(!is_safe_sftp_entry_name("file:ads"));
        assert!(!is_safe_sftp_entry_name("trailing."));

        let overflow_pkt = [0xffu8, 0xff, 0xff, 0xff];
        let mut cur = Cursor::new(&overflow_pkt);
        assert!(cur.read_bytes().is_err());
    }
}
