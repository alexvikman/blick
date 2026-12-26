//! Pure-Rust Apple `RFB 003.889` Security Type `36` (`0x24`) SRP-6a authentication
//! (`SRP-RFC5054-4096-SHA512-PBKDF2` + SASL-SRP buffer framing).
//!
//! Wire flow after the client selects security type `36`:
//! 1. Client -> Server: `[outer_len: u32 BE][inner_len: u32 BE]["%s%s%s%o"]`
//!    (`authzid`, `authcid`, `cn`, `cb`).
//! 2. Server -> Client: `[outer_len: u32 BE][inner_len: u32 BE]["%c%m%m%o%m%q%s"]`
//!    (`flags`, `N`, `g`, `salt`, `B`, `iterations`, `server_options`).
//! 3. Client -> Server: `[outer_len: u32 BE][inner_len: u32 BE]["%m%-o%s%-o"]`
//!    (`A`, `M1`, `client_options`, `cIV`).
//! 4. Server -> Client: `[outer_len: u32 BE][inner_len: u32 BE]["%o%o%s%u"]`
//!    (`M2`, `sIV`, `sid`, `ttl`).
//! 5. Standard RFB `SecurityResult` (`u32 BE = 0`), followed by `0x44f` record-layer rekey
//!    wrapped with `SHA-256(K)[0..16]`.

use num_bigint::BigUint;
use sha2::{Digest as _, Sha256, Sha512};
use zeroize::{Zeroize, Zeroizing};

use crate::RfbError;

/// RFB Security Type `36` (`0x24`): Apple SASL-SRP (`SRP-RFC5054-4096-SHA512-PBKDF2`).
pub const SEC_APPLE_SRP: u8 = 36;

/// Maximum accepted SRP message size (matching `screensharingd`'s 32 KiB limit).
pub const MAX_SRP_MESSAGE_BYTES: usize = 32_768;

/// Maximum accepted PBKDF2 iterations (protects against DoS from malicious servers).
const MAX_PBKDF2_ITERATIONS: u64 = 5_000_000;

/// Derived key length (bytes) used by macOS OpenDirectory `SALTED-SHA512-PBKDF2`.
pub const PBKDF2_DK_LEN: usize = 128;

/// Default client options echoed back in Step 2 (required by macOS `LayerInit`).
pub const DEFAULT_SRP_CLIENT_OPTIONS: &str =
    "mda=SHA-512,replay_detection,conf+int=ChaCha20-Poly1305,kdf=SALTED-SHA512-PBKDF2,maxbuffersize=2147483643";

/// Parsed Server Step 1 challenge (`"%c%m%m%o%m%q%s"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrpChallenge {
    pub flags: u8,
    pub n: BigUint,
    pub g: BigUint,
    pub salt: Vec<u8>,
    pub b: BigUint,
    pub iterations: u64,
    pub server_options: String,
}

/// Parsed Server Step 2 verification reply (`"%o%o%s%u"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrpServerVerify {
    pub m2: Vec<u8>,
    pub server_iv: Vec<u8>,
    pub session_id: String,
    pub ttl: u32,
}

/// Pending client-side SRP state awaiting Server Step 2 (`M2`) mutual authentication.
pub struct SrpPendingVerify {
    expected_m2: Zeroizing<[u8; 64]>,
    wrap_key: Zeroizing<[u8; 16]>,
}

impl SrpPendingVerify {
    /// Verify the server's `M2` proof in constant time and return the 16-byte AES record wrap key
    /// (`SHA-256(K)[0..16]`).
    pub fn verify_server(self, reply: &SrpServerVerify) -> Result<Zeroizing<[u8; 16]>, RfbError> {
        if reply.m2.len() != 64 || !ct_eq(&reply.m2, self.expected_m2.as_slice()) {
            return Err(RfbError::AuthFailed(
                "SRP mutual authentication failed (server proof M2 mismatch)".to_string(),
            ));
        }
        Ok(self.wrap_key)
    }
}

