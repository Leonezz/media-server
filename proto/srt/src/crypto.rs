//! HaiCrypt PBKDF2-HMAC-SHA1, RFC 3394 AES Key Wrap/Unwrap, and AES-CTR/GCM packet crypto.
//!
//! Secret material (`Passphrase`, SEK buffers) is redacted in `Debug` and scrubbed on `Drop`.

use std::{
    fmt,
    num::NonZeroU32,
    ptr,
    sync::atomic::{Ordering, compiler_fence},
};

use aes::{
    Aes128, Aes192, Aes256,
    cipher::{BlockCipherDecrypt, BlockCipherEncrypt, KeyInit},
};
use aes_gcm::{Aes128Gcm, Aes256Gcm, Nonce, aead::AeadInOut};
use bytes::{Bytes, BytesMut};
use ctr::cipher::{KeyIvInit, StreamCipher};
use ring::pbkdf2;
use srt_formats::{
    KM_SALT_LEN, KM_SIGNATURE, KeySpec, KmAuth, KmCipher, KmKeyLen, KmMessage, RedactedSalt,
    RedactedWrappedKeys, SeqNumber,
};

use crate::errors::{SrtProtoError, SrtProtoResult};

const PBKDF2_ITERS: u32 = 2048;
const KW_DEFAULT_IV: [u8; 8] = [0xA6; 8];
const GCM_TAG_LEN: usize = 16;

