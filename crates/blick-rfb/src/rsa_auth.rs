//! Pure-Rust Apple `RFB 003.889` Security Type `33` (`0x21`) RSA-Protected SRP-6a framing,
//! ASN.1 DER RSA public key parser (PKCS#1 `RSAPublicKey` & X.509 `SubjectPublicKeyInfo`),
//! RSAES-PKCS1-v1_5 encryption (RFC 8017 §7.2.1), and `DHAskUser` (`31`/`32`) constants.
//!
//! Wire flow after client selects security type `33` (`0x21`):
//! 1. Client -> Server (Key Request, opcode 0):
//!    `[len=10: u32 BE][version=1: u16 BE]["RSA1"][opcode=0: u16 BE][0u16 BE]`
//! 2. Server -> Client (Key Reply):
//!    `[total_len = pubkey_len + 7: u32 BE][0x00, 0x01, 0x00, 0x00][pubkey_len: u16 BE][DER pubkey][0x00]`
//! 3. Client -> Server (RSA-encrypted SRP Step 1, opcode 2):
//!    `[len = 10 + ct_len: u32 BE][version=1: u16 BE]["RSA1"][opcode=2: u16 BE][ct_len: u16 BE][RSA_PKCS1_v15(srp_step1)]`
//! 4. Server -> Client (SRP Challenge Reply):
//!    `[total_len = ch_len + 6: u32 BE][0x00, 0x00, 0x00, 0x02][ch_len: u16 BE][srp_step1_challenge]`
//! 5. Client -> Server (Plaintext SRP Step 2, opcode 2):
//!    `[len = 10 + s2_len: u32 BE][version=1: u16 BE]["RSA1"][opcode=2: u16 BE][s2_len: u16 BE][srp_step2_response]`
//! 6. Server -> Client (SRP Verify Reply + RFB SecurityResult):
//!    `[total_len = v_len + 6: u32 BE][0x00, 0x00, 0x00, 0x02][v_len: u16 BE][srp_step2_verify]`
//!    followed by standard RFB `SecurityResult` (`u32 BE = 0`), then `0x44f` rekey wrapped with
//!    `SHA-256(K)[0..16]`.

use num_bigint::BigUint;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroize;

use crate::RfbError;

/// RFB Security Type `31` (`0x1f`): Apple Diffie-Hellman Ask-for-Permission (Observe Only).
pub const SEC_APPLE_ASK_OBSERVE: u8 = 31;

/// RFB Security Type `32` (`0x20`): Apple Diffie-Hellman Ask-for-Permission (Full Control).
pub const SEC_APPLE_ASK_CONTROL: u8 = 32;

/// RFB Security Type `33` (`0x21`): Apple RSA-Protected SRP-6a authentication (`RSA1`).
pub const SEC_APPLE_RSA_SRP: u8 = 33;

/// Maximum accepted RSA-SRP frame length (matching `screensharingd`'s 32 KiB bound).
pub const MAX_RSA_MESSAGE_BYTES: usize = 32_768;

const RSA_MAGIC: [u8; 4] = *b"RSA1";
const RSA_VERSION: u16 = 1;
const RSA_OP_KEY_REQUEST: u16 = 0;
const RSA_OP_SRP_AUTH: u16 = 2;

/// OID `1.2.840.113549.1.1.1` (`rsaEncryption`) value bytes.
const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];

/// Parsed RSA public key advertised by a remote Mac during Security Type `33` authentication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RsaPublicKey {
    pub n: BigUint,
    pub e: BigUint,
    /// Modulus size in bytes (`k`).
    pub modulus_len: usize,
    /// SHA-256 digest of the raw DER public key bytes sent by the remote Mac.
    pub fingerprint_sha256: [u8; 32],
}