// ---------------------------------------------------------------------------
// SASL-SRP Wire Buffer Encoding & Decoding
// ---------------------------------------------------------------------------

struct SrpBufWriter {
    fields: Vec<u8>,
}

impl SrpBufWriter {
    fn new() -> Self {
        Self {
            fields: Vec::with_capacity(640),
        }
    }

    fn write_u8(&mut self, v: u8) {
        self.fields.push(v);
    }

    fn write_u32(&mut self, v: u32) {
        self.fields.extend_from_slice(&v.to_be_bytes());
    }

    fn write_u64(&mut self, v: u64) {
        self.fields.extend_from_slice(&v.to_be_bytes());
    }

    fn write_str(&mut self, s: &str) -> Result<(), RfbError> {
        let bytes = s.as_bytes();
        let len = u16::try_from(bytes.len())
            .map_err(|_| RfbError::Protocol("SRP UTF-8 string exceeds u16 length".to_string()))?;
        self.fields.extend_from_slice(&len.to_be_bytes());
        self.fields.extend_from_slice(bytes);
        Ok(())
    }

    fn write_os(&mut self, bytes: &[u8]) -> Result<(), RfbError> {
        let len = u8::try_from(bytes.len())
            .map_err(|_| RfbError::Protocol("SRP octet string exceeds u8 length".to_string()))?;
        self.fields.push(len);
        self.fields.extend_from_slice(bytes);
        Ok(())
    }

    fn write_mpi(&mut self, val: &BigUint) -> Result<(), RfbError> {
        let bytes = if val == &BigUint::from(0u8) {
            Vec::new()
        } else {
            val.to_bytes_be()
        };
        let len = u16::try_from(bytes.len())
            .map_err(|_| RfbError::Protocol("SRP MPI exceeds u16 length".to_string()))?;
        self.fields.extend_from_slice(&len.to_be_bytes());
        self.fields.extend_from_slice(&bytes);
        Ok(())
    }

    /// Wrap as `[outer_len: u32 BE][inner_len: u32 BE][fields]` for TCP transmission.
    fn finish_framed(self) -> Vec<u8> {
        let inner_len = self.fields.len() as u32;
        let outer_len = inner_len + 4;
        let mut out = Vec::with_capacity(8 + self.fields.len());
        out.extend_from_slice(&outer_len.to_be_bytes());
        out.extend_from_slice(&inner_len.to_be_bytes());
        out.extend_from_slice(&self.fields);
        out
    }
}

