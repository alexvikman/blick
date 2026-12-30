//! Apple `RFB 003.889` native File Copy (`0x22`) subprotocol.
//!
//! Enables bidirectional file and folder transfer directly over the encrypted RFB
//! connection (port 5900) without requiring SSH / Remote Login.

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use flate2::{Decompress, FlushDecompress};

use crate::RfbError;

/// Seconds between the classic Mac / Carbon `UTCDateTime` epoch (`1904-01-01 00:00:00 UTC`)
/// and the Unix epoch (`1970-01-01 00:00:00 UTC`): `66 * 365 + 17 = 24,107` days.
pub const UNIX_TO_MAC_EPOCH_SECS: u64 = 2_082_844_800;

/// File timestamps carried in Apple File Copy `NewItem` (`cmd = 0x65`) messages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FileTimestamps {
    pub created: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
}

impl FileTimestamps {
    /// Extract local filesystem timestamps from `fs::Metadata`.
    pub fn from_metadata(meta: &fs::Metadata) -> Self {
        Self {
            created: meta.created().ok(),
            modified: meta.modified().ok(),
            accessed: meta.accessed().ok(),
        }
    }

    /// Current wall-clock timestamp for all fields.
    pub fn now() -> Self {
        let now = SystemTime::now();
        Self {
            created: Some(now),
            modified: Some(now),
            accessed: Some(now),
        }
    }
}

/// Encode a `SystemTime` into Apple Carbon's 8-byte big-endian `UTCDateTime` wire format:
/// `[highSeconds: u16 BE][lowSeconds: u32 BE][fraction: u16 BE]` with epoch `1904-01-01 00:00:00 UTC`.
pub fn encode_mac_utc_datetime(time: SystemTime) -> [u8; 8] {
    let (total_secs, subsec_nanos) = match time.duration_since(UNIX_EPOCH) {
        Ok(d) => (
            UNIX_TO_MAC_EPOCH_SECS.saturating_add(d.as_secs()),
            d.subsec_nanos(),
        ),
        Err(e) => {
            let before = e.duration();
            let before_secs = before.as_secs();
            let before_nanos = before.subsec_nanos();
            if before_nanos == 0 {
                (UNIX_TO_MAC_EPOCH_SECS.saturating_sub(before_secs), 0)
            } else if before_secs < UNIX_TO_MAC_EPOCH_SECS {
                (
                    UNIX_TO_MAC_EPOCH_SECS - before_secs - 1,
                    1_000_000_000 - before_nanos,
                )
            } else {
                (0, 0)
            }
        }
    };
    let high = ((total_secs >> 32) & 0xffff) as u16;
    let low = (total_secs & 0xffff_ffff) as u32;
    let frac = ((u64::from(subsec_nanos) << 16) / 1_000_000_000) as u16;
    let mut out = [0u8; 8];
    out[0..2].copy_from_slice(&high.to_be_bytes());
    out[2..6].copy_from_slice(&low.to_be_bytes());
    out[6..8].copy_from_slice(&frac.to_be_bytes());
    out
}

/// Decode an 8-byte big-endian Apple Carbon `UTCDateTime` (`1904-01-01 00:00:00 UTC` epoch)
/// into a `SystemTime`. Returns `None` for all-zero (unset) timestamps.
pub fn decode_mac_utc_datetime(bytes: &[u8]) -> Option<SystemTime> {
    if bytes.len() < 8 {
        return None;
    }
    let high = u16::from_be_bytes([bytes[0], bytes[1]]);
    let low = u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
    let frac = u16::from_be_bytes([bytes[6], bytes[7]]);
    let total_secs = (u64::from(high) << 32) | u64::from(low);
    if total_secs == 0 && frac == 0 {
        return None;
    }
    let nanos = ((u64::from(frac) * 1_000_000_000) >> 16) as u32;
    if total_secs >= UNIX_TO_MAC_EPOCH_SECS {
        UNIX_EPOCH.checked_add(Duration::new(total_secs - UNIX_TO_MAC_EPOCH_SECS, nanos))
    } else {
        let back_secs = UNIX_TO_MAC_EPOCH_SECS - total_secs;
        if nanos == 0 {
            UNIX_EPOCH.checked_sub(Duration::new(back_secs, 0))
        } else {
            UNIX_EPOCH.checked_sub(Duration::new(back_secs - 1, 1_000_000_000 - nanos))
        }
    }
}

/// Bidirectional RFB message type for Apple File Copy (`0x22`).
pub const MSG_FILE_COPY: u8 = 0x22;

/// Maximum `messageSize` accepted by macOS `screensharingd` (1 MiB).
pub const MAX_FILE_COPY_PAYLOAD: usize = 0x0010_0000;

/// Chunk size for outbound uncompressed `FileData` packets (32 KiB).
///
/// Must stay well below half of `screensharingd`'s 256 KiB decrypted `NetBuffer` (`0x40000`),
/// because `DecryptNextMessage` pauses decryption once `bytes_available >= free_space` (128 KiB)
/// and `HandleFileCopyMessage` requires a complete `0x22` message to sit inside that buffer at once.
/// 32 KiB also fits cleanly inside a single 65,498-byte encrypted RFB record.
pub const UPLOAD_CHUNK_SIZE: usize = 32 * 1024;

/// File Copy protocol version 1 (used for all standard messages & V1 StartFileReceive/Send).
pub const FILE_COPY_VERSION_1: u16 = 1;