impl RsaPublicKey {
    /// Parse an ASN.1 DER RSA public key in either PKCS#1 (`RSAPublicKey`) or
    /// X.509 (`SubjectPublicKeyInfo`) encoding.
    pub fn from_der(der: &[u8]) -> Result<Self, RfbError> {
        let fingerprint_sha256: [u8; 32] = Sha256::digest(der).into();
        let (outer_tag, outer_body, outer_rest) = read_der_tlv(der)?;
        if outer_tag != 0x30 || !outer_rest.is_empty() {
            return Err(RfbError::Protocol(
                "RSA public key DER root is not a single SEQUENCE".to_string(),
            ));
        }

        // Peek first element inside SEQUENCE:
        // - 0x02 (INTEGER): PKCS#1 RSAPublicKey { n, e }
        // - 0x30 (SEQUENCE): X.509 SubjectPublicKeyInfo { AlgorithmIdentifier, BIT STRING }
        let (first_tag, first_body, rest) = read_der_tlv(outer_body)?;
        let (n, e) = match first_tag {
            0x02 => {
                let n = parse_der_positive_uint(first_body)?;
                let (e_tag, e_body, e_rest) = read_der_tlv(rest)?;
                if e_tag != 0x02 || !e_rest.is_empty() {
                    return Err(RfbError::Protocol(
                        "invalid PKCS#1 RSAPublicKey exponent field".to_string(),
                    ));
                }
                let e = parse_der_positive_uint(e_body)?;
                (n, e)
            }
            0x30 => {
                // Verify AlgorithmIdentifier starts with rsaEncryption OID.
                let (oid_tag, oid_body, _) = read_der_tlv(first_body)?;
                if oid_tag != 0x06 || oid_body != OID_RSA_ENCRYPTION {
                    return Err(RfbError::Protocol(
                        "SPKI public key is not rsaEncryption".to_string(),
                    ));
                }
                let (bit_tag, bit_body, bit_rest) = read_der_tlv(rest)?;
                if bit_tag != 0x03 || !bit_rest.is_empty() || bit_body.is_empty() || bit_body[0] != 0
                {
                    return Err(RfbError::Protocol(
                        "invalid SPKI BIT STRING wrapping RSAPublicKey".to_string(),
                    ));
                }
                let inner = &bit_body[1..];
                let (seq_tag, seq_body, seq_rest) = read_der_tlv(inner)?;
                if seq_tag != 0x30 || !seq_rest.is_empty() {
                    return Err(RfbError::Protocol(
                        "invalid inner PKCS#1 RSAPublicKey SEQUENCE".to_string(),
                    ));
                }
                let (n_tag, n_body, n_rest) = read_der_tlv(seq_body)?;
                let (e_tag, e_body, e_rest) = read_der_tlv(n_rest)?;
                if n_tag != 0x02 || e_tag != 0x02 || !e_rest.is_empty() {
                    return Err(RfbError::Protocol(
                        "invalid inner PKCS#1 RSAPublicKey integers".to_string(),
                    ));
                }
                (
                    parse_der_positive_uint(n_body)?,
                    parse_der_positive_uint(e_body)?,
                )
            }
            other => {
                return Err(RfbError::Protocol(format!(
                    "unexpected DER tag 0x{other:02x} in RSA public key"
                )));
            }
        };

        let modulus_len = n.to_bytes_be().len();
        if !(128..=1024).contains(&modulus_len) {
            return Err(RfbError::Protocol(format!(
                "unsupported RSA modulus length ({modulus_len} bytes)"
            )));
        }
        if e < BigUint::from(3u8) || (&e & BigUint::from(1u8)) == BigUint::from(0u8) {
            return Err(RfbError::Protocol(
                "invalid RSA public exponent".to_string(),
            ));
        }

        Ok(Self {
            n,
            e,
            modulus_len,
            fingerprint_sha256,
        })
    }

    /// Format the SHA-256 fingerprint as a compact hex string (e.g. `ab:cd:ef:...`).
    pub fn fingerprint_colon_hex(&self) -> String {
        self.fingerprint_sha256
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<Vec<_>>()
            .join(":")
    }

    /// Encrypt `msg` with **RSAES-PKCS1-v1_5** (RFC 8017 §7.2.1), matching macOS
    /// `SecKeyDecrypt(..., kSecPaddingPKCS1, ...)`.
    pub fn encrypt_pkcs1_v15(&self, msg: &[u8]) -> Result<Vec<u8>, RfbError> {
        let k = self.modulus_len;
        if msg.len() + 11 > k {
            return Err(RfbError::Crypto(format!(
                "RSA PKCS#1 v1.5 plaintext too long ({} bytes for {k}-byte modulus)",
                msg.len()
            )));
        }
        let ps_len = k - msg.len() - 3;
        let mut ps = vec![0u8; ps_len];
        fill_nonzero_random(&mut ps)?;
        let res = self.encrypt_pkcs1_v15_with_ps(msg, &ps);
        ps.zeroize();
        res
    }

