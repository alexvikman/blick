//! Apple `RFB 003.889` AES-128-CBC + SHA-1 encrypted record layer.
//!
//! After the initial `0x44f` rekey exchange, every byte in both directions travels inside
//! length-prefixed records:
//! ```text
//! u16_be ciphertext_len (multiple of 16, <= 65_520)
//! AES-128-CBC( u16_be body_len || body || zero_filler || SHA1(u32_be(seq) || prefix) )
//! ```
//! Each direction maintains an independent continuous CBC chaining IV (last ciphertext block
//! becomes the next record's IV) and a monotonically increasing 32-bit sequence counter.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use aes::Aes128;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit, generic_array::GenericArray};
use sha1::{Digest, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use zeroize::Zeroize;

use crate::RfbError;

/// Maximum ciphertext bytes per wire record (multiple of 16).
pub const MAX_RECORD_CIPHERTEXT: usize = 65_520;
/// Maximum plaintext payload bytes carried in a single wire record (`65_520 - 2 - 20`).
pub const MAX_RECORD_BODY: usize = MAX_RECORD_CIPHERTEXT - 2 - 20;

/// Streaming AES-128-CBC + SHA-1 decryptor for Apple `RFB 003.889` inbound records.
pub struct RecordDecryptor {
    cipher: Aes128,
    iv: [u8; 16],
    seq: u32,
}

impl RecordDecryptor {
    pub fn new(key: &[u8; 16], iv: [u8; 16]) -> Self {
        Self {
            cipher: Aes128::new(GenericArray::from_slice(key)),
            iv,
            seq: 0,
        }
    }

    /// Decrypt one wire record payload (`ct_len` bytes, already read after the `u16` length)
    /// and append the verified plaintext body to `out`.
    pub fn decrypt_record(&mut self, ciphertext: &mut [u8], out: &mut Vec<u8>) -> Result<(), RfbError> {
        let len = ciphertext.len();
        if !(32..=MAX_RECORD_CIPHERTEXT).contains(&len) || !len.is_multiple_of(16) {
            return Err(RfbError::Protocol(format!(
                "invalid encrypted record length {len}"
            )));
        }

        // Continuous CBC decrypt in 8-block pipelined batches: each block's AES decrypt is
        // independent, allowing hardware AES-NI / ARMv8 Crypto pipelines to run at full throughput.
        let blocks = ciphertext.as_chunks_mut::<16>().0;
        let mut idx = 0usize;
        while idx < blocks.len() {
            let chunk_len = (blocks.len() - idx).min(8);
            let mut prev_ct = [[0u8; 16]; 8];
            let mut ga = [*GenericArray::from_slice(&[0u8; 16]); 8];
            for i in 0..chunk_len {
                let blk = blocks[idx + i];
                prev_ct[i] = blk;
                ga[i].copy_from_slice(&blk);
            }
            self.cipher.decrypt_blocks(&mut ga[..chunk_len]);
            let mut xor_iv = u128::from_ne_bytes(self.iv);
            for i in 0..chunk_len {
                let dec_word = u128::from_ne_bytes(ga[i].into());
                blocks[idx + i] = (dec_word ^ xor_iv).to_ne_bytes();
                xor_iv = u128::from_ne_bytes(prev_ct[i]);
            }
            self.iv = prev_ct[chunk_len - 1];
            idx += chunk_len;
        }

        let mac_offset = len - 20;
        let mut hasher = Sha1::new();
        hasher.update(self.seq.to_be_bytes());
        hasher.update(&ciphertext[..mac_offset]);
        let expected_mac = hasher.finalize();
        self.seq = self.seq.wrapping_add(1);

        if constant_time_ne(&ciphertext[mac_offset..], &expected_mac) {
            return Err(RfbError::Protocol(
                "encrypted RFB record failed SHA-1 integrity verification".to_string(),
            ));
        }

        let body_len = u16::from_be_bytes([ciphertext[0], ciphertext[1]]) as usize;
        if 2 + body_len > mac_offset {
            return Err(RfbError::Protocol(format!(
                "encrypted RFB record body length {body_len} exceeds record bounds ({mac_offset})"
            )));
        }

        out.extend_from_slice(&ciphertext[2..2 + body_len]);
        Ok(())
    }
}

impl Drop for RecordDecryptor {
    fn drop(&mut self) {
        self.iv.zeroize();
    }
}

/// Streaming AES-128-CBC + SHA-1 encryptor for Apple `RFB 003.889` outbound records.
pub struct RecordEncryptor {
    cipher: Aes128,
    iv: [u8; 16],
    seq: u32,
}

impl RecordEncryptor {
    pub fn new(key: &[u8; 16], iv: [u8; 16]) -> Self {
        Self {
            cipher: Aes128::new(GenericArray::from_slice(key)),
            iv,
            seq: 0,
        }
    }

    /// Encrypt arbitrary plaintext bytes into one or more wire records appended to `out`.
    pub fn encrypt_stream(&mut self, mut plaintext: &[u8], out: &mut Vec<u8>) {
        while !plaintext.is_empty() {
            let chunk_len = plaintext.len().min(MAX_RECORD_BODY);
            let chunk = &plaintext[..chunk_len];
            plaintext = &plaintext[chunk_len..];

            let filler = (16 - ((2 + chunk_len + 20) % 16)) % 16;
            let ct_len = 2 + chunk_len + filler + 20;
            debug_assert!(ct_len.is_multiple_of(16) && ct_len <= MAX_RECORD_CIPHERTEXT);

            out.extend_from_slice(&(ct_len as u16).to_be_bytes());
            let start = out.len();
            out.reserve(ct_len);
            out.extend_from_slice(&(chunk_len as u16).to_be_bytes());
            out.extend_from_slice(chunk);
            out.resize(start + 2 + chunk_len + filler, 0);

            let mut hasher = Sha1::new();
            hasher.update(self.seq.to_be_bytes());
            hasher.update(&out[start..start + 2 + chunk_len + filler]);
            let mac = hasher.finalize();
            self.seq = self.seq.wrapping_add(1);
            out.extend_from_slice(&mac);

            // Continuous CBC encrypt in-place.
            let record_slice = &mut out[start..start + ct_len];
            let mut iv_word = u128::from_ne_bytes(self.iv);
            for block in record_slice.as_chunks_mut::<16>().0 {
                let xored = (u128::from_ne_bytes(*block) ^ iv_word).to_ne_bytes();
                *block = xored;
                self.cipher
                    .encrypt_block(GenericArray::from_mut_slice(block));
                iv_word = u128::from_ne_bytes(*block);
            }
            self.iv = iv_word.to_ne_bytes();
        }
    }
}

impl Drop for RecordEncryptor {
    fn drop(&mut self) {
        self.iv.zeroize();
    }
}

/// Async reader that starts in cleartext and can seamlessly transition into the
/// Apple `RFB 003.889` encrypted record layer after receiving rekey `0x44f`.
pub struct SessionReader<R> {
    inner: R,
    decryptor: Option<RecordDecryptor>,
    /// Decrypted plaintext bytes waiting to be consumed by RFB message decoders.
    plain_buf: Vec<u8>,
    plain_pos: usize,
    /// Wire-side buffer used while reading the next encrypted record.
    wire_buf: Vec<u8>,
    wire_filled: usize,
    wire_target: usize,
    reading_len: bool,
    len_buf: [u8; 2],
    len_filled: usize,
}

impl<R: AsyncRead + Unpin> SessionReader<R> {
    pub fn new(inner: R) -> Self {
        Self {
            inner,
            decryptor: None,
            plain_buf: Vec::new(),
            plain_pos: 0,
            wire_buf: Vec::new(),
            wire_filled: 0,
            wire_target: 0,
            reading_len: true,
            len_buf: [0; 2],
            len_filled: 0,
        }
    }

    /// Enable record-layer decryption for all subsequent bytes read from the stream.
    pub fn enable_encryption(&mut self, key: &[u8; 16], iv: [u8; 16]) {
        self.decryptor = Some(RecordDecryptor::new(key, iv));
        self.plain_buf.clear();
        self.plain_pos = 0;
        self.wire_buf.clear();
        self.wire_filled = 0;
        self.wire_target = 0;
        self.reading_len = true;
        self.len_filled = 0;
    }

    pub fn is_encrypted(&self) -> bool {
        self.decryptor.is_some()
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for SessionReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        dst: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.decryptor.is_none() {
            return Pin::new(&mut this.inner).poll_read(cx, dst);
        }

        loop {
            // Serve any buffered decrypted plaintext first.
            if this.plain_pos < this.plain_buf.len() {
                let avail = &this.plain_buf[this.plain_pos..];
                let to_copy = avail.len().min(dst.remaining());
                dst.put_slice(&avail[..to_copy]);
                this.plain_pos += to_copy;
                if this.plain_pos == this.plain_buf.len() {
                    this.plain_buf.clear();
                    this.plain_pos = 0;
                }
                return Poll::Ready(Ok(()));
            }

            // Read the 2-byte record ciphertext length prefix.
            if this.reading_len {
                while this.len_filled < 2 {
                    let mut tmp = ReadBuf::new(&mut this.len_buf[this.len_filled..]);
                    match Pin::new(&mut this.inner).poll_read(cx, &mut tmp) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Ready(Ok(())) => {
                            let n = tmp.filled().len();
                            if n == 0 {
                                return if this.len_filled == 0 {
                                    Poll::Ready(Ok(()))
                                } else {
                                    Poll::Ready(Err(io::Error::new(
                                        io::ErrorKind::UnexpectedEof,
                                        "truncated RFB encrypted record header",
                                    )))
                                };
                            }
                            this.len_filled += n;
                        }
                    }
                }
                let ct_len = u16::from_be_bytes(this.len_buf) as usize;
                this.len_filled = 0;
                if !(32..=MAX_RECORD_CIPHERTEXT).contains(&ct_len) || !ct_len.is_multiple_of(16) {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("invalid RFB encrypted record size {ct_len}"),
                    )));
                }
                this.wire_buf.resize(ct_len, 0);
                this.wire_filled = 0;
                this.wire_target = ct_len;
                this.reading_len = false;
            }

            // Read the full ciphertext body of the record.
            while this.wire_filled < this.wire_target {
                let mut tmp = ReadBuf::new(&mut this.wire_buf[this.wire_filled..this.wire_target]);
                match Pin::new(&mut this.inner).poll_read(cx, &mut tmp) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                    Poll::Ready(Ok(())) => {
                        let n = tmp.filled().len();
                        if n == 0 {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "truncated RFB encrypted record body",
                            )));
                        }
                        this.wire_filled += n;
                    }
                }
            }

            this.reading_len = true;
            this.wire_filled = 0;

            let dec = this.decryptor.as_mut().expect("decryptor checked above");
            if let Err(err) = dec.decrypt_record(&mut this.wire_buf[..this.wire_target], &mut this.plain_buf) {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, err)));
            }
            this.plain_pos = 0;
        }
    }
}

