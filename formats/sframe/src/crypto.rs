//! RFC 9605 §4.3–4.5 SFrame key derivation, authenticated encryption, and replay protection.

use std::collections::BTreeSet;

use aes::cipher::{KeyIvInit, StreamCipher};
use aes_gcm::{
    Aes128Gcm, Aes256Gcm,
    aead::{Aead, KeyInit, Payload},
};
use bytes::{Bytes, BytesMut};
use hmac::{Hmac, Mac};
use ring::hkdf;
use sha2::{Digest, Sha256};
use wire_codec::{ByteWriter, WireDecode, WireEncode};

use crate::{
    errors::{SFrameError, SFrameResult},
    header::{SFrameCipherSuite, SFrameHeader},
};

type Aes128Ctr = ctr::Ctr128BE<aes::Aes128>;
type HmacSha256 = Hmac<Sha256>;

const MAX_REPLAY_WINDOW: usize = 128;

fn hkdf_derive(
    suite: SFrameCipherSuite,
    ikm: &[u8],
    info: &[u8],
    out: &mut [u8],
) -> SFrameResult<()> {
    let alg = match suite {
        SFrameCipherSuite::Aes256GcmSha512_128 => hkdf::HKDF_SHA512,
        _ => hkdf::HKDF_SHA256,
    };
    let salt = hkdf::Salt::new(alg, b"");
    let prk = salt.extract(ikm);
    let info_slices = [info];
    let okm = prk
        .expand(&info_slices, SliceLen(out.len()))
        .map_err(|_| SFrameError::Crypto("HKDF expand failed"))?;
    okm.fill(out)
        .map_err(|_| SFrameError::Crypto("HKDF fill failed"))
}

struct SliceLen(usize);

impl hkdf::KeyType for SliceLen {
    fn len(&self) -> usize {
        self.0
    }
}

fn sframe_label(base: &[u8], key_id: u64, suite: SFrameCipherSuite) -> Vec<u8> {
    let mut out = Vec::with_capacity(base.len() + 10);
    out.extend_from_slice(base);
    out.extend_from_slice(&key_id.to_be_bytes());
    out.extend_from_slice(&suite.to_u16().to_be_bytes());
    out
}

fn xor_nonce(salt: &[u8; 12], counter: u64) -> [u8; 12] {
    let mut nonce = *salt;
    let ctr = counter.to_be_bytes();
    for i in 0..8 {
        nonce[4 + i] ^= ctr[i];
    }
    nonce
}