    fn encrypt_pkcs1_v15_with_ps(&self, msg: &[u8], ps: &[u8]) -> Result<Vec<u8>, RfbError> {
        let k = self.modulus_len;
        if ps.len() < 8 || ps.len() + msg.len() + 3 != k || ps.contains(&0) {
            return Err(RfbError::Crypto(
                "invalid RSA PKCS#1 v1.5 padding string".to_string(),
            ));
        }
        let mut em = Vec::with_capacity(k);
        em.push(0x00);
        em.push(0x02);
        em.extend_from_slice(ps);
        em.push(0x00);
        em.extend_from_slice(msg);

        let m = BigUint::from_bytes_be(&em);
        em.zeroize();
        let c = m.modpow(&self.e, &self.n);
        Ok(to_padded_be(&c, k))
    }
}

/// Normalize a user-provided or stored RSA SHA-256 host key fingerprint into canonical
/// lowercase colon-separated hex (`aa:bb:cc:...`, 32 byte pairs).
///
/// Accepts hex strings with or without colons, dashes, or whitespace in any case.
pub fn normalize_rsa_fingerprint(raw: &str) -> String {
    let hex: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        hex.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| std::str::from_utf8(pair).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(":")
    } else {
        raw.trim().to_ascii_lowercase()
    }
}

/// Format a canonical colon-hex SHA-256 fingerprint into a compact UI badge string
/// (e.g. `76:01:01:cd…65:c6:04`).
pub fn short_rsa_fingerprint(fp: &str) -> String {
    let canonical = normalize_rsa_fingerprint(fp);
    let parts: Vec<&str> = canonical.split(':').collect();
    if parts.len() == 32 {
        format!(
            "{}:{}:{}:{}…{}:{}:{}",
            parts[0], parts[1], parts[2], parts[3], parts[29], parts[30], parts[31]
        )
    } else {
        canonical
    }
}

/// Build the Type `33` Step 0 public key request (`opcode = 0`).
pub fn encode_rsa_key_request() -> [u8; 14] {
    let mut out = [0u8; 14];
    out[0..4].copy_from_slice(&10u32.to_be_bytes());
    out[4..6].copy_from_slice(&RSA_VERSION.to_be_bytes());
    out[6..10].copy_from_slice(&RSA_MAGIC);
    out[10..12].copy_from_slice(&RSA_OP_KEY_REQUEST.to_be_bytes());
    out[12..14].copy_from_slice(&0u16.to_be_bytes());
    out
}

/// Parse the Type `33` Step 0 public key reply payload (excluding outer 4-byte `total_len`).
pub fn parse_rsa_key_reply(payload: &[u8]) -> Result<RsaPublicKey, RfbError> {
    if payload.len() < 7 {
        return Err(RfbError::Protocol(format!(
            "RSA key reply too short ({} bytes)",
            payload.len()
        )));
    }
    let pubkey_len = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
    if pubkey_len == 0 || 6 + pubkey_len > payload.len() {
        return Err(RfbError::Protocol(format!(
            "invalid RSA public key length ({pubkey_len} in {} byte reply)",
            payload.len()
        )));
    }
    RsaPublicKey::from_der(&payload[6..6 + pubkey_len])
}

/// Build a Type `33` `RSA1` SRP packet (`opcode = 2`) carrying `data`
/// (RSAES-PKCS1-v1_5 ciphertext in Step 1, plaintext SASL-SRP body in Step 2).
pub fn encode_rsa_srp_packet(data: &[u8]) -> Result<Vec<u8>, RfbError> {
    let data_len = u16::try_from(data.len())
        .map_err(|_| RfbError::Protocol("RSA-SRP payload exceeds u16 length".to_string()))?;
    let body_len = 10u32 + u32::from(data_len);
    let mut out = Vec::with_capacity(4 + body_len as usize);
    out.extend_from_slice(&body_len.to_be_bytes());
    out.extend_from_slice(&RSA_VERSION.to_be_bytes());
    out.extend_from_slice(&RSA_MAGIC);
    out.extend_from_slice(&RSA_OP_SRP_AUTH.to_be_bytes());
    out.extend_from_slice(&data_len.to_be_bytes());
    out.extend_from_slice(data);
    Ok(out)
}

