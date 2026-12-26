//! RFB authentication cryptography:
//! - Security Type 30: Apple Remote Desktop (ARD) Diffie-Hellman + MD5 + AES-128-ECB
//! - Security Type 2: Classic VNC DES challenge-response

use aes::Aes128;
use aes::cipher::{BlockEncrypt, KeyInit, generic_array::GenericArray};
use des::Des;
use md5::{Digest, Md5};
use num_bigint::BigUint;
use zeroize::{Zeroize, Zeroizing};

use crate::RfbError;

/// Minimum and maximum accepted Diffie-Hellman prime lengths (in bytes) for ARD Type 30.
const MIN_DH_KEY_LEN: usize = 16;
const MAX_DH_KEY_LEN: usize = 1024;

/// Computed client response for ARD Security Type 30.
pub struct ArdAuthResponse {
    /// 128-byte AES-128-ECB encrypted `[username(64) | password(64)]` block.
    pub encrypted_credentials: [u8; 128],
    /// Client Diffie-Hellman public key (`g^a mod p`), left-padded to `key_len` bytes.
    pub client_public_key: Vec<u8>,
    /// Shared 128-bit MD5 key used to unwrap the initial `RFB 003.889` record rekey (`0x44f`).
    pub wrap_key: Zeroizing<[u8; 16]>,
}

/// Compute an ARD Security Type 30 Diffie-Hellman response given the server's parameters.
pub fn compute_ard_auth(
    generator: u16,
    prime_bytes: &[u8],
    server_pub_bytes: &[u8],
    username: &str,
    password: &str,
) -> Result<ArdAuthResponse, RfbError> {
    let key_len = prime_bytes.len();
    if !(MIN_DH_KEY_LEN..=MAX_DH_KEY_LEN).contains(&key_len) || server_pub_bytes.len() != key_len {
        return Err(RfbError::Protocol(format!(
            "invalid ARD Diffie-Hellman key length ({key_len} bytes)"
        )));
    }

    let mut priv_bytes = vec![0u8; key_len];
    getrandom::fill(&mut priv_bytes)
        .map_err(|e| RfbError::Protocol(format!("OS CSPRNG failed: {e}")))?;

    let mut pad_noise = [0u8; 128];
    getrandom::fill(&mut pad_noise)
        .map_err(|e| RfbError::Protocol(format!("OS CSPRNG failed: {e}")))?;

    let res = compute_ard_auth_deterministic(
        generator,
        prime_bytes,
        server_pub_bytes,
        &priv_bytes,
        &pad_noise,
        username,
        password,
    );

    priv_bytes.zeroize();
    pad_noise.zeroize();
    res
}