fn scrub_bytes(buf: &mut [u8]) {
    for b in buf {
        unsafe { std::ptr::write_volatile(b, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Zero-on-drop RFC 9605 encryption/decryption context for a single `(cipher_suite, key_id)`.
pub struct SFrameKeyContext {
    suite: SFrameCipherSuite,
    key_id: u64,
    enc_key: Vec<u8>,
    salt: [u8; 12],
    auth_key: Option<Vec<u8>>,
    next_counter: u64,
    highest_seen: Option<u64>,
    seen_window: BTreeSet<u64>,
}

impl std::fmt::Debug for SFrameKeyContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SFrameKeyContext")
            .field("suite", &self.suite)
            .field("key_id", &self.key_id)
            .field("next_counter", &self.next_counter)
            .finish_non_exhaustive()
    }
}

impl Drop for SFrameKeyContext {
    fn drop(&mut self) {
        scrub_bytes(&mut self.enc_key);
        scrub_bytes(&mut self.salt);
        if let Some(auth) = &mut self.auth_key {
            scrub_bytes(auth);
        }
    }
}

impl SFrameKeyContext {
    /// Derive SFrame encryption, salt, and (for CTR+HMAC) authentication keys per RFC 9605 §4.3.
    pub fn from_base_key(
        suite: SFrameCipherSuite,
        key_id: u64,
        base_key: &[u8],
    ) -> SFrameResult<Self> {
        let expected = suite.hash_len();
        if base_key.len() < 16 {
            return Err(SFrameError::InvalidKeyLength {
                expected,
                actual: base_key.len(),
            });
        }
        let secret_label = sframe_label(b"SFrame 1.0 Secret key ", key_id, suite);
        let mut sframe_secret = vec![0u8; suite.hash_len()];
        hkdf_derive(suite, base_key, &secret_label, &mut sframe_secret)?;

        let mut enc_key = vec![0u8; suite.key_len()];
        hkdf_derive(
            suite,
            &sframe_secret,
            &sframe_label(b"SFrame 1.0 Secret key ", key_id, suite),
            &mut enc_key,
        )?;
        let mut salt = [0u8; 12];
        hkdf_derive(
            suite,
            &sframe_secret,
            &sframe_label(b"SFrame 1.0 Secret salt ", key_id, suite),
            &mut salt,
        )?;
        let auth_key = if suite.is_ctr_hmac() {
            let mut ak = vec![0u8; suite.hash_len()];
            hkdf_derive(
                suite,
                &sframe_secret,
                &sframe_label(b"SFrame 1.0 Secret auth ", key_id, suite),
                &mut ak,
            )?;
            Some(ak)
        } else {
            None
        };
        scrub_bytes(&mut sframe_secret);

        Ok(Self {
            suite,
            key_id,
            enc_key,
            salt,
            auth_key,
            next_counter: 0,
            highest_seen: None,
            seen_window: BTreeSet::new(),
        })
    }

    pub const fn suite(&self) -> SFrameCipherSuite {
        self.suite
    }

    pub const fn key_id(&self) -> u64 {
        self.key_id
    }

    /// Seal `plaintext` with optional `extra_aad` (e.g. unencrypted codec metadata header).
    pub fn protect(&mut self, plaintext: &[u8], extra_aad: &[u8]) -> SFrameResult<Bytes> {
        let counter = self.next_counter;
        self.next_counter = self
            .next_counter
            .checked_add(1)
            .ok_or(SFrameError::Crypto("SFrame counter exhausted"))?;
        let header = SFrameHeader::new(self.key_id, counter);
        let header_bytes = header.encode_to_vec()?;
        let mut aad = Vec::with_capacity(header_bytes.len() + extra_aad.len());
        aad.extend_from_slice(&header_bytes);
        aad.extend_from_slice(extra_aad);
        let nonce = xor_nonce(&self.salt, counter);

        let mut out =
            BytesMut::with_capacity(header_bytes.len() + plaintext.len() + self.suite.tag_len());
        out.extend_from_slice(&header_bytes);
        match self.suite {
            SFrameCipherSuite::Aes128GcmSha256_128 => {
                let cipher = Aes128Gcm::new_from_slice(&self.enc_key)
                    .map_err(|_| SFrameError::Crypto("invalid AES-128-GCM key"))?;
                let ct = cipher
                    .encrypt(
                        (&nonce).into(),
                        Payload {
                            msg: plaintext,
                            aad: &aad,
                        },
                    )
                    .map_err(|_| SFrameError::Crypto("AES-128-GCM encrypt failed"))?;
                out.extend_from_slice(&ct);
            }
            SFrameCipherSuite::Aes256GcmSha512_128 => {
                let cipher = Aes256Gcm::new_from_slice(&self.enc_key)
                    .map_err(|_| SFrameError::Crypto("invalid AES-256-GCM key"))?;
                let ct = cipher
                    .encrypt(
                        (&nonce).into(),
                        Payload {
                            msg: plaintext,
                            aad: &aad,
                        },
                    )
                    .map_err(|_| SFrameError::Crypto("AES-256-GCM encrypt failed"))?;
                out.extend_from_slice(&ct);
            }
            SFrameCipherSuite::Aes128CtrHmacSha256_80
            | SFrameCipherSuite::Aes128CtrHmacSha256_64
            | SFrameCipherSuite::Aes128CtrHmacSha256_32 => {
                let mut iv = [0u8; 16];
                iv[..12].copy_from_slice(&nonce);
                let mut ct = plaintext.to_vec();
                let mut cipher = Aes128Ctr::new_from_slices(&self.enc_key, &iv)
                    .map_err(|_| SFrameError::Crypto("invalid AES-128-CTR key"))?;
                cipher.apply_keystream(&mut ct);
                let tag = self.compute_hmac_tag(&aad, &ct)?;
                out.extend_from_slice(&ct);
                out.extend_from_slice(&tag);
            }
        }
        Ok(out.freeze())
    }

    fn compute_hmac_tag(&self, aad: &[u8], ct: &[u8]) -> SFrameResult<Vec<u8>> {
        let auth_key = self
            .auth_key
            .as_deref()
            .ok_or(SFrameError::Crypto("missing HMAC auth key"))?;
        let mut mac = <HmacSha256 as Mac>::new_from_slice(auth_key)
            .map_err(|_| SFrameError::Crypto("invalid HMAC key"))?;
        mac.update(&(aad.len() as u64).to_be_bytes());
        mac.update(&(ct.len() as u64).to_be_bytes());
        mac.update(&(self.suite.tag_len() as u64).to_be_bytes());
        mac.update(aad);
        mac.update(ct);
        let full = mac.finalize().into_bytes();
        Ok(full[..self.suite.tag_len()].to_vec())
    }

    fn check_replay(&mut self, counter: u64) -> SFrameResult<()> {
        if self.seen_window.contains(&counter) {
            return Err(SFrameError::ReplayRejected);
        }
        if let Some(high) = self.highest_seen
            && counter + MAX_REPLAY_WINDOW as u64 <= high
        {
            return Err(SFrameError::ReplayRejected);
        }
        Ok(())
    }

    fn commit_replay(&mut self, counter: u64) {
        self.seen_window.insert(counter);
        self.highest_seen = Some(self.highest_seen.map_or(counter, |h| h.max(counter)));
        while self.seen_window.len() > MAX_REPLAY_WINDOW {
            self.seen_window.pop_first();
        }
    }

    /// Authenticate and decrypt an RFC 9605 SFrame packet with replay checking.
    pub fn unprotect(&mut self, frame: &[u8], extra_aad: &[u8]) -> SFrameResult<Bytes> {
        let (header, rest) = SFrameHeader::decode_prefix(Bytes::copy_from_slice(frame))?;
        if header.key_id() != self.key_id {
            return Err(SFrameError::AuthenticationFailed);
        }
        let counter = header.counter();
        self.check_replay(counter)?;
        let tag_len = self.suite.tag_len();
        if rest.len() < tag_len {
            return Err(SFrameError::Truncated {
                min: header.encoded_len() + tag_len,
                actual: frame.len(),
            });
        }
        let header_len = header.encoded_len();
        let mut aad = Vec::with_capacity(header_len + extra_aad.len());
        aad.extend_from_slice(&frame[..header_len]);
        aad.extend_from_slice(extra_aad);
        let nonce = xor_nonce(&self.salt, counter);

        let plaintext = match self.suite {
            SFrameCipherSuite::Aes128GcmSha256_128 => {
                let cipher = Aes128Gcm::new_from_slice(&self.enc_key)
                    .map_err(|_| SFrameError::Crypto("invalid AES-128-GCM key"))?;
                cipher
                    .decrypt(
                        (&nonce).into(),
                        Payload {
                            msg: &rest,
                            aad: &aad,
                        },
                    )
                    .map_err(|_| SFrameError::AuthenticationFailed)?
            }
            SFrameCipherSuite::Aes256GcmSha512_128 => {
                let cipher = Aes256Gcm::new_from_slice(&self.enc_key)
                    .map_err(|_| SFrameError::Crypto("invalid AES-256-GCM key"))?;
                cipher
                    .decrypt(
                        (&nonce).into(),
                        Payload {
                            msg: &rest,
                            aad: &aad,
                        },
                    )
                    .map_err(|_| SFrameError::AuthenticationFailed)?
            }
            SFrameCipherSuite::Aes128CtrHmacSha256_80
            | SFrameCipherSuite::Aes128CtrHmacSha256_64
            | SFrameCipherSuite::Aes128CtrHmacSha256_32 => {
                let split = rest.len() - tag_len;
                let ct = &rest[..split];
                let tag = &rest[split..];
                let expected = self.compute_hmac_tag(&aad, ct)?;
                if !constant_time_eq(&expected, tag) {
                    return Err(SFrameError::AuthenticationFailed);
                }
                let mut iv = [0u8; 16];
                iv[..12].copy_from_slice(&nonce);
                let mut pt = ct.to_vec();
                let mut cipher = Aes128Ctr::new_from_slices(&self.enc_key, &iv)
                    .map_err(|_| SFrameError::Crypto("invalid AES-128-CTR key"))?;
                cipher.apply_keystream(&mut pt);
                pt
            }
        };
        self.commit_replay(counter);
        Ok(Bytes::from(plaintext))
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Helper to build a framed `SFramePacket` without crypto (for header inspection tests).
pub fn encode_unencrypted_envelope(
    key_id: u64,
    counter: u64,
    payload: &[u8],
) -> SFrameResult<Bytes> {
    let hdr = SFrameHeader::new(key_id, counter);
    let mut buf = BytesMut::with_capacity(hdr.encoded_len() + payload.len());
    let mut w = ByteWriter::new(&mut buf);
    hdr.encode(&mut w)?;
    w.write_slice(payload);
    Ok(buf.freeze())
}

// Keep `sha2::Digest` linked cleanly without unused warnings across targets.
#[allow(dead_code)]
fn _sha256_digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}