/// Parse a Type `33` server `SendLengthDataResponse` reply payload (excluding outer 4-byte length).
///
/// Returns the inner SASL-SRP slice (which may be empty if Step 2 auth failed right before
/// `SecurityResult = 1`).
pub fn parse_rsa_srp_reply(payload: &[u8]) -> Result<&[u8], RfbError> {
    if payload.len() < 6 {
        return Err(RfbError::Protocol(format!(
            "RSA-SRP reply too short ({} bytes)",
            payload.len()
        )));
    }
    let opcode = u16::from_be_bytes([payload[2], payload[3]]);
    if opcode != RSA_OP_SRP_AUTH {
        return Err(RfbError::Protocol(format!(
            "unexpected RSA-SRP reply opcode {opcode} (expected {RSA_OP_SRP_AUTH})"
        )));
    }
    let data_len = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
    if 6 + data_len > payload.len() {
        return Err(RfbError::Protocol(format!(
            "truncated RSA-SRP reply (declared {data_len}, available {})",
            payload.len() - 6
        )));
    }
    Ok(&payload[6..6 + data_len])
}

// ---------------------------------------------------------------------------
// Minimal Pure-Rust ASN.1 DER Reader & Test Encoders
// ---------------------------------------------------------------------------

fn read_der_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), RfbError> {
    if input.len() < 2 {
        return Err(RfbError::Protocol("truncated ASN.1 DER TLV".to_string()));
    }
    let tag = input[0];
    let len_byte = input[1];
    let (len, header_len) = if len_byte & 0x80 == 0 {
        (usize::from(len_byte), 2)
    } else {
        let count = usize::from(len_byte & 0x7f);
        if count == 0 || count > 4 || input.len() < 2 + count {
            return Err(RfbError::Protocol(
                "invalid ASN.1 DER long length".to_string(),
            ));
        }
        let mut len = 0usize;
        for &b in &input[2..2 + count] {
            len = (len << 8) | usize::from(b);
        }
        (len, 2 + count)
    };
    let end = header_len
        .checked_add(len)
        .filter(|&e| e <= input.len())
        .ok_or_else(|| RfbError::Protocol("ASN.1 DER value exceeds buffer".to_string()))?;
    Ok((tag, &input[header_len..end], &input[end..]))
}

fn parse_der_positive_uint(bytes: &[u8]) -> Result<BigUint, RfbError> {
    if bytes.is_empty() || (bytes[0] & 0x80) != 0 {
        return Err(RfbError::Protocol(
            "invalid or negative ASN.1 DER INTEGER".to_string(),
        ));
    }
    Ok(BigUint::from_bytes_be(bytes))
}

fn fill_nonzero_random(out: &mut [u8]) -> Result<(), RfbError> {
    getrandom::fill(out)
        .map_err(|e| RfbError::Crypto(format!("OS CSPRNG failed for RSA padding: {e}")))?;
    let mut scratch = [0u8; 32];
    for byte in out.iter_mut() {
        while *byte == 0 {
            getrandom::fill(&mut scratch)
                .map_err(|e| RfbError::Crypto(format!("OS CSPRNG failed for RSA padding: {e}")))?;
            if let Some(&nz) = scratch.iter().find(|&&b| b != 0) {
                *byte = nz;
            }
        }
    }
    scratch.zeroize();
    Ok(())
}

fn to_padded_be(value: &BigUint, len: usize) -> Vec<u8> {
    let raw = value.to_bytes_be();
    if raw.len() >= len {
        raw[raw.len() - len..].to_vec()
    } else {
        let mut out = vec![0u8; len];
        out[len - raw.len()..].copy_from_slice(&raw);
        out
    }
}

// ---------------------------------------------------------------------------
// Server-Side Helpers (for Loopback & Unit Tests)
// ---------------------------------------------------------------------------