fn scrub_bytes(buf: &mut [u8]) {
    for b in buf {
        // SAFETY: `b` is a valid, aligned mutable reference inside `buf`.
        unsafe { ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Generate a cryptographically random non-zero 32-bit SRT socket ID.
pub fn csprng_socket_id() -> SrtProtoResult<u32> {
    let rng = ring::rand::SystemRandom::new();
    let mut buf = [0u8; 4];
    loop {
        ring::rand::SecureRandom::fill(&rng, &mut buf)
            .map_err(|_| SrtProtoError::Crypto("failed to generate socket ID"))?;
        let val = u32::from_be_bytes(buf);
        if val != 0 {
            return Ok(val);
        }
    }
}

/// Generate a cryptographically random 31-bit initial SRT packet sequence number.
pub fn csprng_initial_seq() -> SrtProtoResult<SeqNumber> {
    let rng = ring::rand::SystemRandom::new();
    let mut buf = [0u8; 4];
    ring::rand::SecureRandom::fill(&rng, &mut buf)
        .map_err(|_| SrtProtoError::Crypto("failed to generate initial sequence number"))?;
    Ok(SeqNumber::from_masked(u32::from_be_bytes(buf)))
}

/// Validated SRT passphrase (10..=79 UTF-8 bytes) with redacted `Debug` and scrub-on-drop.
#[derive(Clone, PartialEq, Eq)]
pub struct Passphrase(Vec<u8>);

impl Passphrase {
    pub const MIN_LEN: usize = 10;
    pub const MAX_LEN: usize = 79;

    pub fn try_new(raw: impl Into<String>) -> SrtProtoResult<Self> {
        let s = raw.into();
        if !(Self::MIN_LEN..=Self::MAX_LEN).contains(&s.len()) {
            return Err(SrtProtoError::InvalidPassphraseLength);
        }
        Ok(Self(s.into_bytes()))
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted srt passphrase>")
    }
}

impl Drop for Passphrase {
    fn drop(&mut self) {
        scrub_bytes(&mut self.0);
    }
}

/// Derive the KEK from `passphrase` and the last 8 bytes of the 16-byte HaiCrypt salt.
pub fn derive_kek(passphrase: &Passphrase, salt: &[u8; KM_SALT_LEN], key_len: KmKeyLen) -> Vec<u8> {
    let mut kek = vec![0u8; key_len.as_bytes()];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA1,
        NonZeroU32::new(PBKDF2_ITERS).expect("non-zero iterations"),
        &salt[8..16],
        passphrase.as_bytes(),
        &mut kek,
    );
    kek
}

enum BlockCipher {
    Aes128(Box<Aes128>),
    Aes192(Box<Aes192>),
    Aes256(Box<Aes256>),
}

impl BlockCipher {
    fn new(kek: &[u8]) -> SrtProtoResult<Self> {
        match kek.len() {
            16 => Ok(Self::Aes128(Box::new(
                Aes128::new_from_slice(kek)
                    .map_err(|_| SrtProtoError::Crypto("invalid AES-128 KEK"))?,
            ))),
            24 => Ok(Self::Aes192(Box::new(
                Aes192::new_from_slice(kek)
                    .map_err(|_| SrtProtoError::Crypto("invalid AES-192 KEK"))?,
            ))),
            32 => Ok(Self::Aes256(Box::new(
                Aes256::new_from_slice(kek)
                    .map_err(|_| SrtProtoError::Crypto("invalid AES-256 KEK"))?,
            ))),
            _ => Err(SrtProtoError::Crypto("KEK must be 16, 24, or 32 bytes")),
        }
    }

    fn encrypt_block(&self, block: &mut [u8; 16]) {
        match self {
            Self::Aes128(c) => c.encrypt_block(block.into()),
            Self::Aes192(c) => c.encrypt_block(block.into()),
            Self::Aes256(c) => c.encrypt_block(block.into()),
        }
    }

    fn decrypt_block(&self, block: &mut [u8; 16]) {
        match self {
            Self::Aes128(c) => c.decrypt_block(block.into()),
            Self::Aes192(c) => c.decrypt_block(block.into()),
            Self::Aes256(c) => c.decrypt_block(block.into()),
        }
    }
}

/// RFC 3394 AES Key Wrap for plaintext whose length is a multiple of 8 bytes (`>= 16`).
pub fn aes_kw_wrap(kek: &[u8], plaintext: &[u8]) -> SrtProtoResult<Vec<u8>> {
    if plaintext.len() < 16 || !plaintext.len().is_multiple_of(8) {
        return Err(SrtProtoError::Crypto(
            "RFC 3394 plaintext must be >= 16 bytes and multiple of 8",
        ));
    }
    let cipher = BlockCipher::new(kek)?;
    let n = plaintext.len() / 8;
    let mut a = KW_DEFAULT_IV;
    let mut r = vec![[0u8; 8]; n];
    for (i, chunk) in plaintext.as_chunks::<8>().0.iter().enumerate() {
        r[i] = *chunk;
    }
    for j in 0..6usize {
        for (i, ri) in r.iter_mut().enumerate() {
            let mut b = [0u8; 16];
            b[0..8].copy_from_slice(&a);
            b[8..16].copy_from_slice(ri);
            cipher.encrypt_block(&mut b);
            let t = (n * j + i + 1) as u64;
            let t_bytes = t.to_be_bytes();
            for k in 0..8 {
                a[k] = b[k] ^ t_bytes[k];
            }
            ri.copy_from_slice(&b[8..16]);
        }
    }
    let mut out = Vec::with_capacity(8 + plaintext.len());
    out.extend_from_slice(&a);
    for ri in r {
        out.extend_from_slice(&ri);
    }
    Ok(out)
}

/// RFC 3394 AES Key Unwrap; integrity mismatch maps to [`SrtProtoError::BadSecret`].
pub fn aes_kw_unwrap(kek: &[u8], ciphertext: &[u8]) -> SrtProtoResult<Vec<u8>> {
    if ciphertext.len() < 24 || !ciphertext.len().is_multiple_of(8) {
        return Err(SrtProtoError::Crypto(
            "RFC 3394 ciphertext must be >= 24 bytes and multiple of 8",
        ));
    }
    let cipher = BlockCipher::new(kek)?;
    let n = (ciphertext.len() / 8) - 1;
    let mut a = [0u8; 8];
    a.copy_from_slice(&ciphertext[0..8]);
    let mut r = vec![[0u8; 8]; n];
    for (i, chunk) in ciphertext[8..].as_chunks::<8>().0.iter().enumerate() {
        r[i] = *chunk;
    }
    for j in (0..6usize).rev() {
        for i in (0..n).rev() {
            let t = (n * j + i + 1) as u64;
            let t_bytes = t.to_be_bytes();
            let mut b = [0u8; 16];
            for k in 0..8 {
                b[k] = a[k] ^ t_bytes[k];
            }
            b[8..16].copy_from_slice(&r[i]);
            cipher.decrypt_block(&mut b);
            a.copy_from_slice(&b[0..8]);
            r[i].copy_from_slice(&b[8..16]);
        }
    }
    // Constant-time compare against default IV 0xA6A6A6A6A6A6A6A6.
    let mut diff = 0u8;
    for k in 0..8 {
        diff |= a[k] ^ KW_DEFAULT_IV[k];
    }
    if diff != 0 {
        return Err(SrtProtoError::BadSecret);
    }
    let mut out = Vec::with_capacity(n * 8);
    for ri in r {
        out.extend_from_slice(&ri);
    }
    Ok(out)
}

#[inline]
fn build_ctr_iv(salt: &[u8; KM_SALT_LEN], pkt_seq: SeqNumber) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[0..14].copy_from_slice(&salt[0..14]);
    let seq_bytes = pkt_seq.get().to_be_bytes();
    for i in 0..4 {
        iv[10 + i] ^= seq_bytes[i];
    }
    iv
}

#[inline]
fn build_gcm_nonce(salt: &[u8; KM_SALT_LEN], pkt_seq: SeqNumber) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce.copy_from_slice(&salt[0..12]);
    let seq_bytes = pkt_seq.get().to_be_bytes();
    for i in 0..4 {
        nonce[8 + i] ^= seq_bytes[i];
    }
    nonce
}