/// File Copy sub-commands (`u16 BE` at payload offset `2..4`).
pub mod cmd {
    pub const START_FILE_SEND: u16 = 1;
    pub const START_FILE_RECEIVE: u16 = 2;
    pub const PAUSE: u16 = 3;
    pub const CONTINUE: u16 = 4;
    pub const STOP: u16 = 5;
    pub const ITEM_INFO: u16 = 0x0064;
    pub const NEW_ITEM: u16 = 0x0065;
    pub const FILE_DATA: u16 = 0x0066;
    pub const COMPRESSED_FILE_DATA: u16 = 0x0067;
    pub const END_SESSION: u16 = 0x0068;
    pub const END_STATUS: u16 = 0x00c8;
    pub const PROGRESS: u16 = 0x012c;
}

/// Item types in `NewItem` (`0x65`).
pub mod item_type {
    pub const FILE: u8 = 1;
    pub const FOLDER: u8 = 2;
    pub const SYMLINK: u8 = 3;
}

/// Direction of an active or completed RFB file transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileTransferDirection {
    Upload,
    Download,
}

/// Decoded inbound `0x22` server-to-client File Copy message.
#[derive(Debug, Clone, PartialEq)]
pub enum ServerFileCopyMsg {
    Progress {
        session_id: u32,
        percent: f64,
    },
    EndStatus {
        session_id: u32,
        error_code: i16,
        final_name: String,
    },
    ItemInfo {
        session_id: u32,
        is_single_file: bool,
        total_bytes: u64,
        file_count: u64,
        folder_count: u64,
    },
    NewItem {
        session_id: u32,
        item_type: u8,
        level: u16,
        name: String,
        data_size: u64,
        rsrc_size: u64,
        posix_mode: u16,
        created: Option<SystemTime>,
        modified: Option<SystemTime>,
    },
    FileData {
        session_id: u32,
        data: Vec<u8>,
    },
    CompressedFileData {
        session_id: u32,
        compression_type: u16,
        uncompressed_len: u32,
        compressed: Vec<u8>,
    },
    EndSession {
        session_id: u32,
        error_code: i32,
    },
    Stop {
        session_id: u32,
    },
    Unknown {
        session_id: u32,
        cmd: u16,
    },
}

fn push_header(out: &mut Vec<u8>, message_size: u32, version: u16, sub_cmd: u16, session_id: u32) {
    out.push(MSG_FILE_COPY);
    out.push(0);
    out.extend_from_slice(&message_size.to_be_bytes());
    out.extend_from_slice(&version.to_be_bytes());
    out.extend_from_slice(&sub_cmd.to_be_bytes());
    out.extend_from_slice(&session_id.to_be_bytes());
}

fn validate_path_bytes(path: &str) -> Result<&[u8], RfbError> {
    let bytes = path.as_bytes();
    if bytes.is_empty() || bytes.len() >= 1024 {
        return Err(RfbError::Protocol(
            "file copy path must be 1..1023 UTF-8 bytes".to_string(),
        ));
    }
    if bytes.contains(&0) {
        return Err(RfbError::Protocol(
            "file copy path must not contain NUL bytes".to_string(),
        ));
    }
    Ok(bytes)
}