struct SrpBufReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> SrpBufReader<'a> {
    fn new(raw: &'a [u8]) -> Result<Self, RfbError> {
        if raw.len() < 4 {
            return Err(RfbError::Protocol(format!(
                "SRP buffer too short ({} bytes)",
                raw.len()
            )));
        }
        let inner_len = u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]) as usize;
        if inner_len != raw.len() - 4 {
            return Err(RfbError::Protocol(format!(
                "SRP buffer length mismatch (declared {inner_len}, actual {})",
                raw.len() - 4
            )));
        }
        Ok(Self {
            data: &raw[4..],
            pos: 0,
        })
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], RfbError> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|&e| e <= self.data.len())
            .ok_or_else(|| RfbError::Protocol("truncated SRP buffer field".to_string()))?;
        let slice = &self.data[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, RfbError> {
        Ok(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Result<u32, RfbError> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, RfbError> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_os(&mut self) -> Result<Vec<u8>, RfbError> {
        let len = usize::from(self.read_u8()?);
        Ok(self.take(len)?.to_vec())
    }

    fn read_mpi(&mut self) -> Result<BigUint, RfbError> {
        let b = self.take(2)?;
        let len = usize::from(u16::from_be_bytes([b[0], b[1]]));
        let raw = self.take(len)?;
        Ok(BigUint::from_bytes_be(raw))
    }

    fn read_str(&mut self) -> Result<String, RfbError> {
        let b = self.take(2)?;
        let len = usize::from(u16::from_be_bytes([b[0], b[1]]));
        let raw = self.take(len)?;
        String::from_utf8(raw.to_vec())
            .map_err(|_| RfbError::Protocol("invalid UTF-8 in SRP buffer string".to_string()))
    }

    fn finish(self) -> Result<(), RfbError> {
        if self.pos != self.data.len() {
            return Err(RfbError::Protocol(format!(
                "trailing {} bytes in SRP buffer",
                self.data.len() - self.pos
            )));
        }
        Ok(())
    }
}

/// Build Client Step 1 (`"%s%s%s%o"`): `authzid = ""`, `authcid = username`, `cn = ""`, `cb = b""`.
pub fn encode_srp_step1_request(username: &str) -> Result<Vec<u8>, RfbError> {
    let mut w = SrpBufWriter::new();
    w.write_str("")?;
    w.write_str(username)?;
    w.write_str("")?;
    w.write_os(&[])?;
    Ok(w.finish_framed())
}

/// Parse Server Step 1 challenge payload (`"%c%m%m%o%m%q%s"`, excluding outer 4-byte TCP length).
pub fn parse_srp_step1_challenge(payload: &[u8]) -> Result<SrpChallenge, RfbError> {
    let mut r = SrpBufReader::new(payload)?;
    let flags = r.read_u8()?;
    let n = r.read_mpi()?;
    let g = r.read_mpi()?;
    let salt = r.read_os()?;
    let b = r.read_mpi()?;
    let iterations = r.read_u64()?;
    let server_options = r.read_str()?;
    r.finish()?;
    Ok(SrpChallenge {
        flags,
        n,
        g,
        salt,
        b,
        iterations,
        server_options,
    })
}

/// Build Client Step 2 (`"%m%-o%s%-o"`): `A`, `M1`, `client_options`, `cIV`.
pub fn encode_srp_step2_response(
    client_pub: &BigUint,
    m1: &[u8; 64],
    client_options: &str,
    client_iv: &[u8; 16],
) -> Result<Vec<u8>, RfbError> {
    let mut w = SrpBufWriter::new();
    w.write_mpi(client_pub)?;
    w.write_os(m1)?;
    w.write_str(client_options)?;
    w.write_os(client_iv)?;
    Ok(w.finish_framed())
}

/// Parse Server Step 2 verification payload (`"%o%o%s%u"`, excluding outer 4-byte TCP length).
pub fn parse_srp_step2_verify(payload: &[u8]) -> Result<SrpServerVerify, RfbError> {
    let mut r = SrpBufReader::new(payload)?;
    let m2 = r.read_os()?;
    let server_iv = r.read_os()?;
    let session_id = r.read_str()?;
    let ttl = r.read_u32()?;
    r.finish()?;
    Ok(SrpServerVerify {
        m2,
        server_iv,
        session_id,
        ttl,
    })
}

// ---------------------------------------------------------------------------
// Pure-Rust PBKDF2-HMAC-SHA512 (RFC 2898 / RFC 8018)
// ---------------------------------------------------------------------------

const SHA512_BLOCK_LEN: usize = 128;
const SHA512_OUT_LEN: usize = 64;

fn hmac_sha512_pads(key: &[u8]) -> ([u8; SHA512_BLOCK_LEN], [u8; SHA512_BLOCK_LEN]) {
    let mut key_block = [0u8; SHA512_BLOCK_LEN];
    if key.len() > SHA512_BLOCK_LEN {
        let digest = Sha512::digest(key);
        key_block[..SHA512_OUT_LEN].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; SHA512_BLOCK_LEN];
    let mut opad = [0x5cu8; SHA512_BLOCK_LEN];
    for i in 0..SHA512_BLOCK_LEN {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    key_block.zeroize();
    (ipad, opad)
}

#[inline]
fn hmac_sha512_with_states(
    inner_base: &Sha512,
    outer_base: &Sha512,
    data: &[u8],
) -> [u8; SHA512_OUT_LEN] {
    let mut inner = inner_base.clone();
    inner.update(data);
    let inner_hash = inner.finalize();
    let mut outer = outer_base.clone();
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Compute `PBKDF2-HMAC-SHA512(password, salt, iterations)` into `out`.
pub fn pbkdf2_hmac_sha512(password: &[u8], salt: &[u8], iterations: u64, out: &mut [u8]) {
    if out.is_empty() || iterations == 0 {
        return;
    }
    let (mut ipad, mut opad) = hmac_sha512_pads(password);
    let mut inner_base = Sha512::new();
    inner_base.update(ipad);
    let mut outer_base = Sha512::new();
    outer_base.update(opad);
    ipad.zeroize();
    opad.zeroize();

    for (block_idx, chunk) in out.chunks_mut(SHA512_OUT_LEN).enumerate() {
        let counter = (block_idx as u32) + 1;
        let mut inner = inner_base.clone();
        inner.update(salt);
        inner.update(counter.to_be_bytes());
        let first_inner = inner.finalize();
        let mut outer = outer_base.clone();
        outer.update(first_inner);
        let mut u: [u8; SHA512_OUT_LEN] = outer.finalize().into();
        let mut t = u;

        for _ in 1..iterations {
            u = hmac_sha512_with_states(&inner_base, &outer_base, &u);
            for (dst, &src) in t.iter_mut().zip(u.iter()) {
                *dst ^= src;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
        u.zeroize();
        t.zeroize();
    }
}

// ---------------------------------------------------------------------------
// Apple CoreCrypto-Compatible SRP-6a (RFC 5054 + SHA-512 + PBKDF2)
// ---------------------------------------------------------------------------

fn pad_be(val: &BigUint, len: usize) -> Vec<u8> {
    let raw = val.to_bytes_be();
    if raw.len() >= len {
        raw[raw.len() - len..].to_vec()
    } else {
        let mut out = vec![0u8; len];
        out[len - raw.len()..].copy_from_slice(&raw);
        out
    }
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[first..]
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Derive macOS OpenDirectory `SRP-RFC5054-4096-SHA512-PBKDF2` scalar `x`:
/// `dk = PBKDF2-HMAC-SHA512(password, salt, iterations, 128 bytes)`
/// `x  = SHA-512(salt || SHA-512(":" || dk))`
fn derive_apple_srp_x(password: &str, salt: &[u8], iterations: u64) -> BigUint {
    let mut dk = Zeroizing::new([0u8; PBKDF2_DK_LEN]);
    pbkdf2_hmac_sha512(password.as_bytes(), salt, iterations, dk.as_mut());

    // Apple screensharingd passes username = "" to ccsrp_server_compute_session,
    // so inner digest is SHA-512("" || ":" || dk).
    let mut inner = Sha512::new();
    inner.update(b":");
    inner.update(dk.as_slice());
    let mut inner_hash: [u8; 64] = inner.finalize().into();

    let mut outer = Sha512::new();
    outer.update(salt);
    outer.update(inner_hash);
    let mut x_bytes: [u8; 64] = outer.finalize().into();
    inner_hash.zeroize();

    let x = BigUint::from_bytes_be(&x_bytes);
    x_bytes.zeroize();
    x
}

fn compute_k(n: &BigUint, g: &BigUint, n_len: usize) -> BigUint {
    let n_pad = pad_be(n, n_len);
    let g_pad = pad_be(g, n_len);
    let mut h = Sha512::new();
    h.update(&n_pad);
    h.update(&g_pad);
    BigUint::from_bytes_be(&h.finalize())
}

fn compute_u(a_pad: &[u8], b_pad: &[u8]) -> BigUint {
    let mut h = Sha512::new();
    h.update(a_pad);
    h.update(b_pad);
    BigUint::from_bytes_be(&h.finalize())
}

fn compute_session_key_k(s: &BigUint) -> Zeroizing<[u8; 64]> {
    // CoreCrypto `ccsrp` hashes S with leading zero bytes stripped (RFC 5054 / ccsrp_generate_K).
    let mut s_raw = s.to_bytes_be();
    let k: [u8; 64] = Sha512::digest(strip_leading_zeros(&s_raw)).into();
    s_raw.zeroize();
    Zeroizing::new(k)
}

fn compute_m1(
    n: &BigUint,
    g: &BigUint,
    n_len: usize,
    salt: &[u8],
    a_pad: &[u8],
    b_pad: &[u8],
    k_session: &[u8; 64],
) -> [u8; 64] {
    let hn: [u8; 64] = Sha512::digest(pad_be(n, n_len)).into();
    let hg: [u8; 64] = Sha512::digest(pad_be(g, n_len)).into();
    let mut h_xor = [0u8; 64];
    for i in 0..64 {
        h_xor[i] = hn[i] ^ hg[i];
    }
    // Apple screensharingd passes username = "" to ccsrp_server_compute_session.
    let h_user: [u8; 64] = Sha512::digest(b"").into();

    let mut m1 = Sha512::new();
    m1.update(h_xor);
    m1.update(h_user);
    m1.update(salt);
    m1.update(a_pad);
    m1.update(b_pad);
    m1.update(k_session);
    m1.finalize().into()
}

fn compute_m2(a_pad: &[u8], m1: &[u8; 64], k_session: &[u8; 64]) -> [u8; 64] {
    let mut m2 = Sha512::new();
    m2.update(a_pad);
    m2.update(m1);
    m2.update(k_session);
    m2.finalize().into()
}

fn derive_record_wrap_key(k_session: &[u8; 64]) -> Zeroizing<[u8; 16]> {
    // Confirmed from screensharingd SendSRPChallenge: SHA-256(K)[0..16].
    let mut digest: [u8; 32] = Sha256::digest(k_session).into();
    let mut wrap = [0u8; 16];
    wrap.copy_from_slice(&digest[..16]);
    digest.zeroize();
    Zeroizing::new(wrap)
}

/// Validate a Server Step 1 challenge and compute Client Step 2 (`A`, `M1`, options, `cIV`)
/// plus the pending verification state (`M2`, AES record wrap key).
pub fn compute_srp_client_response(
    challenge: &SrpChallenge,
    password: &str,
) -> Result<(Vec<u8>, SrpPendingVerify), RfbError> {
    let mut a_bytes = [0u8; 32];
    let mut client_iv = [0u8; 16];
    getrandom::fill(&mut a_bytes)
        .map_err(|e| RfbError::Crypto(format!("OS CSPRNG failed for SRP secret: {e}")))?;
    getrandom::fill(&mut client_iv)
        .map_err(|e| RfbError::Crypto(format!("OS CSPRNG failed for SRP cIV: {e}")))?;

    let res = compute_srp_client_response_deterministic(
        challenge,
        password,
        &a_bytes,
        &client_iv,
    );
    a_bytes.zeroize();
    client_iv.zeroize();
    res
}

fn compute_srp_client_response_deterministic(
    challenge: &SrpChallenge,
    password: &str,
    client_priv_bytes: &[u8],
    client_iv: &[u8; 16],
) -> Result<(Vec<u8>, SrpPendingVerify), RfbError> {
    let n_len = challenge.n.to_bytes_be().len();
    if !(128..=1024).contains(&n_len) || !challenge.n.bit(0) {
        return Err(RfbError::Protocol(format!(
            "unsupported SRP prime length or parity ({n_len} bytes)"
        )));
    }
    if challenge.g < BigUint::from(2u8) || challenge.g >= challenge.n {
        return Err(RfbError::Protocol("invalid SRP generator".to_string()));
    }
    let zero = BigUint::from(0u8);
    if &challenge.b % &challenge.n == zero {
        return Err(RfbError::Protocol(
            "invalid SRP server public key (B == 0 mod N)".to_string(),
        ));
    }
    if challenge.salt.is_empty() {
        return Err(RfbError::Protocol("empty SRP salt".to_string()));
    }
    if challenge.iterations == 0 || challenge.iterations > MAX_PBKDF2_ITERATIONS {
        return Err(RfbError::Protocol(format!(
            "unsupported SRP PBKDF2 iteration count ({})",
            challenge.iterations
        )));
    }

    let a_priv = BigUint::from_bytes_be(client_priv_bytes);
    if a_priv == zero {
        return Err(RfbError::Crypto(
            "degenerate SRP client private key".to_string(),
        ));
    }
    let a_pub = challenge.g.modpow(&a_priv, &challenge.n);
    if &a_pub % &challenge.n == zero {
        return Err(RfbError::Crypto("degenerate SRP client public key".to_string()));
    }

    let a_pad = pad_be(&a_pub, n_len);
    let b_pad = pad_be(&challenge.b, n_len);

    let k_mult = compute_k(&challenge.n, &challenge.g, n_len);
    let u = compute_u(&a_pad, &b_pad);
    if u == zero {
        return Err(RfbError::Crypto("degenerate SRP scrambling parameter u=0".to_string()));
    }

    let x = derive_apple_srp_x(password, &challenge.salt, challenge.iterations);
    let gx = challenge.g.modpow(&x, &challenge.n);
    let kgx = (&k_mult * &gx) % &challenge.n;
    let base = (&challenge.b + &challenge.n - &kgx) % &challenge.n;
    let exp = &a_priv + (&u * &x);
    let s = base.modpow(&exp, &challenge.n);

    let k_session = compute_session_key_k(&s);
    let m1 = compute_m1(
        &challenge.n,
        &challenge.g,
        n_len,
        &challenge.salt,
        &a_pad,
        &b_pad,
        &k_session,
    );
    let expected_m2 = Zeroizing::new(compute_m2(&a_pad, &m1, &k_session));
    let wrap_key = derive_record_wrap_key(&k_session);

    let wire = encode_srp_step2_response(&a_pub, &m1, DEFAULT_SRP_CLIENT_OPTIONS, client_iv)?;
    Ok((
        wire,
        SrpPendingVerify {
            expected_m2,
            wrap_key,
        },
    ))
}

// ---------------------------------------------------------------------------
// Server-Side Helpers (for Loopback & Cryptographic Self-Tests)
// ---------------------------------------------------------------------------

/// Build a Server Step 1 challenge (`"%c%m%m%o%m%q%s"`) for loopback & unit testing.
pub fn encode_srp_step1_challenge(challenge: &SrpChallenge) -> Result<Vec<u8>, RfbError> {
    let mut w = SrpBufWriter::new();
    w.write_u8(challenge.flags);
    w.write_mpi(&challenge.n)?;
    w.write_mpi(&challenge.g)?;
    w.write_os(&challenge.salt)?;
    w.write_mpi(&challenge.b)?;
    w.write_u64(challenge.iterations);
    w.write_str(&challenge.server_options)?;
    Ok(w.finish_framed())
}

/// Build a Server Step 2 verification message (`"%o%o%s%u"`) for loopback & unit testing.
pub fn encode_srp_step2_verify(reply: &SrpServerVerify) -> Result<Vec<u8>, RfbError> {
    let mut w = SrpBufWriter::new();
    w.write_os(&reply.m2)?;
    w.write_os(&reply.server_iv)?;
    w.write_str(&reply.session_id)?;
    w.write_u32(reply.ttl);
    Ok(w.finish_framed())
}

/// Parse Client Step 1 (`"%s%s%s%o"`) -> `(authzid, authcid, cn, cb)` for loopback testing.
pub fn parse_srp_step1_request(payload: &[u8]) -> Result<(String, String, String, Vec<u8>), RfbError> {
    let mut r = SrpBufReader::new(payload)?;
    let authzid = r.read_str()?;
    let authcid = r.read_str()?;
    let cn = r.read_str()?;
    let cb = r.read_os()?;
    r.finish()?;
    Ok((authzid, authcid, cn, cb))
}

/// Parse Client Step 2 (`"%m%-o%s%-o"`) -> `(A, M1, options, cIV)` for loopback testing.
pub fn parse_srp_step2_response(
    payload: &[u8],
) -> Result<(BigUint, Vec<u8>, String, Vec<u8>), RfbError> {
    let mut r = SrpBufReader::new(payload)?;
    let a = r.read_mpi()?;
    let m1 = r.read_os()?;
    let options = r.read_str()?;
    let c_iv = r.read_os()?;
    r.finish()?;
    Ok((a, m1, options, c_iv))
}

/// Server-side SRP-6a verifier & session evaluator used by loopback integration tests.
pub struct SrpTestServer {
    pub n: BigUint,
    pub g: BigUint,
    pub salt: Vec<u8>,
    pub iterations: u64,
    v: BigUint,
    b_priv: BigUint,
    pub b_pub: BigUint,
}

impl SrpTestServer {
    pub fn new(
        n: BigUint,
        g: BigUint,
        salt: Vec<u8>,
        iterations: u64,
        password: &str,
        b_priv_bytes: &[u8],
    ) -> Self {
        let n_len = n.to_bytes_be().len();
        let x = derive_apple_srp_x(password, &salt, iterations);
        let v = g.modpow(&x, &n);
        let b_priv = BigUint::from_bytes_be(b_priv_bytes);
        let k_mult = compute_k(&n, &g, n_len);
        let b_pub = (&k_mult * &v + g.modpow(&b_priv, &n)) % &n;
        Self {
            n,
            g,
            salt,
            iterations,
            v,
            b_priv,
            b_pub,
        }
    }

    pub fn challenge(&self) -> SrpChallenge {
        SrpChallenge {
            flags: 0,
            n: self.n.clone(),
            g: self.g.clone(),
            salt: self.salt.clone(),
            b: self.b_pub.clone(),
            iterations: self.iterations,
            server_options: DEFAULT_SRP_CLIENT_OPTIONS.to_string(),
        }
    }

    /// Verify Client Step 2 `(A, M1)` and return `(M2, wrap_key)` on success.
    pub fn verify_client(
        &self,
        a_pub: &BigUint,
        client_m1: &[u8],
    ) -> Result<([u8; 64], Zeroizing<[u8; 16]>), RfbError> {
        let n_len = self.n.to_bytes_be().len();
        let a_pad = pad_be(a_pub, n_len);
        let b_pad = pad_be(&self.b_pub, n_len);
        let u = compute_u(&a_pad, &b_pad);
        let vu = self.v.modpow(&u, &self.n);
        let base = (a_pub * &vu) % &self.n;
        let s = base.modpow(&self.b_priv, &self.n);
        let k_session = compute_session_key_k(&s);
        let expected_m1 = compute_m1(
            &self.n,
            &self.g,
            n_len,
            &self.salt,
            &a_pad,
            &b_pad,
            &k_session,
        );
        if client_m1.len() != 64 || !ct_eq(client_m1, &expected_m1) {
            return Err(RfbError::AuthFailed("bad SRP client proof M1".to_string()));
        }
        let m2 = compute_m2(&a_pad, &expected_m1, &k_session);
        let wrap_key = derive_record_wrap_key(&k_session);
        Ok((m2, wrap_key))
    }
}

/// RFC 5054 Appendix A 1024-bit safe prime (for fast unit & loopback tests).
pub const RFC5054_1024_N_HEX: &str = concat!(
    "EEAF0AB9ADB38DD69C33F80AFA8FC5E86072618775FF3C0B9EA2314C9C256576",
    "D674DF7496EA81D3383B4813D692C6E0E0D5D8E250B98BE48E495C1D6089DAD1",
    "5DC7D7B46154D6B6CE8EF4AD69B15D4982559B297BCF1885C529F566660E57EC",
    "68EDBC3C05726CC02FD4CBF4976EAA9AFD5138FE8376435B9FC61D2FC0EB06E3"
);

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_to_bytes(hex: &str) -> Vec<u8> {
        hex.as_bytes()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn pbkdf2_hmac_sha512_matches_known_vectors() {
        // Known vector: PBKDF2-HMAC-SHA512("password", "salt", 1, 64)
        let mut dk = [0u8; 64];
        pbkdf2_hmac_sha512(b"password", b"salt", 1, &mut dk);
        let expected = hex_to_bytes(concat!(
            "867f70cf1ade02cff3752599a3a53dc4af34c7a669815ae5d513554e1c8cf252",
            "c02d470a285a0501bad999bfe943c08f050235d7d68b1da55e63f73b60a57fce"
        ));
        assert_eq!(&dk[..], &expected[..]);

        // Known vector: PBKDF2-HMAC-SHA512("password", "salt", 2, 64)
        pbkdf2_hmac_sha512(b"password", b"salt", 2, &mut dk);
        let expected2 = hex_to_bytes(concat!(
            "e1d9c16aa681708a45f5c7c4e215ceb66e011a2e9f0040713f18aefdb866d53c",
            "f76cab2868a39b9f7840edce4fef5a82be67335c77a6068e04112754f27ccf4e"
        ));
        assert_eq!(&dk[..], &expected2[..]);
    }

    #[test]
    fn srp_full_handshake_succeeds_and_rejects_wrong_password_or_forged_m2() {
        let n = BigUint::from_bytes_be(&hex_to_bytes(RFC5054_1024_N_HEX));
        let g = BigUint::from(2u8);
        let salt = vec![0x5au8; 32];
        let server = SrpTestServer::new(n, g, salt, 64, "my-mac-password", &[0x33u8; 32]);

        // Step 1 wire roundtrip
        let req_wire = encode_srp_step1_request("alex").unwrap();
        let req_outer = u32::from_be_bytes(req_wire[0..4].try_into().unwrap()) as usize;
        assert_eq!(req_outer, req_wire.len() - 4);
        let (authzid, authcid, cn, cb) = parse_srp_step1_request(&req_wire[4..]).unwrap();
        assert_eq!(authzid, "");
        assert_eq!(authcid, "alex");
        assert_eq!(cn, "");
        assert!(cb.is_empty());

        // Server Step 1 challenge wire roundtrip
        let ch_wire = encode_srp_step1_challenge(&server.challenge()).unwrap();
        let ch = parse_srp_step1_challenge(&ch_wire[4..]).unwrap();
        assert_eq!(ch.iterations, 64);

        // Client Step 2 with right password -> matches server M1, server M2, and identical wrap key!
        let (step2_wire, pending) = compute_srp_client_response_deterministic(
            &ch,
            "my-mac-password",
            &[0x77u8; 32],
            &[0x11u8; 16],
        )
        .unwrap();
        let (a_pub, m1, opts, c_iv) = parse_srp_step2_response(&step2_wire[4..]).unwrap();
        assert_eq!(opts, DEFAULT_SRP_CLIENT_OPTIONS);
        assert_eq!(c_iv, vec![0x11u8; 16]);

        let (m2, server_wrap_key) = server.verify_client(&a_pub, &m1).unwrap();
        let verify_wire = encode_srp_step2_verify(&SrpServerVerify {
            m2: m2.to_vec(),
            server_iv: vec![0x22u8; 16],
            session_id: String::new(),
            ttl: 0,
        })
        .unwrap();
        let verify_parsed = parse_srp_step2_verify(&verify_wire[4..]).unwrap();
        let client_wrap_key = pending.verify_server(&verify_parsed).unwrap();
        assert_eq!(*client_wrap_key, *server_wrap_key);

        // Wrong password must fail server M1 check.
        let (bad_wire, _) = compute_srp_client_response_deterministic(
            &ch,
            "wrong-password",
            &[0x77u8; 32],
            &[0x11u8; 16],
        )
        .unwrap();
        let (bad_a, bad_m1, _, _) = parse_srp_step2_response(&bad_wire[4..]).unwrap();
        assert!(server.verify_client(&bad_a, &bad_m1).is_err());

        // Forged server M2 must fail client mutual auth.
        let (_, pending2) = compute_srp_client_response_deterministic(
            &ch,
            "my-mac-password",
            &[0x77u8; 32],
            &[0x11u8; 16],
        )
        .unwrap();
        let mut forged = verify_parsed;
        forged.m2[0] ^= 0xff;
        assert!(pending2.verify_server(&forged).is_err());
    }
}