/// Async writer that buffers outbound RFB messages and flushes them either as cleartext
/// (during handshake) or as AES-128-CBC + SHA-1 records (after `0x44f` rekey).
pub struct SessionWriter<W> {
    inner: W,
    encryptor: Option<RecordEncryptor>,
    pending_plain: Vec<u8>,
    wire_scratch: Vec<u8>,
}

impl<W: AsyncWrite + Unpin> SessionWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            encryptor: None,
            pending_plain: Vec::with_capacity(4096),
            wire_scratch: Vec::with_capacity(4096),
        }
    }

    /// Enable record-layer encryption for all subsequent outbound bytes.
    /// Caller must `flush()` any cleartext handshake bytes before calling this.
    pub fn enable_encryption(&mut self, key: &[u8; 16], iv: [u8; 16]) {
        self.encryptor = Some(RecordEncryptor::new(key, iv));
    }

    pub fn is_encrypted(&self) -> bool {
        self.encryptor.is_some()
    }

    pub async fn write_all(&mut self, bytes: &[u8]) -> Result<(), RfbError> {
        if self.encryptor.is_some() {
            self.pending_plain.extend_from_slice(bytes);
            if self.pending_plain.len() >= MAX_RECORD_BODY {
                self.flush_records().await?;
            }
            Ok(())
        } else {
            self.inner.write_all(bytes).await?;
            Ok(())
        }
    }

    pub async fn flush(&mut self) -> Result<(), RfbError> {
        if self.encryptor.is_some() {
            self.flush_records().await?;
        }
        self.inner.flush().await?;
        Ok(())
    }

    pub async fn shutdown(&mut self) -> Result<(), RfbError> {
        let _ = self.flush().await;
        let _ = self.inner.shutdown().await;
        Ok(())
    }

    async fn flush_records(&mut self) -> Result<(), RfbError> {
        if self.pending_plain.is_empty() {
            return Ok(());
        }
        let Some(ref mut enc) = self.encryptor else {
            return Ok(());
        };
        self.wire_scratch.clear();
        enc.encrypt_stream(&self.pending_plain, &mut self.wire_scratch);
        self.pending_plain.clear();
        self.inner.write_all(&self.wire_scratch).await?;
        Ok(())
    }
}