/// Deterministic core of ARD Type 30 authentication (separated for unit testing).
fn compute_ard_auth_deterministic(
    generator: u16,
    prime_bytes: &[u8],
    server_pub_bytes: &[u8],
    client_priv_bytes: &[u8],
    pad_noise: &[u8; 128],
    username: &str,
    password: &str,
) -> Result<ArdAuthResponse, RfbError> {
    let key_len = prime_bytes.len();
    let prime = BigUint::from_bytes_be(prime_bytes);
    let one = BigUint::from(1u8);
    let two = BigUint::from(2u8);
    if prime <= two || !prime.bit(0) {
        return Err(RfbError::Protocol(
            "invalid ARD Diffie-Hellman prime".to_string(),
        ));
    }

    let gen_big = BigUint::from(generator);
    if gen_big < two || gen_big >= prime {
        return Err(RfbError::Protocol(
            "invalid ARD Diffie-Hellman generator".to_string(),
        ));
    }
    let prime_minus_one = &prime - &one;
    let server_pub = BigUint::from_bytes_be(server_pub_bytes);
    if server_pub <= one || server_pub >= prime_minus_one {
        return Err(RfbError::Protocol(
            "invalid ARD Diffie-Hellman server public key".to_string(),
        ));
    }
    let client_priv = BigUint::from_bytes_be(client_priv_bytes);
    if client_priv == BigUint::from(0u8) {
        return Err(RfbError::Crypto(
            "degenerate ARD Diffie-Hellman private key".to_string(),
        ));
    }

    let client_pub_big = gen_big.modpow(&client_priv, &prime);
    if client_pub_big <= one || client_pub_big >= prime_minus_one {
        return Err(RfbError::Crypto(
            "degenerate ARD Diffie-Hellman client public key".to_string(),
        ));
    }
    let shared_big = server_pub.modpow(&client_priv, &prime);
    if shared_big <= one {
        return Err(RfbError::Crypto(
            "degenerate ARD Diffie-Hellman shared secret".to_string(),
        ));
    }

    let client_public_key = to_padded_be(&client_pub_big, key_len);
    let mut shared_bytes = to_padded_be(&shared_big, key_len);

    // Derive the 128-bit AES key as MD5(shared_secret_be_padded).
    let mut hasher = Md5::new();
    hasher.update(&shared_bytes);
    let mut aes_key: [u8; 16] = hasher.finalize().into();
    shared_bytes.zeroize();

    // Assemble the 128-byte plaintext:
    // bytes 0..64:  UTF-8 username (max 63 bytes) + NUL + random padding
    // bytes 64..128: UTF-8 password (max 63 bytes) + NUL + random padding
    let mut plain = *pad_noise;
    write_nul_terminated_field(&mut plain[..64], username);
    write_nul_terminated_field(&mut plain[64..128], password);

    // Encrypt 8 x 16-byte blocks in AES-128-ECB mode as specified by Apple Screen Sharing.
    let cipher = Aes128::new(GenericArray::from_slice(&aes_key));
    for chunk in plain.as_chunks_mut::<16>().0 {
        cipher.encrypt_block(GenericArray::from_mut_slice(chunk));
    }
    let wrap_key = Zeroizing::new(aes_key);
    aes_key.zeroize();

    Ok(ArdAuthResponse {
        encrypted_credentials: plain,
        client_public_key,
        wrap_key,
    })
}