/// Build `StartFileReceive` (`cmd = 2`, version 1) to begin uploading into `dest_dir` on the Mac.
///
/// `dest_dir` supports `~/` prefixes (e.g. `"~/Desktop"`, `"~/Downloads"`) as well as absolute paths.
pub fn build_start_receive(session_id: u32, dest_dir: &str) -> Result<Vec<u8>, RfbError> {
    let path_bytes = validate_path_bytes(dest_dir)?;
    let msg_size = 0x12u32 + path_bytes.len() as u32 + 1;
    let mut out = Vec::with_capacity(6 + msg_size as usize);
    push_header(
        &mut out,
        msg_size,
        FILE_COPY_VERSION_1,
        cmd::START_FILE_RECEIVE,
        session_id,
    );
    out.extend_from_slice(&0u32.to_be_bytes()); // flags (must be 0 for StartFileReceive)
    out.extend_from_slice(&0u32.to_be_bytes()); // reserved
    out.extend_from_slice(&(path_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(path_bytes);
    out.push(0); // required NUL terminator
    debug_assert_eq!(out.len(), 6 + msg_size as usize);
    Ok(out)
}

/// Build `StartFileSend` (`cmd = 1`, version 1) to request downloading `remote_src_path` from the Mac.
pub fn build_start_send(session_id: u32, remote_src_path: &str) -> Result<Vec<u8>, RfbError> {
    let path_bytes = validate_path_bytes(remote_src_path)?;
    let msg_size = 0x12u32 + path_bytes.len() as u32 + 1;
    let mut out = Vec::with_capacity(6 + msg_size as usize);
    push_header(
        &mut out,
        msg_size,
        FILE_COPY_VERSION_1,
        cmd::START_FILE_SEND,
        session_id,
    );
    out.extend_from_slice(&1u32.to_be_bytes()); // flags: bit 0 = start sending immediately
    out.extend_from_slice(&0u32.to_be_bytes()); // reserved
    out.extend_from_slice(&(path_bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(path_bytes);
    out.push(0);
    debug_assert_eq!(out.len(), 6 + msg_size as usize);
    Ok(out)
}

/// Build a `Pause` (`3`), `Continue` (`4`), or `Stop` (`5`) control message.
pub fn build_control(session_id: u32, sub_cmd: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(14);
    push_header(&mut out, 8, FILE_COPY_VERSION_1, sub_cmd, session_id);
    out
}

/// Build `ItemInfo` (`cmd = 0x64`) declaring total transfer size and file/folder counts.
pub fn build_item_info(
    session_id: u32,
    is_single_file: bool,
    total_bytes: u64,
    file_count: u64,
    folder_count: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(66);
    push_header(&mut out, 0x3c, FILE_COPY_VERSION_1, cmd::ITEM_INFO, session_id);
    out.extend_from_slice(&u32::from(is_single_file).to_be_bytes()); // flags (1 = file, 0 = folder)
    out.extend_from_slice(&0u32.to_be_bytes()); // reserved
    out.extend_from_slice(&total_bytes.to_be_bytes()); // lFileSize
    out.extend_from_slice(&total_bytes.to_be_bytes()); // pFileSize
    out.extend_from_slice(&file_count.to_be_bytes()); // fileCount
    out.extend_from_slice(&file_count.to_be_bytes()); // forkCount
    out.extend_from_slice(&folder_count.to_be_bytes()); // folderCount
    out.extend_from_slice(&4096u32.to_be_bytes()); // allocSize
    debug_assert_eq!(out.len(), 66);
    out
}

/// Build `NewItem` (`cmd = 0x65`) for a regular file (`item_type::FILE`) or folder (`item_type::FOLDER`),
/// using current wall-clock timestamps.
///
/// `name` must be a single path component (no `/` or NUL bytes).
pub fn build_new_item(
    session_id: u32,
    kind: u8,
    level: u16,
    name: &str,
    data_size: u64,
    posix_mode: u16,
) -> Result<Vec<u8>, RfbError> {
    build_new_item_with_timestamps(
        session_id,
        kind,
        level,
        name,
        data_size,
        posix_mode,
        FileTimestamps::now(),
    )
}

/// Build `NewItem` (`cmd = 0x65`) with explicit file metadata timestamps encoded in Apple's
/// 8-byte big-endian `UTCDateTime` (`1904-01-01` epoch) layout expected by `SSFileCopyReceiver`.
///
/// `SSFileCopyReceiver` unconditionally applies all 5 `UTCDateTime` slots (`createDate`,
/// `contentModDate`, `attributeModDate`, `accessDate`, `backupDate`) via `FSSetCatalogInfo`
/// (`kFSCatInfoAllDates`), so sending zeros results in `1970-01-01` timestamps on macOS.
pub fn build_new_item_with_timestamps(
    session_id: u32,
    kind: u8,
    level: u16,
    name: &str,
    data_size: u64,
    posix_mode: u16,
    timestamps: FileTimestamps,
) -> Result<Vec<u8>, RfbError> {
    let name_bytes = name.as_bytes();
    if name_bytes.is_empty() || name_bytes.len() > 255 {
        return Err(RfbError::Protocol(format!(
            "invalid file copy item name length ({})",
            name_bytes.len()
        )));
    }
    if name_bytes.contains(&0) || name_bytes.contains(&b'/') {
        return Err(RfbError::Protocol(format!(
            "file copy item name must be a single path component: {name}"
        )));
    }

    let fallback = SystemTime::now();
    let modified = timestamps.modified.unwrap_or(fallback);
    let created = timestamps.created.unwrap_or(modified);
    let accessed = timestamps.accessed.unwrap_or(modified);

    let msg_size = 0x70u32 + name_bytes.len() as u32 + 1;
    let mut out = Vec::with_capacity(6 + msg_size as usize);
    push_header(&mut out, msg_size, FILE_COPY_VERSION_1, cmd::NEW_ITEM, session_id);
    out.push(kind); // [0x0e] itemType (1 = file, 2 = folder, 3 = symlink)
    out.push(0); // [0x0f] reserved/flags
    out.extend_from_slice(&[0u8; 32]); // [0x10..0x30] FinderInfo + ExtFinderInfo + reserved
    out.extend_from_slice(&0u64.to_be_bytes()); // [0x30..0x38] rsrcLogicalSize
    let wire_data_size = if kind == item_type::FILE { data_size } else { 0 };
    out.extend_from_slice(&wire_data_size.to_be_bytes()); // [0x38..0x40] dataLogicalSize
    out.extend_from_slice(&encode_mac_utc_datetime(created)); // [0x40..0x48] createDate
    out.extend_from_slice(&encode_mac_utc_datetime(modified)); // [0x48..0x50] contentModDate
    out.extend_from_slice(&encode_mac_utc_datetime(modified)); // [0x50..0x58] attributeModDate
    out.extend_from_slice(&encode_mac_utc_datetime(accessed)); // [0x58..0x60] accessDate
    out.extend_from_slice(&[0u8; 8]); // [0x60..0x68] backupDate (0 = never backed up)
    out.extend_from_slice(&0u16.to_be_bytes()); // [0x68..0x6a] nodeFlags
    out.extend_from_slice(&level.to_be_bytes()); // [0x6a..0x6c] folder depth level
    out.extend_from_slice(&posix_mode.to_be_bytes()); // [0x6c..0x6e] POSIX permissions
    out.extend_from_slice(&0u32.to_be_bytes()); // [0x6e..0x72] textEncodingHint
    out.extend_from_slice(&(name_bytes.len() as u16).to_be_bytes()); // [0x72..0x74] nameLength
    out.extend_from_slice(&0u16.to_be_bytes()); // [0x74..0x76] symLinkLength
    out.extend_from_slice(name_bytes); // [0x76..] UTF-8 name
    out.push(0); // NUL terminator
    debug_assert_eq!(out.len(), 6 + msg_size as usize);
    Ok(out)
}

/// Build an uncompressed `FileData` (`cmd = 0x66`) chunk.
pub fn build_file_data(session_id: u32, data: &[u8]) -> Result<Vec<u8>, RfbError> {
    if data.len() + 12 > MAX_FILE_COPY_PAYLOAD {
        return Err(RfbError::Protocol("FileData chunk exceeds 1 MiB limit".to_string()));
    }
    let msg_size = 12 + data.len() as u32;
    let mut out = Vec::with_capacity(6 + msg_size as usize);
    push_header(&mut out, msg_size, FILE_COPY_VERSION_1, cmd::FILE_DATA, session_id);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(data);
    Ok(out)
}

/// Build `EndSession` (`cmd = 0x68`) signaling all files & chunks have been transmitted.
pub fn build_end_session(session_id: u32, error_code: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(18);
    push_header(&mut out, 12, FILE_COPY_VERSION_1, cmd::END_SESSION, session_id);
    out.extend_from_slice(&error_code.to_be_bytes());
    out
}

/// Parse the payload bytes of an inbound `0x22` server-to-client File Copy message
/// (i.e. the `messageSize` bytes following the 6-byte `[0x22, pad, messageSize]` header).
pub fn parse_server_file_copy(payload: &[u8]) -> Result<ServerFileCopyMsg, RfbError> {
    if payload.len() < 8 {
        return Err(RfbError::Protocol(format!(
            "FileCopy message payload too short ({} bytes)",
            payload.len()
        )));
    }
    let _version = u16::from_be_bytes([payload[0], payload[1]]);
    let sub_cmd = u16::from_be_bytes([payload[2], payload[3]]);
    let session_id = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);

    match sub_cmd {
        cmd::PROGRESS => {
            if payload.len() < 16 {
                return Err(RfbError::Protocol("FileCopy Progress too short".to_string()));
            }
            let percent = f64::from_be_bytes([
                payload[8],
                payload[9],
                payload[10],
                payload[11],
                payload[12],
                payload[13],
                payload[14],
                payload[15],
            ]);
            Ok(ServerFileCopyMsg::Progress { session_id, percent })
        }
        cmd::END_STATUS => {
            if payload.len() < 12 {
                return Err(RfbError::Protocol("FileCopy EndStatus too short".to_string()));
            }
            let error_code = i16::from_be_bytes([payload[8], payload[9]]);
            let name_len = u16::from_be_bytes([payload[10], payload[11]]) as usize;
            let name_slice = payload
                .get(12..12 + name_len.min(payload.len().saturating_sub(12)))
                .unwrap_or(&[]);
            let final_name = String::from_utf8_lossy(name_slice)
                .trim_end_matches('\0')
                .to_string();
            Ok(ServerFileCopyMsg::EndStatus {
                session_id,
                error_code,
                final_name,
            })
        }
        cmd::ITEM_INFO => {
            if payload.len() < 0x3c {
                return Err(RfbError::Protocol("FileCopy ItemInfo too short".to_string()));
            }
            let flags = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]);
            let total_bytes = u64::from_be_bytes([
                payload[16],
                payload[17],
                payload[18],
                payload[19],
                payload[20],
                payload[21],
                payload[22],
                payload[23],
            ]);
            let file_count = u64::from_be_bytes([
                payload[32],
                payload[33],
                payload[34],
                payload[35],
                payload[36],
                payload[37],
                payload[38],
                payload[39],
            ]);
            let folder_count = u64::from_be_bytes([
                payload[48],
                payload[49],
                payload[50],
                payload[51],
                payload[52],
                payload[53],
                payload[54],
                payload[55],
            ]);
            Ok(ServerFileCopyMsg::ItemInfo {
                session_id,
                is_single_file: flags != 0,
                total_bytes,
                file_count,
                folder_count,
            })
        }
        cmd::NEW_ITEM => {
            if payload.len() < 0x70 {
                return Err(RfbError::Protocol("FileCopy NewItem too short".to_string()));
            }
            let kind = payload[8];
            let rsrc_size = u64::from_be_bytes([
                payload[0x2a],
                payload[0x2b],
                payload[0x2c],
                payload[0x2d],
                payload[0x2e],
                payload[0x2f],
                payload[0x30],
                payload[0x31],
            ]);
            let data_size = u64::from_be_bytes([
                payload[0x32],
                payload[0x33],
                payload[0x34],
                payload[0x35],
                payload[0x36],
                payload[0x37],
                payload[0x38],
                payload[0x39],
            ]);
            let created = decode_mac_utc_datetime(&payload[0x3a..0x42]);
            let modified = decode_mac_utc_datetime(&payload[0x42..0x4a]);
            let level = u16::from_be_bytes([payload[0x64], payload[0x65]]);
            let posix_mode = u16::from_be_bytes([payload[0x66], payload[0x67]]);
            let name_len = u16::from_be_bytes([payload[0x6c], payload[0x6d]]) as usize;
            let name_bytes = payload
                .get(0x70..0x70 + name_len)
                .ok_or_else(|| RfbError::Protocol("FileCopy NewItem name out of bounds".to_string()))?;
            let name = String::from_utf8(name_bytes.to_vec())
                .map_err(|_| RfbError::Protocol("FileCopy NewItem name is not UTF-8".to_string()))?;
            Ok(ServerFileCopyMsg::NewItem {
                session_id,
                item_type: kind,
                level,
                name,
                data_size,
                rsrc_size,
                posix_mode,
                created,
                modified,
            })
        }
        cmd::FILE_DATA => {
            if payload.len() < 12 {
                return Err(RfbError::Protocol("FileCopy FileData too short".to_string()));
            }
            let data_len = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]) as usize;
            let data = payload
                .get(12..12 + data_len)
                .ok_or_else(|| RfbError::Protocol("FileCopy FileData length out of bounds".to_string()))?;
            Ok(ServerFileCopyMsg::FileData {
                session_id,
                data: data.to_vec(),
            })
        }
        cmd::COMPRESSED_FILE_DATA => {
            if payload.len() < 18 {
                return Err(RfbError::Protocol(
                    "FileCopy CompressedFileData too short".to_string(),
                ));
            }
            let compression_type = u16::from_be_bytes([payload[8], payload[9]]);
            let uncompressed_len =
                u32::from_be_bytes([payload[10], payload[11], payload[12], payload[13]]);
            let comp_len =
                u32::from_be_bytes([payload[14], payload[15], payload[16], payload[17]]) as usize;
            let compressed = payload
                .get(18..18 + comp_len)
                .ok_or_else(|| {
                    RfbError::Protocol("FileCopy CompressedFileData length out of bounds".to_string())
                })?;
            Ok(ServerFileCopyMsg::CompressedFileData {
                session_id,
                compression_type,
                uncompressed_len,
                compressed: compressed.to_vec(),
            })
        }
        cmd::END_SESSION => {
            let error_code = if payload.len() >= 12 {
                i32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]])
            } else {
                0
            };
            Ok(ServerFileCopyMsg::EndSession {
                session_id,
                error_code,
            })
        }
        cmd::STOP => Ok(ServerFileCopyMsg::Stop { session_id }),
        _ => Ok(ServerFileCopyMsg::Unknown {
            session_id,
            cmd: sub_cmd,
        }),
    }
}