fn encode_der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(5 + body.len());
    out.push(tag);
    if body.len() < 0x80 {
        out.push(body.len() as u8);
    } else if body.len() <= 0xff {
        out.push(0x81);
        out.push(body.len() as u8);
    } else {
        out.push(0x82);
        out.extend_from_slice(&(body.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(body);
    out
}

fn encode_der_uint(val: &BigUint) -> Vec<u8> {
    let raw = val.to_bytes_be();
    let mut body = Vec::with_capacity(raw.len() + 1);
    if raw.is_empty() {
        body.push(0);
    } else {
        if raw[0] & 0x80 != 0 {
            body.push(0);
        }
        body.extend_from_slice(&raw);
    }
    encode_der_tlv(0x02, &body)
}

/// Encode `(n, e)` as a PKCS#1 `RSAPublicKey` DER sequence (for tests).
pub fn encode_pkcs1_public_key_der(n: &BigUint, e: &BigUint) -> Vec<u8> {
    let mut seq = encode_der_uint(n);
    seq.extend_from_slice(&encode_der_uint(e));
    encode_der_tlv(0x30, &seq)
}

/// Encode `(n, e)` as an X.509 `SubjectPublicKeyInfo` DER sequence (for tests).
pub fn encode_spki_public_key_der(n: &BigUint, e: &BigUint) -> Vec<u8> {
    let mut alg_body = encode_der_tlv(0x06, OID_RSA_ENCRYPTION);
    alg_body.extend_from_slice(&[0x05, 0x00]); // NULL
    let alg_seq = encode_der_tlv(0x30, &alg_body);

    let pkcs1 = encode_pkcs1_public_key_der(n, e);
    let mut bit_body = Vec::with_capacity(1 + pkcs1.len());
    bit_body.push(0x00); // 0 unused bits
    bit_body.extend_from_slice(&pkcs1);
    let bit_str = encode_der_tlv(0x03, &bit_body);

    let mut outer = alg_seq;
    outer.extend_from_slice(&bit_str);
    encode_der_tlv(0x30, &outer)
}

/// Decrypt an RSAES-PKCS1-v1_5 ciphertext using private exponent `d` and modulus `n` (for tests).
pub fn decrypt_pkcs1_v15_for_test(
    ciphertext: &[u8],
    d: &BigUint,
    n: &BigUint,
) -> Result<Vec<u8>, RfbError> {
    let k = n.to_bytes_be().len();
    if ciphertext.len() != k {
        return Err(RfbError::Crypto("RSA ciphertext length mismatch".to_string()));
    }
    let c = BigUint::from_bytes_be(ciphertext);
    let m = c.modpow(d, n);
    let em = to_padded_be(&m, k);
    if em.len() < 11 || em[0] != 0x00 || em[1] != 0x02 {
        return Err(RfbError::Crypto("bad RSA PKCS#1 v1.5 header".to_string()));
    }
    let sep = em[2..]
        .iter()
        .position(|&b| b == 0x00)
        .ok_or_else(|| RfbError::Crypto("missing RSA PKCS#1 v1.5 separator".to_string()))?;
    if sep < 8 {
        return Err(RfbError::Crypto("RSA PKCS#1 v1.5 PS too short".to_string()));
    }
    Ok(em[2 + sep + 1..].to_vec())
}

/// Build a server Step 0 key reply wire message (`SendRSAResponseKeyRequest`, for tests).
pub fn encode_rsa_key_reply_for_test(der_pubkey: &[u8]) -> Vec<u8> {
    let pubkey_len = der_pubkey.len() as u16;
    let total_len = u32::from(pubkey_len) + 7;
    let mut out = Vec::with_capacity(4 + total_len as usize);
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
    out.extend_from_slice(&pubkey_len.to_be_bytes());
    out.extend_from_slice(der_pubkey);
    out.push(0x00);
    out
}

/// Build a server `SendLengthDataResponse` wire message for opcode 2 (for tests).
pub fn encode_rsa_srp_reply_for_test(srp_payload: &[u8]) -> Vec<u8> {
    let data_len = srp_payload.len() as u16;
    let total_len = u32::from(data_len) + 6;
    let mut out = Vec::with_capacity(4 + total_len as usize);
    out.extend_from_slice(&total_len.to_be_bytes());
    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x02]);
    out.extend_from_slice(&data_len.to_be_bytes());
    out.extend_from_slice(srp_payload);
    out
}