type Aes128Ctr = ctr::Ctr128BE<Aes128>;
type Aes192Ctr = ctr::Ctr128BE<Aes192>;
type Aes256Ctr = ctr::Ctr128BE<Aes256>;

fn apply_ctr(key: &[u8], iv: &[u8; 16], data: &mut [u8]) -> SrtProtoResult<()> {
    match key.len() {
        16 => {
            let mut c = Aes128Ctr::new_from_slices(key, iv)
                .map_err(|_| SrtProtoError::Crypto("invalid AES-128-CTR key/iv"))?;
            c.apply_keystream(data);
            Ok(())
        }
        24 => {
            let mut c = Aes192Ctr::new_from_slices(key, iv)
                .map_err(|_| SrtProtoError::Crypto("invalid AES-192-CTR key/iv"))?;
            c.apply_keystream(data);
            Ok(())
        }
        32 => {
            let mut c = Aes256Ctr::new_from_slices(key, iv)
                .map_err(|_| SrtProtoError::Crypto("invalid AES-256-CTR key/iv"))?;
            c.apply_keystream(data);
            Ok(())
        }
        _ => Err(SrtProtoError::Crypto("invalid CTR key length")),
    }
}

/// Active HaiCrypt data-plane key state with redacted `Debug` and zero-on-drop.
pub struct HaicryptContext {
    key_len: KmKeyLen,
    cipher: KmCipher,
    auth: KmAuth,
    salt: [u8; KM_SALT_LEN],
    even_sek: Option<Vec<u8>>,
    odd_sek: Option<Vec<u8>>,
    active_key: KeySpec,
    pending_key: Option<KeySpec>,
}

impl fmt::Debug for HaicryptContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HaicryptContext")
            .field("key_len", &self.key_len)
            .field("cipher", &self.cipher)
            .field("auth", &self.auth)
            .field("active_key", &self.active_key)
            .field("pending_key", &self.pending_key)
            .finish_non_exhaustive()
    }
}

impl Drop for HaicryptContext {
    fn drop(&mut self) {
        scrub_bytes(&mut self.salt);
        if let Some(ref mut k) = self.even_sek {
            scrub_bytes(k);
        }
        if let Some(ref mut k) = self.odd_sek {
            scrub_bytes(k);
        }
    }
}

impl HaicryptContext {
    pub fn generate(key_len: KmKeyLen, cipher: KmCipher) -> SrtProtoResult<Self> {
        let mut salt = [0u8; KM_SALT_LEN];
        let mut sek = vec![0u8; key_len.as_bytes()];
        let rng = ring::rand::SystemRandom::new();
        ring::rand::SecureRandom::fill(&rng, &mut salt)
            .map_err(|_| SrtProtoError::Crypto("failed to generate salt"))?;
        ring::rand::SecureRandom::fill(&rng, &mut sek)
            .map_err(|_| SrtProtoError::Crypto("failed to generate SEK"))?;
        let auth = match cipher {
            KmCipher::AesGcm => KmAuth::AesGcm,
            _ => KmAuth::None,
        };
        Ok(Self {
            key_len,
            cipher,
            auth,
            salt,
            even_sek: Some(sek),
            odd_sek: None,
            active_key: KeySpec::Even,
            pending_key: None,
        })
    }