/// Pre-scanned local entry to upload over `0x22` File Copy.
#[derive(Debug, Clone)]
pub struct UploadEntry {
    pub local_path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub level: u16,
    pub size: u64,
    pub posix_mode: u16,
    pub timestamps: FileTimestamps,
}

/// Scan a local file or directory recursively into an ordered upload plan.
pub fn scan_local_upload(path: &Path) -> Result<(Vec<UploadEntry>, u64, u64, u64), RfbError> {
    let meta = fs::metadata(path).map_err(RfbError::Io)?;
    let root_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| RfbError::Protocol(format!("invalid local file name: {}", path.display())))?
        .to_string();

    let mut entries = Vec::new();
    let mut total_bytes = 0u64;
    let mut file_count = 0u64;
    let mut folder_count = 0u64;

    if meta.is_file() {
        let size = meta.len();
        entries.push(UploadEntry {
            local_path: path.to_path_buf(),
            name: root_name,
            is_dir: false,
            level: 0,
            size,
            posix_mode: extract_posix_mode(&meta, false),
            timestamps: FileTimestamps::from_metadata(&meta),
        });
        total_bytes = size;
        file_count = 1;
    } else if meta.is_dir() {
        scan_dir_recursive(
            path,
            &root_name,
            0,
            &mut entries,
            &mut total_bytes,
            &mut file_count,
            &mut folder_count,
        )?;
    } else {
        return Err(RfbError::Protocol(format!(
            "unsupported file type for upload: {}",
            path.display()
        )));
    }

    Ok((entries, total_bytes, file_count, folder_count))
}