/// Fixed 1024-bit RSA test keypair `(n, e, d)` for fast deterministic unit & loopback tests.
pub fn test_rsa_1024_keypair() -> (BigUint, BigUint, BigUint) {
    // Two fixed 512-bit primes p and q (verified prime, gcd(e, (p-1)(q-1)) = 1 for e = 65537).
    const P_HEX: &str = concat!(
        "d8526ebd8df730dfce1d2a116dc8ae7a3b0c7ba445899a66136bf4c82393dc19",
        "9ba1efc2eb750010f447ddbb81fd6b05178f0f364414936e965a5fb07fc1e335"
    );
    const Q_HEX: &str = concat!(
        "c9ca42477aed573773c72754a6aee966fa03cce56cfe14170d454dbd9baac3bb",
        "ed338abfd9c401bcfd65d278c68f2dd10fe83e6fa664c98716e4a3e57e45e791"
    );
    let parse_hex = |h: &str| -> BigUint {
        let bytes: Vec<u8> = h
            .as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect();
        BigUint::from_bytes_be(&bytes)
    };
    let p = parse_hex(P_HEX);
    let q = parse_hex(Q_HEX);
    let n = &p * &q;
    let e = BigUint::from(65537u32);
    let one = BigUint::from(1u8);
    let phi = (&p - &one) * (&q - &one);
    let d = e
        .modinv(&phi)
        .expect("fixed test primes must be coprime to e=65537");
    (n, e, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn der_parsers_handle_both_pkcs1_and_spki_and_pkcs1_v15_roundtrips() {
        let (n, e, d) = test_rsa_1024_keypair();
        assert_eq!(n.to_bytes_be().len(), 128);

        let pkcs1_der = encode_pkcs1_public_key_der(&n, &e);
        let spki_der = encode_spki_public_key_der(&n, &e);

        let key_pkcs1 = RsaPublicKey::from_der(&pkcs1_der).unwrap();
        let key_spki = RsaPublicKey::from_der(&spki_der).unwrap();
        assert_eq!(key_pkcs1.n, n);
        assert_eq!(key_pkcs1.e, e);
        assert_eq!(key_spki.n, n);
        assert_eq!(key_spki.e, e);
        assert_eq!(key_pkcs1.modulus_len, 128);
        assert_eq!(key_pkcs1.fingerprint_colon_hex().len(), 32 * 3 - 1);

        let plaintext = b"\x00\x00\x00\x0e\x00\x00\x00\x04alex\x00\x00\x00";
        let ct = key_spki.encrypt_pkcs1_v15(plaintext).unwrap();
        assert_eq!(ct.len(), 128);
        let pt = decrypt_pkcs1_v15_for_test(&ct, &d, &n).unwrap();
        assert_eq!(pt, plaintext);
    }

    #[test]
    fn rsa_wire_framing_matches_screensharingd_layout() {
        let (n, e, _) = test_rsa_1024_keypair();
        let req = encode_rsa_key_request();
        assert_eq!(&req[0..4], &10u32.to_be_bytes());
        assert_eq!(&req[4..6], &1u16.to_be_bytes());
        assert_eq!(&req[6..10], b"RSA1");
        assert_eq!(&req[10..12], &0u16.to_be_bytes());

        let der = encode_pkcs1_public_key_der(&n, &e);
        let reply = encode_rsa_key_reply_for_test(&der);
        let outer_len = u32::from_be_bytes(reply[0..4].try_into().unwrap()) as usize;
        assert_eq!(outer_len, der.len() + 7);
        let parsed_key = parse_rsa_key_reply(&reply[4..]).unwrap();
        assert_eq!(parsed_key.n, n);

        let pkt = encode_rsa_srp_packet(b"hello-srp").unwrap();
        assert_eq!(u32::from_be_bytes(pkt[0..4].try_into().unwrap()), 19);
        assert_eq!(&pkt[6..10], b"RSA1");
        assert_eq!(u16::from_be_bytes(pkt[10..12].try_into().unwrap()), 2);
        assert_eq!(u16::from_be_bytes(pkt[12..14].try_into().unwrap()), 9);
        assert_eq!(&pkt[14..], b"hello-srp");

        let srv_reply = encode_rsa_srp_reply_for_test(b"challenge-bytes");
        let parsed_srp = parse_rsa_srp_reply(&srv_reply[4..]).unwrap();
        assert_eq!(parsed_srp, b"challenge-bytes");
    }

    #[test]
    fn rsa_fingerprint_normalization_and_short_format() {
        let canonical = "76:01:01:cd:41:33:77:86:60:6a:7f:de:d2:45:68:71:be:94:fd:41:a7:63:7e:ce:bf:b1:8e:68:f9:65:c6:04";
        let upper_no_colons =
            " 760101CD41337786606A7FDED2456871BE94FD41A7637ECEBFB18E68F965C604 \n";
        let dashed = "76-01-01-cd-41-33-77-86-60-6a-7f-de-d2-45-68-71-be-94-fd-41-a7-63-7e-ce-bf-b1-8e-68-f9-65-c6-04";

        assert_eq!(normalize_rsa_fingerprint(upper_no_colons), canonical);
        assert_eq!(normalize_rsa_fingerprint(dashed), canonical);
        assert_eq!(normalize_rsa_fingerprint(canonical), canonical);
        assert_eq!(short_rsa_fingerprint(upper_no_colons), "76:01:01:cd…65:c6:04");
    }
}