    pub fn key_len(&self) -> KmKeyLen {
        self.key_len
    }

    pub fn active_key(&self) -> KeySpec {
        self.active_key
    }

    pub fn pending_key(&self) -> Option<KeySpec> {
        self.pending_key
    }

    pub fn build_km_message(&self, passphrase: &Passphrase) -> SrtProtoResult<KmMessage> {
        self.build_km_message_for(self.active_key, passphrase)
    }

    pub fn build_km_message_for(
        &self,
        key_spec: KeySpec,
        passphrase: &Passphrase,
    ) -> SrtProtoResult<KmMessage> {
        let sek = match key_spec {
            KeySpec::Even => self.even_sek.as_deref(),
            KeySpec::Odd => self.odd_sek.as_deref(),
            _ => None,
        }
        .ok_or(SrtProtoError::Crypto("missing SEK for key slot"))?;
        let mut kek = derive_kek(passphrase, &self.salt, self.key_len);
        let wrapped = aes_kw_wrap(&kek, sek);
        scrub_bytes(&mut kek);
        let wrapped = wrapped?;
        Ok(KmMessage {
            sign: KM_SIGNATURE,
            key_spec,
            keki: 0,
            cipher: self.cipher,
            auth: self.auth,
            key_len: self.key_len,
            salt: RedactedSalt(self.salt),
            wrapped_keys: RedactedWrappedKeys(Bytes::from(wrapped)),
        })
    }

    pub fn from_km_message(km: &KmMessage, passphrase: &Passphrase) -> SrtProtoResult<Self> {
        if km.cipher == KmCipher::None {
            return Err(SrtProtoError::Crypto("KM cipher cannot be None"));
        }
        if km.cipher == KmCipher::AesGcm && km.key_len == KmKeyLen::Aes192 {
            return Err(SrtProtoError::Crypto(
                "AES-192-GCM is not supported by aes-gcm",
            ));
        }
        let mut kek = derive_kek(passphrase, &km.salt.0, km.key_len);
        let unwrapped = aes_kw_unwrap(&kek, &km.wrapped_keys.0);
        scrub_bytes(&mut kek);
        let mut raw = unwrapped?;
        let kl = km.key_len.as_bytes();
        let (even_sek, odd_sek, active_key) = match km.key_spec {
            KeySpec::Even => {
                if raw.len() != kl {
                    scrub_bytes(&mut raw);
                    return Err(SrtProtoError::Crypto("unexpected even SEK length"));
                }
                (Some(raw), None, KeySpec::Even)
            }
            KeySpec::Odd => {
                if raw.len() != kl {
                    scrub_bytes(&mut raw);
                    return Err(SrtProtoError::Crypto("unexpected odd SEK length"));
                }
                (None, Some(raw), KeySpec::Odd)
            }
            KeySpec::InvalidOrBoth => {
                if raw.len() != kl * 2 {
                    scrub_bytes(&mut raw);
                    return Err(SrtProtoError::Crypto("unexpected dual SEK length"));
                }
                let odd = raw.split_off(kl);
                (Some(raw), Some(odd), KeySpec::Even)
            }
            KeySpec::Unencrypted => {
                scrub_bytes(&mut raw);
                return Err(SrtProtoError::Crypto("KM key_spec cannot be unencrypted"));
            }
        };
        Ok(Self {
            key_len: km.key_len,
            cipher: km.cipher,
            auth: km.auth,
            salt: km.salt.0,
            even_sek,
            odd_sek,
            active_key,
            pending_key: None,
        })
    }