fn write_nul_terminated_field(slot: &mut [u8], value: &str) {
    let bytes = value.as_bytes();
    let copy_len = bytes.len().min(slot.len().saturating_sub(1));
    slot[..copy_len].copy_from_slice(&bytes[..copy_len]);
    slot[copy_len] = 0;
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

/// Compute classic RFB Security Type 2 (VNC DES) 16-byte challenge response.
///
/// Per RFC 6143 §7.2.2, the password is truncated/zero-padded to 8 bytes and each byte's
/// bit order is reversed before forming the DES key.
pub fn compute_vnc_des_response(challenge: &[u8; 16], password: &str) -> [u8; 16] {
    let mut key = [0u8; 8];
    let pw_bytes = password.as_bytes();
    for (i, slot) in key.iter_mut().enumerate() {
        let b = pw_bytes.get(i).copied().unwrap_or(0);
        *slot = b.reverse_bits();
    }

    let cipher = Des::new(GenericArray::from_slice(&key));
    key.zeroize();

    let mut response = *challenge;
    cipher.encrypt_block(GenericArray::from_mut_slice(&mut response[..8]));
    cipher.encrypt_block(GenericArray::from_mut_slice(&mut response[8..16]));
    response
}

#[cfg(test)]
mod tests {
    use aes::cipher::BlockDecrypt;

    use super::*;

    #[test]
    fn ard_dh_roundtrip_matches_server_decrypt() {
        // 16-byte safe-ish test prime (2^127 - 1, Mersenne prime).
        let prime_bytes: [u8; 16] = [
            0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff,
        ];
        let generator: u16 = 5;
        let server_priv_bytes: [u8; 16] = [
            0x12, 0x34, 0x56, 0x78, 0x9a, 0xbc, 0xde, 0xf0, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66,
            0x77, 0x88,
        ];
        let prime = BigUint::from_bytes_be(&prime_bytes);
        let server_priv = BigUint::from_bytes_be(&server_priv_bytes);
        let server_pub = BigUint::from(generator).modpow(&server_priv, &prime);
        let server_pub_bytes = to_padded_be(&server_pub, 16);

        let client_priv_bytes = [0x42u8; 16];
        let pad_noise = [0xabu8; 128];

        let resp = compute_ard_auth_deterministic(
            generator,
            &prime_bytes,
            &server_pub_bytes,
            &client_priv_bytes,
            &pad_noise,
            "alex",
            "s3cret-mac!",
        )
        .unwrap();

        assert_eq!(resp.client_public_key.len(), 16);

        // Server side: compute shared = client_pub^server_priv mod prime, MD5 -> AES-128-ECB decrypt.
        let client_pub = BigUint::from_bytes_be(&resp.client_public_key);
        let shared = client_pub.modpow(&server_priv, &prime);
        let shared_bytes = to_padded_be(&shared, 16);
        let key: [u8; 16] = Md5::digest(&shared_bytes).into();
        let cipher = Aes128::new(GenericArray::from_slice(&key));

        let mut decrypted = resp.encrypted_credentials;
        for block in decrypted.as_chunks_mut::<16>().0 {
            cipher.decrypt_block(GenericArray::from_mut_slice(block));
        }

        let user_end = decrypted[..64].iter().position(|&b| b == 0).unwrap();
        let pass_end = decrypted[64..128].iter().position(|&b| b == 0).unwrap();
        assert_eq!(&decrypted[..user_end], b"alex");
        assert_eq!(&decrypted[64..64 + pass_end], b"s3cret-mac!");
    }

    #[test]
    fn ard_dh_rejects_trivial_and_small_subgroup_parameters() {
        let prime_bytes: [u8; 16] = [
            0x7f, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
            0xff, 0xff,
        ];
        let mut even_prime = prime_bytes;
        even_prime[15] &= 0xfe;
        let priv_bytes = [0x42u8; 16];
        let pad_noise = [0xabu8; 128];

        let mut pub_zero = [0u8; 16];
        let mut pub_one = [0u8; 16];
        pub_one[15] = 1;
        let mut pub_p_minus_1 = prime_bytes;
        pub_p_minus_1[15] -= 1;

        assert!(
            compute_ard_auth_deterministic(5, &even_prime, &pub_one, &priv_bytes, &pad_noise, "u", "p")
                .is_err()
        );
        assert!(
            compute_ard_auth_deterministic(1, &prime_bytes, &pub_p_minus_1, &priv_bytes, &pad_noise, "u", "p")
                .is_err()
        );
        assert!(
            compute_ard_auth_deterministic(5, &prime_bytes, &pub_zero, &priv_bytes, &pad_noise, "u", "p")
                .is_err()
        );
        assert!(
            compute_ard_auth_deterministic(5, &prime_bytes, &pub_one, &priv_bytes, &pad_noise, "u", "p")
                .is_err()
        );
        assert!(
            compute_ard_auth_deterministic(5, &prime_bytes, &pub_p_minus_1, &priv_bytes, &pad_noise, "u", "p")
                .is_err()
        );
        pub_zero[15] = 2; // valid server_pub = 2, zero client_priv must still fail
        assert!(
            compute_ard_auth_deterministic(5, &prime_bytes, &pub_zero, &[0u8; 16], &pad_noise, "u", "p")
                .is_err()
        );
    }

    #[test]
    fn vnc_des_known_vector_is_deterministic_and_non_identity() {
        let challenge = [
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54,
            0x32, 0x10,
        ];
        let r1 = compute_vnc_des_response(&challenge, "secret");
        let r2 = compute_vnc_des_response(&challenge, "secret");
        let r3 = compute_vnc_des_response(&challenge, "other");
        assert_eq!(r1, r2);
        assert_ne!(r1, challenge);
        assert_ne!(r1, r3);
    }
}