fn scan_dir_recursive(
    dir: &Path,
    dir_name: &str,
    level: u16,
    entries: &mut Vec<UploadEntry>,
    total_bytes: &mut u64,
    file_count: &mut u64,
    folder_count: &mut u64,
) -> Result<(), RfbError> {
    if level > 64 {
        return Err(RfbError::Protocol("directory nesting exceeds 64 levels".to_string()));
    }
    let meta = fs::metadata(dir).map_err(RfbError::Io)?;
    entries.push(UploadEntry {
        local_path: dir.to_path_buf(),
        name: dir_name.to_string(),
        is_dir: true,
        level,
        size: 0,
        posix_mode: extract_posix_mode(&meta, true),
        timestamps: FileTimestamps::from_metadata(&meta),
    });
    *folder_count += 1;

    let mut children: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(RfbError::Io)?
        .filter_map(|e| e.ok().map(|de| de.path()))
        .collect();
    children.sort();

    for child in children {
        let Ok(cmeta) = fs::symlink_metadata(&child) else {
            continue;
        };
        if cmeta.file_type().is_symlink() {
            continue;
        }
        let Some(cname) = child.file_name().and_then(|s| s.to_str()).map(str::to_string) else {
            continue;
        };
        if cmeta.is_dir() {
            scan_dir_recursive(
                &child,
                &cname,
                level + 1,
                entries,
                total_bytes,
                file_count,
                folder_count,
            )?;
        } else if cmeta.is_file() {
            let size = cmeta.len();
            entries.push(UploadEntry {
                local_path: child,
                name: cname,
                is_dir: false,
                level: level + 1,
                size,
                posix_mode: extract_posix_mode(&cmeta, false),
                timestamps: FileTimestamps::from_metadata(&cmeta),
            });
            *total_bytes += size;
            *file_count += 1;
        }
    }
    Ok(())
}

fn extract_posix_mode(meta: &fs::Metadata, is_dir: bool) -> u16 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = (meta.permissions().mode() & 0o7777) as u16;
        if mode != 0 {
            return mode;
        }
    }
    let _ = meta;
    if is_dir { 0o755 } else { 0o644 }
}

/// Sanitize a single path component received from a remote host, rejecting traversal attempts,
/// drive/ADS colons, control characters, trailing dots/spaces, and Windows reserved device names.
pub fn validate_single_component(name: &str) -> Result<&str, RfbError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || name.contains('\0')
        || name.bytes().any(|b| b < 0x20 || b == 0x7f)
        || name.ends_with('.')
        || name.ends_with(' ')
    {
        return Err(RfbError::Protocol(format!(
            "unsafe remote file name rejected: {name:?}"
        )));
    }
    let stem = name.split('.').next().unwrap_or(name);
    if is_windows_reserved_device_name(stem) {
        return Err(RfbError::Protocol(format!(
            "reserved device file name rejected: {name:?}"
        )));
    }
    Ok(name)
}