    /// Install a post-handshake `KMREQ` key refresh into only the target Even/Odd SEK slot,
    /// leaving the other slot intact so in-flight packets continue decrypting.
    pub fn apply_km_refresh(
        &mut self,
        km: &KmMessage,
        passphrase: &Passphrase,
    ) -> SrtProtoResult<()> {
        if km.cipher != self.cipher || km.key_len != self.key_len || km.auth != self.auth {
            return Err(SrtProtoError::Crypto(
                "KM refresh cipher or key length mismatch",
            ));
        }
        if km.salt.0 != self.salt {
            return Err(SrtProtoError::Crypto("KM refresh salt mismatch"));
        }
        let mut kek = derive_kek(passphrase, &km.salt.0, km.key_len);
        let unwrapped = aes_kw_unwrap(&kek, &km.wrapped_keys.0);
        scrub_bytes(&mut kek);
        let mut raw = unwrapped?;
        let kl = km.key_len.as_bytes();
        match km.key_spec {
            KeySpec::Even => {
                if raw.len() != kl {
                    scrub_bytes(&mut raw);
                    return Err(SrtProtoError::Crypto("unexpected even SEK length"));
                }
                if let Some(mut old) = self.even_sek.replace(raw) {
                    scrub_bytes(&mut old);
                }
                if self.pending_key == Some(KeySpec::Even) {
                    self.pending_key = None;
                }
                Ok(())
            }
            KeySpec::Odd => {
                if raw.len() != kl {
                    scrub_bytes(&mut raw);
                    return Err(SrtProtoError::Crypto("unexpected odd SEK length"));
                }
                if let Some(mut old) = self.odd_sek.replace(raw) {
                    scrub_bytes(&mut old);
                }
                if self.pending_key == Some(KeySpec::Odd) {
                    self.pending_key = None;
                }
                Ok(())
            }
            KeySpec::InvalidOrBoth => {
                if raw.len() != kl * 2 {
                    scrub_bytes(&mut raw);
                    return Err(SrtProtoError::Crypto("unexpected dual SEK length"));
                }
                let odd = raw.split_off(kl);
                if let Some(mut old) = self.even_sek.replace(raw) {
                    scrub_bytes(&mut old);
                }
                if let Some(mut old) = self.odd_sek.replace(odd) {
                    scrub_bytes(&mut old);
                }
                self.pending_key = None;
                Ok(())
            }
            KeySpec::Unencrypted => {
                scrub_bytes(&mut raw);
                Err(SrtProtoError::Crypto("KM key_spec cannot be unencrypted"))
            }
        }
    }

    pub fn cipher(&self) -> KmCipher {
        self.cipher
    }

    pub fn auth(&self) -> KmAuth {
        self.auth
    }

    /// Generate a fresh SEK in the inactive slot (Even <-> Odd) without flipping `active_key`.
    /// Call [`Self::commit_pending_key`] only after receiving a matching `KMRSP`.
    pub fn prepare_inactive_key(&mut self) -> SrtProtoResult<KeySpec> {
        let mut sek = vec![0u8; self.key_len.as_bytes()];
        let rng = ring::rand::SystemRandom::new();
        ring::rand::SecureRandom::fill(&rng, &mut sek)
            .map_err(|_| SrtProtoError::Crypto("failed to generate rotated SEK"))?;
        let next = match self.active_key {
            KeySpec::Even => {
                if let Some(mut old) = self.odd_sek.replace(sek) {
                    scrub_bytes(&mut old);
                }
                KeySpec::Odd
            }
            KeySpec::Odd => {
                if let Some(mut old) = self.even_sek.replace(sek) {
                    scrub_bytes(&mut old);
                }
                KeySpec::Even
            }
            _ => {
                scrub_bytes(&mut sek);
                return Err(SrtProtoError::Crypto("invalid active key slot"));
            }
        };
        self.pending_key = Some(next);
        Ok(next)
    }

    /// Flip `active_key` to `confirmed_spec` when it matches the pending pre-announced key slot.
    pub fn commit_pending_key(&mut self, confirmed_spec: KeySpec) -> bool {
        if self.pending_key != Some(confirmed_spec) {
            return false;
        }
        self.active_key = confirmed_spec;
        self.pending_key = None;
        true
    }

    /// Scrub and discard any unconfirmed pre-announced SEK without affecting `active_key`.
    pub fn abort_pending_key(&mut self) {
        let Some(pending) = self.pending_key.take() else {
            return;
        };
        if pending == self.active_key {
            return;
        }
        let slot = match pending {
            KeySpec::Even => self.even_sek.take(),
            KeySpec::Odd => self.odd_sek.take(),
            _ => None,
        };
        if let Some(mut old) = slot {
            scrub_bytes(&mut old);
        }
    }

    fn key_for(&self, key_spec: KeySpec) -> SrtProtoResult<&[u8]> {
        match key_spec {
            KeySpec::Even => self
                .even_sek
                .as_deref()
                .ok_or(SrtProtoError::Crypto("even SEK unavailable")),
            KeySpec::Odd => self
                .odd_sek
                .as_deref()
                .ok_or(SrtProtoError::Crypto("odd SEK unavailable")),
            _ => Err(SrtProtoError::Crypto("invalid data packet key_spec")),
        }
    }