/// Unwrap the 36-byte `0x44f` rekey payload (`u32 generation || wrapped_key(16) || wrapped_iv(16)`)
/// using AES-128-ECB decryption under `wrap_key`.
pub fn unwrap_rekey(wrap_key: &[u8; 16], payload: &[u8]) -> Result<(u32, [u8; 16], [u8; 16]), RfbError> {
    if payload.len() != 36 {
        return Err(RfbError::Protocol(format!(
            "unexpected 0x44f rekey payload length {} (expected 36)",
            payload.len()
        )));
    }
    let generation = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let mut key = [0u8; 16];
    let mut iv = [0u8; 16];
    key.copy_from_slice(&payload[4..20]);
    iv.copy_from_slice(&payload[20..36]);

    let cipher = Aes128::new(GenericArray::from_slice(wrap_key));
    cipher.decrypt_block(GenericArray::from_mut_slice(&mut key));
    cipher.decrypt_block(GenericArray::from_mut_slice(&mut iv));
    Ok((generation, key, iv))
}

/// Read an exact byte slice helper re-exported for callers using `SessionReader`.
pub async fn read_exact_bytes<R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut [u8],
) -> Result<(), RfbError> {
    reader.read_exact(buf).await?;
    Ok(())
}

fn constant_time_ne(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return true;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_roundtrip_chains_cbc_and_spans_multiple_records() {
        let key = [0x42u8; 16];
        let iv = [0x99u8; 16];
        let mut enc = RecordEncryptor::new(&key, iv);
        let mut dec = RecordDecryptor::new(&key, iv);

        // Encrypt a 150 KB message (spans 3 records) plus a tiny 5-byte follow-up.
        let big_msg: Vec<u8> = (0..150_000usize).map(|i| (i * 31 + 7) as u8).collect();
        let small_msg = b"hello";

        let mut wire = Vec::new();
        enc.encrypt_stream(&big_msg, &mut wire);
        enc.encrypt_stream(small_msg, &mut wire);

        let mut pos = 0usize;
        let mut recovered = Vec::new();
        let mut record_count = 0usize;
        while pos < wire.len() {
            let ct_len = u16::from_be_bytes([wire[pos], wire[pos + 1]]) as usize;
            pos += 2;
            let mut block = wire[pos..pos + ct_len].to_vec();
            pos += ct_len;
            dec.decrypt_record(&mut block, &mut recovered).unwrap();
            record_count += 1;
        }
        assert_eq!(record_count, 4);
        assert_eq!(&recovered[..big_msg.len()], &big_msg[..]);
        assert_eq!(&recovered[big_msg.len()..], small_msg);
    }

    #[test]
    fn tampered_record_is_rejected_by_sha1_mac() {
        let key = [0x11u8; 16];
        let iv = [0x22u8; 16];
        let mut enc = RecordEncryptor::new(&key, iv);
        let mut dec = RecordDecryptor::new(&key, iv);

        let mut wire = Vec::new();
        enc.encrypt_stream(b"secret rfb frame", &mut wire);
        let ct_len = u16::from_be_bytes([wire[0], wire[1]]) as usize;
        let mut ct = wire[2..2 + ct_len].to_vec();
        ct[4] ^= 0x01; // flip one ciphertext bit

        let mut out = Vec::new();
        assert!(dec.decrypt_record(&mut ct, &mut out).is_err());
    }

    #[test]
    fn rekey_unwrap_recovers_ecb_encrypted_key_and_iv() {
        let wrap_key = [0x5au8; 16];
        let orig_key = [0x10u8; 16];
        let orig_iv = [0x20u8; 16];

        let cipher = Aes128::new(GenericArray::from_slice(&wrap_key));
        let mut wrapped_key = orig_key;
        let mut wrapped_iv = orig_iv;
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut wrapped_key));
        cipher.encrypt_block(GenericArray::from_mut_slice(&mut wrapped_iv));

        let mut payload = Vec::with_capacity(36);
        payload.extend_from_slice(&1u32.to_be_bytes());
        payload.extend_from_slice(&wrapped_key);
        payload.extend_from_slice(&wrapped_iv);

        let (gen_id, key, iv) = unwrap_rekey(&wrap_key, &payload).unwrap();
        assert_eq!(gen_id, 1);
        assert_eq!(key, orig_key);
        assert_eq!(iv, orig_iv);
    }

    #[tokio::test]
    async fn async_session_reader_reassembles_fragmented_records() {
        let key = [0x77u8; 16];
        let iv = [0x88u8; 16];
        let mut enc = RecordEncryptor::new(&key, iv);
        let mut wire = Vec::new();
        enc.encrypt_stream(b"first-part-", &mut wire);
        enc.encrypt_stream(b"second-part!", &mut wire);

        let mut reader = SessionReader::new(io::Cursor::new(wire));
        reader.enable_encryption(&key, iv);

        let mut out = vec![0u8; 23];
        reader.read_exact(&mut out).await.unwrap();
        assert_eq!(&out, b"first-part-second-part!");
    }
}