fn is_windows_reserved_device_name(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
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

fn create_new_unique_file(dir: &Path, name: &str) -> Result<(PathBuf, File), RfbError> {
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p.extension().and_then(|s| s.to_str());
    for n in 1..10_000u32 {
        let candidate_name = if n == 1 {
            name.to_string()
        } else {
            match ext {
                Some(e) => format!("{stem} ({n}).{e}"),
                None => format!("{stem} ({n})"),
            }
        };
        let candidate = dir.join(&candidate_name);
        match OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(RfbError::Io(e)),
        }
    }
    Err(RfbError::Protocol(format!(
        "could not allocate unique download filename for {name:?}"
    )))
}

fn create_new_unique_dir(dir: &Path, name: &str) -> Result<PathBuf, RfbError> {
    for n in 1..10_000u32 {
        let candidate_name = if n == 1 {
            name.to_string()
        } else {
            format!("{name} ({n})")
        };
        let candidate = dir.join(&candidate_name);
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(RfbError::Io(e)),
        }
    }
    Err(RfbError::Protocol(format!(
        "could not allocate unique download folder name for {name:?}"
    )))
}

/// Pick a non-colliding path inside `dir` (e.g. `report.pdf`, `report (2).pdf`, ...).
pub fn unique_dest_path(dir: &Path, name: &str) -> PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let p = Path::new(name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(name);
    let ext = p.extension().and_then(|s| s.to_str());
    for n in 2..10_000u32 {
        let alt = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let c = dir.join(&alt);
        if !c.exists() {
            return c;
        }
    }
    dir.join(format!("{name}.download"))
}

/// Stateful receiver for an inbound `StartFileSend` (`cmd = 1`) download session.
pub struct DownloadReceiver {
    pub transfer_id: u32,
    pub dest_dir: PathBuf,
    pub total_bytes: u64,
    pub bytes_received: u64,
    pub root_path: Option<PathBuf>,
    pub root_name: String,
    folder_stack: Vec<PathBuf>,
    active_file: Option<File>,
    active_modified: Option<SystemTime>,
    remaining_data: u64,
    remaining_rsrc: u64,
    inflater: Option<Decompress>,
}

impl DownloadReceiver {
    pub fn new(transfer_id: u32, dest_dir: PathBuf, fallback_name: String) -> Self {
        Self {
            transfer_id,
            folder_stack: vec![dest_dir.clone()],
            dest_dir,
            total_bytes: 0,
            bytes_received: 0,
            root_path: None,
            root_name: fallback_name,
            active_file: None,
            active_modified: None,
            remaining_data: 0,
            remaining_rsrc: 0,
            inflater: None,
        }
    }

    fn finish_active_file(&mut self) {
        if let Some(mut f) = self.active_file.take() {
            let _ = f.flush();
            if let Some(mtime) = self.active_modified.take() {
                let _ = f.set_modified(mtime);
            }
        } else {
            self.active_modified = None;
        }
    }