    pub fn encrypt(
        &self,
        pkt_seq: SeqNumber,
        aad_header: &[u8],
        plaintext: &[u8],
    ) -> SrtProtoResult<(KeySpec, Bytes)> {
        let key_spec = self.active_key;
        let key = self.key_for(key_spec)?;
        match self.cipher {
            KmCipher::AesCtr => {
                let mut buf = BytesMut::from(plaintext);
                let iv = build_ctr_iv(&self.salt, pkt_seq);
                apply_ctr(key, &iv, &mut buf)?;
                Ok((key_spec, buf.freeze()))
            }
            KmCipher::AesGcm => {
                let nonce = Nonce::from(build_gcm_nonce(&self.salt, pkt_seq));
                let mut buf = BytesMut::with_capacity(plaintext.len() + GCM_TAG_LEN);
                buf.extend_from_slice(plaintext);
                let tag = match key.len() {
                    16 => {
                        let c = Aes128Gcm::new_from_slice(key)
                            .map_err(|_| SrtProtoError::Crypto("AES-128-GCM init failed"))?;
                        c.encrypt_inout_detached(&nonce, aad_header, (&mut buf[..]).into())
                            .map_err(|_| SrtProtoError::Crypto("AES-128-GCM encrypt failed"))?
                    }
                    32 => {
                        let c = Aes256Gcm::new_from_slice(key)
                            .map_err(|_| SrtProtoError::Crypto("AES-256-GCM init failed"))?;
                        c.encrypt_inout_detached(&nonce, aad_header, (&mut buf[..]).into())
                            .map_err(|_| SrtProtoError::Crypto("AES-256-GCM encrypt failed"))?
                    }
                    _ => return Err(SrtProtoError::Crypto("unsupported GCM key length")),
                };
                buf.extend_from_slice(tag.as_slice());
                Ok((key_spec, buf.freeze()))
            }
            KmCipher::None => Ok((KeySpec::Unencrypted, Bytes::copy_from_slice(plaintext))),
        }
    }

    pub fn decrypt(
        &self,
        key_spec: KeySpec,
        pkt_seq: SeqNumber,
        aad_header: &[u8],
        ciphertext: &[u8],
    ) -> SrtProtoResult<Bytes> {
        let key = self.key_for(key_spec)?;
        match self.cipher {
            KmCipher::AesCtr => {
                let mut buf = BytesMut::from(ciphertext);
                let iv = build_ctr_iv(&self.salt, pkt_seq);
                apply_ctr(key, &iv, &mut buf)?;
                Ok(buf.freeze())
            }
            KmCipher::AesGcm => {
                if ciphertext.len() < GCM_TAG_LEN {
                    return Err(SrtProtoError::Crypto("GCM ciphertext shorter than tag"));
                }
                let (ct, tag_slice) = ciphertext.split_at(ciphertext.len() - GCM_TAG_LEN);
                let tag_arr: [u8; GCM_TAG_LEN] = tag_slice
                    .try_into()
                    .map_err(|_| SrtProtoError::Crypto("invalid GCM tag length"))?;
                let tag = aes_gcm::Tag::from(tag_arr);
                let nonce = Nonce::from(build_gcm_nonce(&self.salt, pkt_seq));
                let mut buf = BytesMut::from(ct);
                match key.len() {
                    16 => {
                        let c = Aes128Gcm::new_from_slice(key)
                            .map_err(|_| SrtProtoError::Crypto("AES-128-GCM init failed"))?;
                        c.decrypt_inout_detached(&nonce, aad_header, (&mut buf[..]).into(), &tag)
                            .map_err(|_| SrtProtoError::BadSecret)?;
                    }
                    32 => {
                        let c = Aes256Gcm::new_from_slice(key)
                            .map_err(|_| SrtProtoError::Crypto("AES-256-GCM init failed"))?;
                        c.decrypt_inout_detached(&nonce, aad_header, (&mut buf[..]).into(), &tag)
                            .map_err(|_| SrtProtoError::BadSecret)?;
                    }
                    _ => return Err(SrtProtoError::Crypto("unsupported GCM key length")),
                }
                Ok(buf.freeze())
            }
            KmCipher::None => Ok(Bytes::copy_from_slice(ciphertext)),
        }
    }
}