    pub fn on_item_info(&mut self, total_bytes: u64) {
        self.total_bytes = total_bytes;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn on_new_item(
        &mut self,
        kind: u8,
        level: u16,
        name: &str,
        data_size: u64,
        rsrc_size: u64,
        posix_mode: u16,
        modified: Option<SystemTime>,
    ) -> Result<(), RfbError> {
        // Close any previous open file cleanly (preserving its remote mtime).
        self.finish_active_file();
        self.remaining_data = 0;
        self.remaining_rsrc = 0;

        let safe_name = validate_single_component(name)?;
        let lvl = usize::from(level);
        if lvl > 64 || lvl >= self.folder_stack.len() {
            return Err(RfbError::Protocol(format!(
                "FileCopy download folder level {lvl} out of bounds"
            )));
        }
        let parent = self.folder_stack[lvl].clone();

        match kind {
            item_type::FOLDER => {
                let target = if lvl == 0 {
                    fs::create_dir_all(&parent).map_err(RfbError::Io)?;
                    let p = create_new_unique_dir(&parent, safe_name)?;
                    self.root_name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(safe_name)
                        .to_string();
                    self.root_path = Some(p.clone());
                    p
                } else {
                    let p = parent.join(safe_name);
                    match fs::symlink_metadata(&p) {
                        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
                            return Err(RfbError::Protocol(format!(
                                "refusing to descend into non-directory or symlink: {safe_name:?}"
                            )));
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == ErrorKind::NotFound => {
                            fs::create_dir(&p).map_err(RfbError::Io)?;
                        }
                        Err(e) => return Err(RfbError::Io(e)),
                    }
                    p
                };
                self.folder_stack.truncate(lvl + 1);
                self.folder_stack.push(target);
            }
            item_type::FILE => {
                // `create_new(true)` (`O_CREAT | O_EXCL`) atomically refuses symlinks and overwrites.
                let file = if lvl == 0 {
                    fs::create_dir_all(&parent).map_err(RfbError::Io)?;
                    let (p, f) = create_new_unique_file(&parent, safe_name)?;
                    self.root_name = p
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(safe_name)
                        .to_string();
                    self.root_path = Some(p);
                    f
                } else {
                    let target = parent.join(safe_name);
                    OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&target)
                        .map_err(RfbError::Io)?
                };
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    // Strip setuid/setgid/sticky and group/world write bits; always keep owner rw.
                    let safe_mode = (u32::from(posix_mode) & 0o0755) | 0o0600;
                    let _ = file.set_permissions(fs::Permissions::from_mode(safe_mode));
                }
                #[cfg(not(unix))]
                let _ = posix_mode;

                self.remaining_data = data_size;
                self.remaining_rsrc = rsrc_size;
                if data_size > 0 {
                    self.active_file = Some(file);
                    self.active_modified = modified;
                } else if let Some(mtime) = modified {
                    let _ = file.set_modified(mtime);
                }
            }
            _ => {
                // Symlinks or unknown types are safely skipped.
            }
        }
        Ok(())
    }

    pub fn on_raw_data(&mut self, bytes: &[u8]) -> Result<(), RfbError> {
        self.write_fork_bytes(bytes)
    }

    pub fn on_compressed_data(
        &mut self,
        compression_type: u16,
        uncompressed_len: u32,
        compressed: &[u8],
    ) -> Result<(), RfbError> {
        if compression_type != 1 {
            return Err(RfbError::Protocol(format!(
                "unsupported FileCopy compression type {compression_type}"
            )));
        }
        let expected = uncompressed_len as usize;
        if expected > 4 * 1024 * 1024 {
            return Err(RfbError::Protocol(
                "compressed FileData chunk too large".to_string(),
            ));
        }
        let inflater = self.inflater.get_or_insert_with(|| Decompress::new(true));
        let mut out = vec![0u8; expected];
        let before_out = inflater.total_out();
        let mut in_pos = 0usize;
        let mut out_pos = 0usize;
        while out_pos < expected {
            let bin = inflater.total_in();
            let bout = inflater.total_out();
            let status = inflater
                .decompress(
                    &compressed[in_pos..],
                    &mut out[out_pos..],
                    FlushDecompress::Sync,
                )
                .map_err(|e| RfbError::Protocol(format!("FileCopy zlib inflate failed: {e}")))?;
            let consumed = (inflater.total_in() - bin) as usize;
            let produced = (inflater.total_out() - bout) as usize;
            in_pos += consumed;
            out_pos += produced;
            if matches!(status, flate2::Status::StreamEnd) || (consumed == 0 && produced == 0) {
                break;
            }
        }
        let produced_total = (inflater.total_out() - before_out) as usize;
        if produced_total != expected {
            return Err(RfbError::Protocol(format!(
                "FileCopy inflate length mismatch (got {produced_total}, expected {expected})"
            )));
        }
        self.write_fork_bytes(&out)
    }

    fn write_fork_bytes(&mut self, mut bytes: &[u8]) -> Result<(), RfbError> {
        if self.remaining_data > 0 {
            let take = (bytes.len() as u64).min(self.remaining_data) as usize;
            if let Some(ref mut f) = self.active_file {
                f.write_all(&bytes[..take]).map_err(RfbError::Io)?;
            }
            self.remaining_data -= take as u64;
            self.bytes_received += take as u64;
            bytes = &bytes[take..];
            if self.remaining_data == 0 {
                self.finish_active_file();
            }
        }
        // Any remaining bytes belong to macOS resource forks — consume without writing.
        if !bytes.is_empty() && self.remaining_rsrc > 0 {
            let skip = (bytes.len() as u64).min(self.remaining_rsrc);
            self.remaining_rsrc -= skip;
        }
        Ok(())
    }

    pub fn percent(&self) -> f64 {
        if self.total_bytes == 0 {
            100.0
        } else {
            ((self.bytes_received as f64 / self.total_bytes as f64) * 100.0).clamp(0.0, 100.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compress, Compression, FlushCompress};

    #[test]
    fn start_receive_and_send_encode_exact_header_and_nul_terminator() {
        let rx = build_start_receive(42, "~/Desktop").unwrap();
        assert_eq!(rx[0], MSG_FILE_COPY);
        let msg_size = u32::from_be_bytes([rx[2], rx[3], rx[4], rx[5]]) as usize;
        assert_eq!(rx.len(), 6 + msg_size);
        assert_eq!(u16::from_be_bytes([rx[6], rx[7]]), 1);
        assert_eq!(u16::from_be_bytes([rx[8], rx[9]]), cmd::START_FILE_RECEIVE);
        assert_eq!(u32::from_be_bytes([rx[10], rx[11], rx[12], rx[13]]), 42);
        let path_len = u16::from_be_bytes([rx[22], rx[23]]) as usize;
        assert_eq!(path_len, "~/Desktop".len());
        assert_eq!(&rx[24..24 + path_len], b"~/Desktop");
        assert_eq!(rx[24 + path_len], 0);

        let tx = build_start_send(99, "/tmp/demo.txt").unwrap();
        assert_eq!(u16::from_be_bytes([tx[8], tx[9]]), cmd::START_FILE_SEND);
        assert_eq!(tx[24 + "/tmp/demo.txt".len()], 0);
    }

    #[test]
    fn item_info_new_item_file_data_and_end_session_roundtrip() {
        let info = build_item_info(7, true, 1234, 1, 0);
        assert_eq!(
            parse_server_file_copy(&info[6..]).unwrap(),
            ServerFileCopyMsg::ItemInfo {
                session_id: 7,
                is_single_file: true,
                total_bytes: 1234,
                file_count: 1,
                folder_count: 0,
            }
        );

        let ts = FileTimestamps {
            created: Some(UNIX_EPOCH + Duration::new(1_798_600_000, 0)),
            modified: Some(UNIX_EPOCH + Duration::new(1_798_639_020, 500_000_000)),
            accessed: Some(UNIX_EPOCH + Duration::new(1_798_639_100, 0)),
        };
        let item = build_new_item_with_timestamps(
            7,
            item_type::FILE,
            0,
            "hello.txt",
            11,
            0o644,
            ts,
        )
        .unwrap();
        assert_eq!(
            parse_server_file_copy(&item[6..]).unwrap(),
            ServerFileCopyMsg::NewItem {
                session_id: 7,
                item_type: item_type::FILE,
                level: 0,
                name: "hello.txt".to_string(),
                data_size: 11,
                rsrc_size: 0,
                posix_mode: 0o644,
                created: ts.created,
                modified: ts.modified,
            }
        );

        let data = build_file_data(7, b"hello world").unwrap();
        assert_eq!(
            parse_server_file_copy(&data[6..]).unwrap(),
            ServerFileCopyMsg::FileData {
                session_id: 7,
                data: b"hello world".to_vec(),
            }
        );

        let end = build_end_session(7, 0);
        assert_eq!(
            parse_server_file_copy(&end[6..]).unwrap(),
            ServerFileCopyMsg::EndSession {
                session_id: 7,
                error_code: 0,
            }
        );
    }

    #[test]
    fn parses_server_progress_and_end_status() {
        // Progress (cmd = 300)
        let mut prog = Vec::new();
        push_header(&mut prog, 16, 1, cmd::PROGRESS, 5);
        prog.extend_from_slice(&62.5f64.to_be_bytes());
        assert_eq!(
            parse_server_file_copy(&prog[6..]).unwrap(),
            ServerFileCopyMsg::Progress {
                session_id: 5,
                percent: 62.5,
            }
        );

        // EndStatus (cmd = 200)
        let name = b"photo 2.png";
        let mut status = Vec::new();
        push_header(&mut status, (13 + name.len()) as u32, 1, cmd::END_STATUS, 5);
        status.extend_from_slice(&0i16.to_be_bytes());
        status.extend_from_slice(&(name.len() as u16).to_be_bytes());
        status.extend_from_slice(name);
        status.push(0);
        assert_eq!(
            parse_server_file_copy(&status[6..]).unwrap(),
            ServerFileCopyMsg::EndStatus {
                session_id: 5,
                error_code: 0,
                final_name: "photo 2.png".to_string(),
            }
        );
    }

    #[test]
    fn download_receiver_writes_compressed_stream_and_rejects_traversal() {
        let tmp = std::env::temp_dir().join(format!(
            "blick-filecopy-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let mut rx = DownloadReceiver::new(1, tmp.clone(), "fallback".to_string());
        assert!(rx.on_new_item(item_type::FILE, 0, "../evil.txt", 4, 0, 0o644, None).is_err());
        assert!(rx.on_new_item(item_type::FILE, 0, "CON.txt", 4, 0, 0o644, None).is_err());
        assert!(rx.on_new_item(item_type::FILE, 0, "file.txt:ads", 4, 0, 0o644, None).is_err());
        assert!(rx.on_new_item(item_type::FILE, 0, "trailing.", 4, 0, 0o644, None).is_err());
        assert!(rx.on_new_item(item_type::FILE, 0, "bad\x01name", 4, 0, 0o644, None).is_err());

        let payload = b"Blick native RFB file transfer over port 5900!";
        let expected_mtime = UNIX_EPOCH + Duration::from_secs(1_798_639_020);
        rx.on_item_info(payload.len() as u64);
        rx.on_new_item(
            item_type::FILE,
            0,
            "note.txt",
            payload.len() as u64,
            0,
            0o644,
            Some(expected_mtime),
        )
        .unwrap();

        let mut comp = Compress::new(Compression::default(), true);
        let mut zbuf = vec![0u8; 256];
        comp.compress(payload, &mut zbuf, FlushCompress::Sync).unwrap();
        let zlen = comp.total_out() as usize;
        rx.on_compressed_data(1, payload.len() as u32, &zbuf[..zlen])
            .unwrap();

        let saved_path = rx.root_path.as_ref().unwrap();
        let written = fs::read(saved_path).unwrap();
        assert_eq!(written, payload);
        let actual_mtime = fs::metadata(saved_path).unwrap().modified().unwrap();
        let delta = actual_mtime
            .duration_since(expected_mtime)
            .or_else(|e| Ok::<_, ()>(e.duration()))
            .unwrap();
        assert!(
            delta < Duration::from_secs(2),
            "downloaded file mtime should match remote Mac mtime (delta={delta:?})"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn mac_utc_datetime_roundtrips_modern_post_2040_and_zero_values() {
        // Zero timestamp decodes as None (unset).
        assert_eq!(decode_mac_utc_datetime(&[0u8; 8]), None);

        // Modern timestamp: 2026-12-30 13:57:00.500 UTC.
        let t_2026 = UNIX_EPOCH + Duration::new(1_798_639_020, 500_000_000);
        let enc_2026 = encode_mac_utc_datetime(t_2026);
        assert_eq!(u16::from_be_bytes([enc_2026[0], enc_2026[1]]), 0);
        assert_eq!(
            u32::from_be_bytes([enc_2026[2], enc_2026[3], enc_2026[4], enc_2026[5]]),
            (1_798_639_020u64 + UNIX_TO_MAC_EPOCH_SECS) as u32
        );
        assert_eq!(u16::from_be_bytes([enc_2026[6], enc_2026[7]]), 0x8000);
        assert_eq!(decode_mac_utc_datetime(&enc_2026), Some(t_2026));

        // Post-2040 timestamp (overflows u32 seconds since 1904 into highSeconds = 1).
        let t_2050 = UNIX_EPOCH + Duration::from_secs(2_524_608_000);
        let enc_2050 = encode_mac_utc_datetime(t_2050);
        assert_eq!(u16::from_be_bytes([enc_2050[0], enc_2050[1]]), 1);
        assert_eq!(decode_mac_utc_datetime(&enc_2050), Some(t_2050));
    }

    #[test]
    fn upload_chunk_fits_single_encrypted_record_and_server_decrypt_watermark() {
        // Must fit inside a single 65,498-byte AES-CBC record AND stay well below half of
        // macOS `screensharingd`'s 256 KiB decrypted NetBuffer (128 KiB watermark).
        let msg = build_file_data(1, &vec![0u8; UPLOAD_CHUNK_SIZE]).unwrap();
        assert!(msg.len() <= crate::record::MAX_RECORD_BODY);
        assert!(msg.len() <= 64 * 1024);
    }
}
