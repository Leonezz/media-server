//! Pure-Rust SRTP & SRTCP encryption/decryption (RFC 3711, RFC 5764, RFC 7714, RFC 4568 SDES).
//!
//! Supports:
//! - `AEAD_AES_128_GCM` / `SRTP_AEAD_AES_128_GCM` (RFC 7714)
//! - `AEAD_AES_256_GCM` / `SRTP_AEAD_AES_256_GCM` (RFC 7714)
//! - `AES_CM_128_HMAC_SHA1_80` / `SRTP_AES128_CM_HMAC_SHA1_80` (RFC 3711)

use std::collections::HashMap;

use aes::{Aes128, Aes256};
use aes_gcm::{Aes128Gcm, Aes256Gcm, KeyInit, Nonce, aead::AeadInOut};
use ctr::cipher::{KeyIvInit, StreamCipher};
use utils::crypto::hmac::sha1_hmac;
use wire_codec::ByteReader;
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason, with_context};

pub type SrtpResult<T> = Result<T, SrtpError>;

/// Supported SRTP/SRTCP cipher suites shared by WebRTC DTLS-SRTP and RTSPS SDES.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SrtpProfile {
    Aes128CmSha1_80,
    AeadAes128Gcm,
    AeadAes256Gcm,
}

impl SrtpProfile {
    pub const fn key_len(self) -> usize {
        match self {
            Self::Aes128CmSha1_80 | Self::AeadAes128Gcm => 16,
            Self::AeadAes256Gcm => 32,
        }
    }

    pub const fn salt_len(self) -> usize {
        match self {
            Self::Aes128CmSha1_80 => 14,
            Self::AeadAes128Gcm | Self::AeadAes256Gcm => 12,
        }
    }

    pub const fn master_key_salt_len(self) -> usize {
        self.key_len() + self.salt_len()
    }

    pub const fn keying_material_len(self) -> usize {
        self.master_key_salt_len() * 2
    }

    pub const fn iana_dtls_name(self) -> &'static str {
        match self {
            Self::AeadAes128Gcm => "SRTP_AEAD_AES_128_GCM",
            Self::AeadAes256Gcm => "SRTP_AEAD_AES_256_GCM",
            Self::Aes128CmSha1_80 => "SRTP_AES128_CM_HMAC_SHA1_80",
        }
    }

    pub const fn sdes_suite_name(self) -> &'static str {
        match self {
            Self::AeadAes128Gcm => "AEAD_AES_128_GCM",
            Self::AeadAes256Gcm => "AEAD_AES_256_GCM",
            Self::Aes128CmSha1_80 => "AES_CM_128_HMAC_SHA1_80",
        }
    }

    pub fn from_sdes_suite(name: &str) -> Option<Self> {
        match name {
            "AEAD_AES_128_GCM" => Some(Self::AeadAes128Gcm),
            "AEAD_AES_256_GCM" => Some(Self::AeadAes256Gcm),
            "AES_CM_128_HMAC_SHA1_80" => Some(Self::Aes128CmSha1_80),
            _ => None,
        }
    }

    pub const fn rtp_tag_len(self) -> usize {
        match self {
            Self::Aes128CmSha1_80 => SHA1_80_TAG_LEN,
            Self::AeadAes128Gcm | Self::AeadAes256Gcm => GCM_TAG_LEN,
        }
    }
}

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum SrtpError {
    #[error("unsupported SRTP profile")]
    Profile,
    #[error("insufficient SRTP keying material")]
    KeyMaterial { needed: usize, available: usize },
    #[error("invalid SRTP key or salt length")]
    KeyLength,
    #[error("GCM cipher not initialized")]
    CipherMissing,
    #[context]
    #[error("cipher initialization failed")]
    CipherInit,
    #[context]
    #[error("SRTP encryption failed")]
    Encrypt,
    #[context]
    #[error("SRTP authentication failed")]
    Decrypt,
    #[context]
    #[error("invalid GCM tag length")]
    Tag,
    #[error("authentication tag mismatch")]
    Authentication,
    #[error("SRTP sequence number outside rollover range")]
    Rollover,
    #[error("replayed packet")]
    Replay,
    #[error("SRTP/SRTCP packet index exhausted; rekey required")]
    KeyExhausted,
    #[error("maximum tracked SRTP SSRCs ({limit}) exceeded")]
    SsrcLimit { limit: usize },
    #[error("SRTP SSRC collision detected ({ssrc:#010x})")]
    SsrcCollision { ssrc: u32 },
    #[context]
    #[error("truncated RTP header")]
    Header,
    #[error("truncated {part} packet")]
    Truncated {
        part: &'static str,
        needed: usize,
        available: usize,
    },
}

impl Diagnostic for SrtpError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Profile => reason!("srtp.profile"),
            Self::KeyMaterial { needed, available } => {
                reason!("srtp.key_material", needed, available)
            }
            Self::KeyLength | Self::CipherInit(_) => reason!("srtp.key_length"),
            Self::CipherMissing => reason!("srtp.cipher_missing"),
            Self::Encrypt(_) => reason!("srtp.encrypt"),
            Self::Decrypt(_) | Self::Authentication => reason!("srtp.authentication"),
            Self::Tag(_) => reason!("srtp.tag_length"),
            Self::Rollover => reason!("srtp.sequence"),
            Self::Replay => reason!("srtp.replay"),
            Self::KeyExhausted => reason!("srtp.key_exhausted"),
            Self::SsrcLimit { limit } => reason!("srtp.ssrc_limit", limit),
            Self::SsrcCollision { ssrc } => reason!("srtp.ssrc_collision", ssrc),
            Self::Header(_) => reason!("srtp.header"),
            Self::Truncated {
                part,
                needed,
                available,
            } => reason!("srtp.truncated", part, needed, available),
        })
    }
}

type Aes128Ctr128BE = ctr::Ctr128BE<Aes128>;
type Aes256Ctr128BE = ctr::Ctr128BE<Aes256>;

const LABEL_SRTP_ENC: u8 = 0x00;
const LABEL_SRTP_AUTH: u8 = 0x01;
const LABEL_SRTP_SALT: u8 = 0x02;
const LABEL_SRTCP_ENC: u8 = 0x03;
const LABEL_SRTCP_AUTH: u8 = 0x04;
const LABEL_SRTCP_SALT: u8 = 0x05;

const GCM_TAG_LEN: usize = 16;
pub const MAX_RTP_TAG_LEN: usize = GCM_TAG_LEN;
const SHA1_80_TAG_LEN: usize = 10;
const SRTCP_E_FLAG: u32 = 0x8000_0000;
/// Maximum number of distinct authenticated SSRCs tracked per `SrtpContext`.
pub const MAX_TRACKED_SSRCS: usize = 64;

/// Bidirectional SRTP/SRTCP cryptographic context for one media session or track.
pub struct SrtpContextPair {
    pub inbound: SrtpContext,
    pub outbound: SrtpContext,
}

impl SrtpContextPair {
    /// Construct inbound/outbound SRTP contexts from DTLS-SRTP exported keying material.
    pub fn from_dtls_keying_material(
        keying_material: &[u8],
        profile: SrtpProfile,
        is_server: bool,
    ) -> SrtpResult<Self> {
        let key_len = profile.key_len();
        let salt_len = profile.salt_len();
        let expected_len = key_len * 2 + salt_len * 2;
        if keying_material.len() < expected_len {
            return Err(SrtpError::KeyMaterial {
                needed: expected_len,
                available: keying_material.len(),
            });
        }

        let client_key = &keying_material[0..key_len];
        let server_key = &keying_material[key_len..key_len * 2];
        let client_salt = &keying_material[key_len * 2..key_len * 2 + salt_len];
        let server_salt = &keying_material[key_len * 2 + salt_len..expected_len];

        let (in_key, in_salt, out_key, out_salt) = if is_server {
            (client_key, client_salt, server_key, server_salt)
        } else {
            (server_key, server_salt, client_key, client_salt)
        };

        Ok(Self {
            inbound: SrtpContext::new(profile, in_key, in_salt)?,
            outbound: SrtpContext::new(profile, out_key, out_salt)?,
        })
    }

    /// Construct inbound/outbound contexts from an RFC 4568 SDES `inline:` master key+salt
    /// without SSRC isolation. Single-direction or test callers must use distinct SSRCs
    /// per direction; bidirectional RTSPS callers should use [`Self::from_sdes_master_with_local_ssrc`].
    pub fn from_sdes_master(profile: SrtpProfile, master_key_salt: &[u8]) -> SrtpResult<Self> {
        Ok(Self {
            inbound: SrtpContext::from_master_key_salt(profile, master_key_salt)?,
            outbound: SrtpContext::from_master_key_salt(profile, master_key_salt)?,
        })
    }

    /// Construct inbound/outbound contexts from an RFC 4568 SDES `inline:` master key+salt
    /// with strict RFC 3711 §8 / RFC 7714 §14.1 SSRC isolation (`outbound` requires `local_ssrc`;
    /// `inbound` rejects `local_ssrc`) to prevent reflection and AES-GCM nonce reuse.
    pub fn from_sdes_master_with_local_ssrc(
        profile: SrtpProfile,
        master_key_salt: &[u8],
        local_ssrc: u32,
    ) -> SrtpResult<Self> {
        let mut inbound = SrtpContext::from_master_key_salt(profile, master_key_salt)?;
        let mut outbound = SrtpContext::from_master_key_salt(profile, master_key_salt)?;
        inbound.rejected_local_ssrc = Some(local_ssrc);
        outbound.required_local_ssrc = Some(local_ssrc);
        Ok(Self { inbound, outbound })
    }
}

/// RFC 3711 §4.3.1 / RFC 7714 §11 key derivation function (key_derivation_rate = 0).
fn derive_key(master_key: &[u8], master_salt: &[u8], label: u8, out_len: usize) -> Vec<u8> {
    let mut iv = [0u8; 16];
    iv[..master_salt.len()].copy_from_slice(master_salt);
    iv[7] ^= label;

    let mut out = vec![0u8; out_len];
    match master_key.len() {
        16 => {
            let mut cipher =
                Aes128Ctr128BE::new_from_slices(master_key, &iv).expect("valid 16-byte key/iv");
            cipher.apply_keystream(&mut out);
        }
        32 => {
            let mut cipher =
                Aes256Ctr128BE::new_from_slices(master_key, &iv).expect("valid 32-byte key/iv");
            cipher.apply_keystream(&mut out);
        }
        _ => unreachable!("validated master key length"),
    }
    out
}

/// 64-bit sliding replay protection window (RFC 3711 §3.3.2 & §3.4).
#[derive(Debug, Default, Clone)]
struct ReplayWindow {
    initialized: bool,
    max_index: u64,
    bitmap: u64,
}

impl ReplayWindow {
    fn check(&self, index: u64) -> bool {
        if !self.initialized || index > self.max_index {
            return true;
        }
        let diff = self.max_index - index;
        if diff >= 64 {
            return false;
        }
        (self.bitmap & (1u64 << diff)) == 0
    }

    fn update(&mut self, index: u64) {
        if !self.initialized {
            self.initialized = true;
            self.max_index = index;
            self.bitmap = 1u64;
            return;
        }
        if index > self.max_index {
            let shift = index - self.max_index;
            if shift >= 64 {
                self.bitmap = 1u64;
            } else {
                self.bitmap = (self.bitmap << shift) | 1u64;
            }
            self.max_index = index;
        } else {
            let diff = self.max_index - index;
            if diff < 64 {
                self.bitmap |= 1u64 << diff;
            }
        }
    }
}

#[inline]
fn srtp_packet_index(roc: u32, seq: u16) -> u64 {
    ((roc as u64) << 16) | (seq as u64)
}

/// Per-SSRC rollover counter (ROC), highest sequence number, and replay window (RFC 3711 §3.3.1 & §3.3.2).
#[derive(Debug, Default)]
struct SsrcState {
    initialized: bool,
    roc: u32,
    s_l: u16,
    replay: ReplayWindow,
}

impl SsrcState {
    fn estimate_roc(&self, seq: u16) -> Option<u32> {
        if !self.initialized {
            return Some(0);
        }
        let s_l = self.s_l;
        if s_l < 32768 {
            if seq > s_l + 32768 {
                self.roc.checked_sub(1)
            } else {
                Some(self.roc)
            }
        } else if s_l - 32768 > seq {
            self.roc.checked_add(1)
        } else {
            Some(self.roc)
        }
    }

    fn update(&mut self, seq: u16, roc: u32) {
        if !self.initialized {
            self.initialized = true;
            self.s_l = seq;
            self.roc = roc;
            return;
        }
        let old_idx = srtp_packet_index(self.roc, self.s_l);
        let new_idx = srtp_packet_index(roc, seq);
        if new_idx > old_idx {
            self.roc = roc;
            self.s_l = seq;
        }
    }
}

enum CachedGcmCipher {
    Aes128(Box<Aes128Gcm>),
    Aes256(Box<Aes256Gcm>),
    None,
}

impl CachedGcmCipher {
    fn from_key(profile: SrtpProfile, key: &[u8]) -> SrtpResult<Self> {
        match profile {
            SrtpProfile::AeadAes128Gcm => {
                let cipher = Aes128Gcm::new_from_slice(key).ctx(SrtpError::CipherInit, |_| {
                    frame!("srtp.new_cipher", profile = profile.iana_dtls_name())
                })?;
                Ok(Self::Aes128(Box::new(cipher)))
            }
            SrtpProfile::AeadAes256Gcm => {
                let cipher = Aes256Gcm::new_from_slice(key).ctx(SrtpError::CipherInit, |_| {
                    frame!("srtp.new_cipher", profile = profile.iana_dtls_name())
                })?;
                Ok(Self::Aes256(Box::new(cipher)))
            }
            SrtpProfile::Aes128CmSha1_80 => Ok(Self::None),
        }
    }

    #[inline]
    fn encrypt(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        payload: &mut [u8],
    ) -> SrtpResult<[u8; GCM_TAG_LEN]> {
        let nonce = Nonce::from(*nonce);
        let tag = match self {
            Self::Aes128(cipher) => cipher
                .encrypt_inout_detached(&nonce, aad, payload.into())
                .ctx(SrtpError::Encrypt, |_| {
                    frame!("srtp.encrypt", key_bits = 128)
                })?,
            Self::Aes256(cipher) => cipher
                .encrypt_inout_detached(&nonce, aad, payload.into())
                .ctx(SrtpError::Encrypt, |_| {
                    frame!("srtp.encrypt", key_bits = 256)
                })?,
            Self::None => return Err(SrtpError::CipherMissing),
        };
        let mut out = [0u8; GCM_TAG_LEN];
        out.copy_from_slice(tag.as_slice());
        Ok(out)
    }

    #[inline]
    fn decrypt(
        &self,
        nonce: &[u8; 12],
        aad: &[u8],
        payload: &mut [u8],
        tag: &[u8],
    ) -> SrtpResult<()> {
        let nonce = Nonce::from(*nonce);
        let tag_arr: [u8; GCM_TAG_LEN] = tag.try_into().ctx(SrtpError::Tag, |_| {
            frame!("srtp.read_tag", bytes = tag.len())
        })?;
        let tag = aes_gcm::Tag::from(tag_arr);
        match self {
            Self::Aes128(cipher) => cipher
                .decrypt_inout_detached(&nonce, aad, payload.into(), &tag)
                .ctx(SrtpError::Decrypt, |_| {
                    frame!("srtp.decrypt", key_bits = 128)
                        .with_reason(reason!("srtp.authentication"))
                }),
            Self::Aes256(cipher) => cipher
                .decrypt_inout_detached(&nonce, aad, payload.into(), &tag)
                .ctx(SrtpError::Decrypt, |_| {
                    frame!("srtp.decrypt", key_bits = 256)
                        .with_reason(reason!("srtp.authentication"))
                }),
            Self::None => Err(SrtpError::CipherMissing),
        }
    }
}

/// Unidirectional SRTP / SRTCP context.
pub struct SrtpContext {
    profile: SrtpProfile,
    srtp_gcm: CachedGcmCipher,
    srtcp_gcm: CachedGcmCipher,
    srtp_enc_key: Vec<u8>,
    srtp_auth_key: Vec<u8>,
    srtp_salt: Vec<u8>,
    srtcp_enc_key: Vec<u8>,
    srtcp_auth_key: Vec<u8>,
    srtcp_salt: Vec<u8>,
    ssrc_states: HashMap<u32, SsrcState>,
    srtcp_replay: HashMap<u32, ReplayWindow>,
    srtcp_index: u32,
    required_local_ssrc: Option<u32>,
    rejected_local_ssrc: Option<u32>,
}

impl SrtpContext {
    pub fn rtp_tag_len(&self) -> usize {
        self.profile.rtp_tag_len()
    }

    /// Exact encrypted byte length for a plaintext RTP or RTCP packet of `plaintext_len`.
    pub const fn protected_len(&self, plaintext_len: usize, is_rtcp: bool) -> usize {
        let trailer = self.profile.rtp_tag_len() + if is_rtcp { 4 } else { 0 };
        plaintext_len.saturating_add(trailer)
    }

    pub fn from_master_key_salt(profile: SrtpProfile, master_key_salt: &[u8]) -> SrtpResult<Self> {
        let key_len = profile.key_len();
        let salt_len = profile.salt_len();
        if master_key_salt.len() != key_len + salt_len {
            return Err(SrtpError::KeyLength);
        }
        Self::new(
            profile,
            &master_key_salt[..key_len],
            &master_key_salt[key_len..],
        )
    }

    pub fn new(profile: SrtpProfile, master_key: &[u8], master_salt: &[u8]) -> SrtpResult<Self> {
        if master_key.len() != profile.key_len() || master_salt.len() != profile.salt_len() {
            return Err(SrtpError::KeyLength);
        }

        let key_len = profile.key_len();
        let salt_len = profile.salt_len();
        let srtp_enc_key = derive_key(master_key, master_salt, LABEL_SRTP_ENC, key_len);
        let srtp_salt = derive_key(master_key, master_salt, LABEL_SRTP_SALT, salt_len);
        let srtcp_enc_key = derive_key(master_key, master_salt, LABEL_SRTCP_ENC, key_len);
        let srtcp_salt = derive_key(master_key, master_salt, LABEL_SRTCP_SALT, salt_len);

        let srtp_gcm = CachedGcmCipher::from_key(profile, &srtp_enc_key)?;
        let srtcp_gcm = CachedGcmCipher::from_key(profile, &srtcp_enc_key)?;

        let (srtp_auth_key, srtcp_auth_key) = if profile == SrtpProfile::Aes128CmSha1_80 {
            (
                derive_key(master_key, master_salt, LABEL_SRTP_AUTH, 20),
                derive_key(master_key, master_salt, LABEL_SRTCP_AUTH, 20),
            )
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(Self {
            profile,
            srtp_gcm,
            srtcp_gcm,
            srtp_enc_key,
            srtp_auth_key,
            srtp_salt,
            srtcp_enc_key,
            srtcp_auth_key,
            srtcp_salt,
            ssrc_states: HashMap::new(),
            srtcp_replay: HashMap::new(),
            srtcp_index: 0,
            required_local_ssrc: None,
            rejected_local_ssrc: None,
        })
    }

    /// Encrypt a plaintext RTP packet into SRTP.
    pub fn protect_rtp(&mut self, rtp: &[u8]) -> SrtpResult<Vec<u8>> {
        let (header_len, seq, ssrc) = parse_rtp_header_meta(rtp)?;
        if let Some(required) = self.required_local_ssrc
            && ssrc != required
        {
            return Err(SrtpError::SsrcCollision { ssrc });
        }

        let roc = if let Some(state) = self.ssrc_states.get(&ssrc) {
            state.estimate_roc(seq).ok_or(SrtpError::KeyExhausted)?
        } else {
            if self.ssrc_states.len() >= MAX_TRACKED_SSRCS {
                return Err(SrtpError::SsrcLimit {
                    limit: MAX_TRACKED_SSRCS,
                });
            }
            0
        };

        let protected = match self.profile {
            SrtpProfile::AeadAes128Gcm | SrtpProfile::AeadAes256Gcm => {
                let nonce = build_gcm_srtp_nonce(&self.srtp_salt, ssrc, roc, seq);
                let mut out = Vec::with_capacity(rtp.len() + GCM_TAG_LEN);
                out.extend_from_slice(rtp);
                let (aad, payload) = out.split_at_mut(header_len);
                let tag = self.srtp_gcm.encrypt(&nonce, aad, payload)?;
                out.extend_from_slice(&tag);
                out
            }
            SrtpProfile::Aes128CmSha1_80 => {
                let iv = build_ctr_srtp_iv(&self.srtp_salt, ssrc, roc, seq);
                let mut out = Vec::with_capacity(rtp.len() + SHA1_80_TAG_LEN);
                out.extend_from_slice(rtp);
                let mut cipher =
                    Aes128Ctr128BE::new_from_slices(&self.srtp_enc_key, &iv).expect("valid key/iv");
                cipher.apply_keystream(&mut out[header_len..]);

                let mut auth_input = Vec::with_capacity(out.len() + 4);
                auth_input.extend_from_slice(&out);
                auth_input.extend_from_slice(&roc.to_be_bytes());
                let full_tag = sha1_hmac(&self.srtp_auth_key, &auth_input);
                out.extend_from_slice(&full_tag[..SHA1_80_TAG_LEN]);
                out
            }
        };

        self.ssrc_states.entry(ssrc).or_default().update(seq, roc);
        Ok(protected)
    }

    /// Decrypt and authenticate an SRTP packet into plaintext RTP.
    pub fn unprotect_rtp(&mut self, srtp: &[u8]) -> SrtpResult<Vec<u8>> {
        let (header_len, seq, ssrc) = parse_rtp_header_meta(srtp)?;
        if let Some(rejected) = self.rejected_local_ssrc
            && ssrc == rejected
        {
            return Err(SrtpError::SsrcCollision { ssrc });
        }

        // Read-only lookup prior to length and authentication checks so unauthenticated
        // packets can never grow `ssrc_states`.
        let (roc, index) = match self.ssrc_states.get(&ssrc) {
            Some(state) => {
                let roc = state.estimate_roc(seq).ok_or(SrtpError::Rollover)?;
                let index = srtp_packet_index(roc, seq);
                if !state.replay.check(index) {
                    return Err(SrtpError::Replay);
                }
                (roc, index)
            }
            None => (0, srtp_packet_index(0, seq)),
        };

        let plaintext = match self.profile {
            SrtpProfile::AeadAes128Gcm | SrtpProfile::AeadAes256Gcm => {
                if srtp.len() < header_len + GCM_TAG_LEN {
                    return Err(SrtpError::Truncated {
                        part: "srtp",
                        needed: header_len + GCM_TAG_LEN,
                        available: srtp.len(),
                    });
                }
                let nonce = build_gcm_srtp_nonce(&self.srtp_salt, ssrc, roc, seq);
                let tag_start = srtp.len() - GCM_TAG_LEN;
                let tag = &srtp[tag_start..];
                let mut out = srtp[..tag_start].to_vec();
                let (aad, payload) = out.split_at_mut(header_len);
                self.srtp_gcm.decrypt(&nonce, aad, payload, tag)?;
                out
            }
            SrtpProfile::Aes128CmSha1_80 => {
                if srtp.len() < header_len + SHA1_80_TAG_LEN {
                    return Err(SrtpError::Truncated {
                        part: "srtp",
                        needed: header_len + SHA1_80_TAG_LEN,
                        available: srtp.len(),
                    });
                }
                let tag_start = srtp.len() - SHA1_80_TAG_LEN;
                let auth_part = &srtp[..tag_start];
                let expected_tag = &srtp[tag_start..];

                let mut auth_input = Vec::with_capacity(auth_part.len() + 4);
                auth_input.extend_from_slice(auth_part);
                auth_input.extend_from_slice(&roc.to_be_bytes());
                let full_tag = sha1_hmac(&self.srtp_auth_key, &auth_input);
                if !constant_time_eq(&full_tag[..SHA1_80_TAG_LEN], expected_tag) {
                    return Err(SrtpError::Authentication);
                }

                let iv = build_ctr_srtp_iv(&self.srtp_salt, ssrc, roc, seq);
                let mut out = auth_part.to_vec();
                let mut cipher =
                    Aes128Ctr128BE::new_from_slices(&self.srtp_enc_key, &iv).expect("valid key/iv");
                cipher.apply_keystream(&mut out[header_len..]);
                out
            }
        };

        if !self.ssrc_states.contains_key(&ssrc) && self.ssrc_states.len() >= MAX_TRACKED_SSRCS {
            return Err(SrtpError::SsrcLimit {
                limit: MAX_TRACKED_SSRCS,
            });
        }
        let state = self.ssrc_states.entry(ssrc).or_default();
        state.update(seq, roc);
        state.replay.update(index);
        Ok(plaintext)
    }

    /// Encrypt a plaintext RTCP compound packet into SRTCP.
    pub fn protect_rtcp(&mut self, rtcp: &[u8]) -> SrtpResult<Vec<u8>> {
        if rtcp.len() < 8 {
            return Err(SrtpError::Truncated {
                part: "rtcp",
                needed: 8,
                available: rtcp.len(),
            });
        }
        let ssrc = u32::from_be_bytes([rtcp[4], rtcp[5], rtcp[6], rtcp[7]]);
        if let Some(required) = self.required_local_ssrc
            && ssrc != required
        {
            return Err(SrtpError::SsrcCollision { ssrc });
        }
        // RFC 3711 §3.4: SRTCP index is a 31-bit unsigned integer (0..=0x7FFF_FFFF).
        // Never wrap around to 0 and reuse nonces.
        if self.srtcp_index >= SRTCP_E_FLAG {
            return Err(SrtpError::KeyExhausted);
        }
        let index = self.srtcp_index;
        let e_and_index = (SRTCP_E_FLAG | index).to_be_bytes();

        let protected = match self.profile {
            SrtpProfile::AeadAes128Gcm | SrtpProfile::AeadAes256Gcm => {
                let nonce = build_gcm_srtcp_nonce(&self.srtcp_salt, ssrc, index);
                let mut aad = [0u8; 12];
                aad[..8].copy_from_slice(&rtcp[..8]);
                aad[8..12].copy_from_slice(&e_and_index);

                let mut out = Vec::with_capacity(rtcp.len() + GCM_TAG_LEN + 4);
                out.extend_from_slice(rtcp);
                let tag = self.srtcp_gcm.encrypt(&nonce, &aad, &mut out[8..])?;
                out.extend_from_slice(&tag);
                out.extend_from_slice(&e_and_index);
                out
            }
            SrtpProfile::Aes128CmSha1_80 => {
                let iv = build_ctr_srtcp_iv(&self.srtcp_salt, ssrc, index);
                let mut out = Vec::with_capacity(rtcp.len() + 4 + SHA1_80_TAG_LEN);
                out.extend_from_slice(rtcp);
                let mut cipher = Aes128Ctr128BE::new_from_slices(&self.srtcp_enc_key, &iv)
                    .expect("valid key/iv");
                cipher.apply_keystream(&mut out[8..]);
                out.extend_from_slice(&e_and_index);

                let full_tag = sha1_hmac(&self.srtcp_auth_key, &out);
                out.extend_from_slice(&full_tag[..SHA1_80_TAG_LEN]);
                out
            }
        };
        self.srtcp_index += 1;
        Ok(protected)
    }

    /// Decrypt and authenticate an SRTCP packet into plaintext RTCP.
    pub fn unprotect_rtcp(&mut self, srtcp: &[u8]) -> SrtpResult<Vec<u8>> {
        if srtcp.len() < 12 {
            return Err(SrtpError::Truncated {
                part: "srtcp",
                needed: 12,
                available: srtcp.len(),
            });
        }
        let ssrc = u32::from_be_bytes([srtcp[4], srtcp[5], srtcp[6], srtcp[7]]);
        if let Some(rejected) = self.rejected_local_ssrc
            && ssrc == rejected
        {
            return Err(SrtpError::SsrcCollision { ssrc });
        }

        match self.profile {
            SrtpProfile::AeadAes128Gcm | SrtpProfile::AeadAes256Gcm => {
                if srtcp.len() < 8 + GCM_TAG_LEN + 4 {
                    return Err(SrtpError::Truncated {
                        part: "srtcp",
                        needed: 8 + GCM_TAG_LEN + 4,
                        available: srtcp.len(),
                    });
                }
                let idx_start = srtcp.len() - 4;
                let e_and_index_bytes = &srtcp[idx_start..];
                let e_and_index = u32::from_be_bytes([
                    e_and_index_bytes[0],
                    e_and_index_bytes[1],
                    e_and_index_bytes[2],
                    e_and_index_bytes[3],
                ]);
                let encrypted = (e_and_index & SRTCP_E_FLAG) != 0;
                let index = e_and_index & 0x7FFF_FFFF;

                if let Some(window) = self.srtcp_replay.get(&ssrc)
                    && !window.check(index as u64)
                {
                    return Err(SrtpError::Replay);
                }

                let tag_start = idx_start - GCM_TAG_LEN;
                let tag = &srtcp[tag_start..idx_start];
                let nonce = build_gcm_srtcp_nonce(&self.srtcp_salt, ssrc, index);

                let plaintext = if encrypted {
                    let mut aad = [0u8; 12];
                    aad[..8].copy_from_slice(&srtcp[..8]);
                    aad[8..12].copy_from_slice(e_and_index_bytes);
                    let mut out = srtcp[..tag_start].to_vec();
                    self.srtcp_gcm.decrypt(&nonce, &aad, &mut out[8..], tag)?;
                    out
                } else {
                    let mut aad = Vec::with_capacity(tag_start + 4);
                    aad.extend_from_slice(&srtcp[..tag_start]);
                    aad.extend_from_slice(e_and_index_bytes);
                    let mut empty = Vec::new();
                    self.srtcp_gcm.decrypt(&nonce, &aad, &mut empty, tag)?;
                    srtcp[..tag_start].to_vec()
                };

                if !self.srtcp_replay.contains_key(&ssrc)
                    && self.srtcp_replay.len() >= MAX_TRACKED_SSRCS
                {
                    return Err(SrtpError::SsrcLimit {
                        limit: MAX_TRACKED_SSRCS,
                    });
                }
                self.srtcp_replay
                    .entry(ssrc)
                    .or_default()
                    .update(index as u64);
                Ok(plaintext)
            }
            SrtpProfile::Aes128CmSha1_80 => {
                if srtcp.len() < 8 + 4 + SHA1_80_TAG_LEN {
                    return Err(SrtpError::Truncated {
                        part: "srtcp",
                        needed: 8 + 4 + SHA1_80_TAG_LEN,
                        available: srtcp.len(),
                    });
                }
                let tag_start = srtcp.len() - SHA1_80_TAG_LEN;
                let idx_start = tag_start - 4;
                let e_and_index = u32::from_be_bytes([
                    srtcp[idx_start],
                    srtcp[idx_start + 1],
                    srtcp[idx_start + 2],
                    srtcp[idx_start + 3],
                ]);
                let encrypted = (e_and_index & SRTCP_E_FLAG) != 0;
                let index = e_and_index & 0x7FFF_FFFF;

                if let Some(window) = self.srtcp_replay.get(&ssrc)
                    && !window.check(index as u64)
                {
                    return Err(SrtpError::Replay);
                }

                let auth_part = &srtcp[..tag_start];
                let expected_tag = &srtcp[tag_start..];

                let full_tag = sha1_hmac(&self.srtcp_auth_key, auth_part);
                if !constant_time_eq(&full_tag[..SHA1_80_TAG_LEN], expected_tag) {
                    return Err(SrtpError::Authentication);
                }

                let mut out = srtcp[..idx_start].to_vec();
                if encrypted {
                    let iv = build_ctr_srtcp_iv(&self.srtcp_salt, ssrc, index);
                    let mut cipher = Aes128Ctr128BE::new_from_slices(&self.srtcp_enc_key, &iv)
                        .expect("valid key/iv");
                    cipher.apply_keystream(&mut out[8..]);
                }

                if !self.srtcp_replay.contains_key(&ssrc)
                    && self.srtcp_replay.len() >= MAX_TRACKED_SSRCS
                {
                    return Err(SrtpError::SsrcLimit {
                        limit: MAX_TRACKED_SSRCS,
                    });
                }
                self.srtcp_replay
                    .entry(ssrc)
                    .or_default()
                    .update(index as u64);
                Ok(out)
            }
        }
    }
}

fn parse_rtp_header_meta(rtp: &[u8]) -> SrtpResult<(usize, u16, u32)> {
    let [b0, _b1, s0, s1, _t0, _t1, _t2, _t3, id0, id1, id2, id3, ..] = *rtp else {
        return Err(SrtpError::Truncated {
            part: "rtp",
            needed: 12,
            available: rtp.len(),
        });
    };
    let seq = u16::from_be_bytes([s0, s1]);
    let ssrc = u32::from_be_bytes([id0, id1, id2, id3]);
    let mut reader = ByteReader::from_slice(&rtp[12..]);
    let cc = (b0 & 0x0F) as usize;
    let has_ext = (b0 & 0x10) != 0;
    reader.advance(cc * 4).ctx(SrtpError::Header, |e| {
        frame!("srtp.header", field = "CSRC_list", bytes = rtp.len()).with_reason(e.diagnostic())
    })?;
    if has_ext {
        let _ext_profile = reader.read_u16_be().ctx(SrtpError::Header, |e| {
            frame!("srtp.header", field = "header_extension", bytes = rtp.len())
                .with_reason(e.diagnostic())
        })?;
        let ext_words = reader.read_u16_be().ctx(SrtpError::Header, |e| {
            frame!("srtp.header", field = "header_extension", bytes = rtp.len())
                .with_reason(e.diagnostic())
        })? as usize;
        reader.advance(ext_words * 4).ctx(SrtpError::Header, |e| {
            frame!(
                "srtp.header",
                field = "header_extension_payload",
                bytes = rtp.len()
            )
            .with_reason(e.diagnostic())
        })?;
    }
    Ok((rtp.len() - reader.remaining(), seq, ssrc))
}

fn build_gcm_srtp_nonce(salt: &[u8], ssrc: u32, roc: u32, seq: u16) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[2..6].copy_from_slice(&ssrc.to_be_bytes());
    nonce[6..10].copy_from_slice(&roc.to_be_bytes());
    nonce[10..12].copy_from_slice(&seq.to_be_bytes());
    for (n, s) in nonce.iter_mut().zip(salt.iter()) {
        *n ^= *s;
    }
    nonce
}

fn build_gcm_srtcp_nonce(salt: &[u8], ssrc: u32, index: u32) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[2..6].copy_from_slice(&ssrc.to_be_bytes());
    nonce[8..12].copy_from_slice(&index.to_be_bytes());
    for (n, s) in nonce.iter_mut().zip(salt.iter()) {
        *n ^= *s;
    }
    nonce
}

fn build_ctr_srtp_iv(salt: &[u8], ssrc: u32, roc: u32, seq: u16) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(salt);
    let mut mask = [0u8; 16];
    mask[4..8].copy_from_slice(&ssrc.to_be_bytes());
    mask[8..12].copy_from_slice(&roc.to_be_bytes());
    mask[12..14].copy_from_slice(&seq.to_be_bytes());
    for (i, m) in iv.iter_mut().zip(mask.iter()) {
        *i ^= *m;
    }
    iv
}

fn build_ctr_srtcp_iv(salt: &[u8], ssrc: u32, index: u32) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[..14].copy_from_slice(salt);
    let mut mask = [0u8; 16];
    mask[4..8].copy_from_slice(&ssrc.to_be_bytes());
    mask[10..14].copy_from_slice(&index.to_be_bytes());
    for (i, m) in iv.iter_mut().zip(mask.iter()) {
        *i ^= *m;
    }
    iv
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rtp(seq: u16) -> Vec<u8> {
        let mut pkt = vec![
            0x80, 96, 0, 0, 0x00, 0x01, 0x5f, 0x90, 0x12, 0x34, 0x56, 0x78, 0x65, 0x88, 0x84, 0x21,
            0xde, 0xad, 0xbe, 0xef,
        ];
        pkt[2..4].copy_from_slice(&seq.to_be_bytes());
        pkt
    }

    fn sample_rtcp() -> Vec<u8> {
        vec![
            0x81, 206, 0x00, 0x02, 0xaa, 0xbb, 0xcc, 0xdd, 0x12, 0x34, 0x56, 0x78,
        ]
    }

    #[test]
    fn sdes_master_roundtrip_all_profiles() {
        for profile in [
            SrtpProfile::AeadAes128Gcm,
            SrtpProfile::AeadAes256Gcm,
            SrtpProfile::Aes128CmSha1_80,
        ] {
            let master: Vec<u8> = (0..profile.master_key_salt_len())
                .map(|i| (i as u8).wrapping_mul(23).wrapping_add(9))
                .collect();
            let mut tx = SrtpContextPair::from_sdes_master(profile, &master).unwrap();
            let mut rx = SrtpContextPair::from_sdes_master(profile, &master).unwrap();
            let rtp = sample_rtp(7);
            let srtp = tx.outbound.protect_rtp(&rtp).unwrap();
            assert_eq!(rx.inbound.unprotect_rtp(&srtp).unwrap(), rtp);
            let rtcp = sample_rtcp();
            let srtcp = tx.outbound.protect_rtcp(&rtcp).unwrap();
            assert_eq!(rx.inbound.unprotect_rtcp(&srtcp).unwrap(), rtcp);
        }
    }

    #[test]
    fn truncated_header_preserves_the_cursor_failure() {
        let mut rtp = sample_rtp(1);
        rtp[0] |= 3;
        let error = parse_rtp_header_meta(&rtp).unwrap_err();
        assert!(matches!(error, SrtpError::Header(_)));
        assert!(yams_diagnostics::find_source::<wire_codec::WireCodecError>(&error).is_some());
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert!(report.to_string().contains("field=CSRC_list"));
    }

    #[test]
    fn test_srtp_and_srtcp_roundtrip_all_profiles() {
        for profile in [
            SrtpProfile::AeadAes128Gcm,
            SrtpProfile::AeadAes256Gcm,
            SrtpProfile::Aes128CmSha1_80,
        ] {
            let km: Vec<u8> = (0..profile.keying_material_len())
                .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
                .collect();
            let mut client =
                SrtpContextPair::from_dtls_keying_material(&km, profile, false).unwrap();
            let mut server =
                SrtpContextPair::from_dtls_keying_material(&km, profile, true).unwrap();
            let rtp = sample_rtp(42);
            let srtp = client.outbound.protect_rtp(&rtp).unwrap();
            assert_ne!(srtp, rtp);
            assert_eq!(server.inbound.unprotect_rtp(&srtp).unwrap(), rtp);
            let mut tampered = srtp.clone();
            let last = tampered.len() - 1;
            tampered[last] ^= 0x01;
            assert!(matches!(
                server.inbound.unprotect_rtp(&tampered),
                Err(SrtpError::Replay)
            ));
            let mut fresh = SrtpContextPair::from_dtls_keying_material(&km, profile, true).unwrap();
            let error = fresh.inbound.unprotect_rtp(&tampered).unwrap_err();
            assert_eq!(error.diagnostic().unwrap().code(), "srtp.authentication");
            assert_eq!(fresh.inbound.unprotect_rtp(&srtp).unwrap(), rtp);
            let rtcp = sample_rtcp();
            let srtcp = server.outbound.protect_rtcp(&rtcp).unwrap();
            assert_eq!(client.inbound.unprotect_rtcp(&srtcp).unwrap(), rtcp);
            let mut tampered_rtcp = srtcp.clone();
            tampered_rtcp[9] ^= 0x80;
            assert!(client.inbound.unprotect_rtcp(&tampered_rtcp).is_err());
        }
    }

    #[test]
    fn test_replay_window_sliding_bitmap() {
        let mut w = ReplayWindow::default();
        assert!(w.check(0));
        w.update(0);
        assert!(!w.check(0));
        assert!(w.check(63));
        w.update(63);
        assert!(!w.check(0));
        assert!(w.check(1));
        w.update(1);
        assert!(!w.check(1));
        assert!(w.check(64));
        w.update(64);
        assert!(!w.check(0));
        assert!(!w.check(1));
        assert!(w.check(2));
        assert!(w.check(200));
        w.update(200);
        assert!(!w.check(200));
        assert!(w.check(137));
        assert!(!w.check(136));
    }

    #[test]
    fn test_srtp_replay_across_roc_rollover() {
        let profile = SrtpProfile::AeadAes128Gcm;
        let km: Vec<u8> = (0..profile.keying_material_len())
            .map(|i| (i as u8).wrapping_mul(13).wrapping_add(3))
            .collect();
        let mut client = SrtpContextPair::from_dtls_keying_material(&km, profile, false).unwrap();
        let mut server = SrtpContextPair::from_dtls_keying_material(&km, profile, true).unwrap();
        let p_65534 = client.outbound.protect_rtp(&sample_rtp(65534)).unwrap();
        let p_65535 = client.outbound.protect_rtp(&sample_rtp(65535)).unwrap();
        let p_0 = client.outbound.protect_rtp(&sample_rtp(0)).unwrap();
        let p_1 = client.outbound.protect_rtp(&sample_rtp(1)).unwrap();
        assert!(server.inbound.unprotect_rtp(&p_65534).is_ok());
        assert!(server.inbound.unprotect_rtp(&p_1).is_ok());
        assert!(server.inbound.unprotect_rtp(&p_65535).is_ok());
        assert!(server.inbound.unprotect_rtp(&p_0).is_ok());
        assert!(server.inbound.unprotect_rtp(&p_65535).is_err());
        assert!(server.inbound.unprotect_rtp(&p_0).is_err());
        assert!(server.inbound.unprotect_rtp(&p_1).is_err());
    }

    #[test]
    fn unauthenticated_ssrcs_do_not_grow_state_and_authenticated_ssrcs_are_capped() {
        let profile = SrtpProfile::AeadAes128Gcm;
        let master: Vec<u8> = (0..profile.master_key_salt_len())
            .map(|i| i as u8)
            .collect();
        let mut tx = SrtpContextPair::from_sdes_master(profile, &master).unwrap();
        let mut rx = SrtpContextPair::from_sdes_master(profile, &master).unwrap();

        // 1,000 forged packets with unique SSRCs must leave ssrc_states empty.
        for ssrc in 1..=1000u32 {
            let mut pkt = sample_rtp(1);
            pkt[8..12].copy_from_slice(&ssrc.to_be_bytes());
            pkt.extend_from_slice(&[0xaa; GCM_TAG_LEN]);
            assert!(rx.inbound.unprotect_rtp(&pkt).is_err());
        }
        assert!(rx.inbound.ssrc_states.is_empty());

        // Up to MAX_TRACKED_SSRCS valid authenticated SSRCs succeed; the next fails explicitly.
        for ssrc in 1..=(MAX_TRACKED_SSRCS as u32) {
            let mut pkt = sample_rtp(1);
            pkt[8..12].copy_from_slice(&ssrc.to_be_bytes());
            let srtp = tx.outbound.protect_rtp(&pkt).unwrap();
            assert_eq!(rx.inbound.unprotect_rtp(&srtp).unwrap(), pkt);
        }
        assert_eq!(rx.inbound.ssrc_states.len(), MAX_TRACKED_SSRCS);

        let mut extra_pkt = sample_rtp(1);
        extra_pkt[8..12].copy_from_slice(&((MAX_TRACKED_SSRCS as u32) + 1).to_be_bytes());
        assert!(matches!(
            tx.outbound.protect_rtp(&extra_pkt),
            Err(SrtpError::SsrcLimit {
                limit: MAX_TRACKED_SSRCS
            })
        ));
    }

    #[test]
    fn outbound_srtp_roc_and_srtcp_index_exhaustion_never_wrap() {
        let profile = SrtpProfile::AeadAes128Gcm;
        let master: Vec<u8> = (0..profile.master_key_salt_len())
            .map(|i| i as u8)
            .collect();
        let mut tx = SrtpContextPair::from_sdes_master(profile, &master).unwrap();

        // Force SRTP sender state to final 48-bit index (roc = u32::MAX, seq = 65535).
        let rtp = sample_rtp(0);
        let ssrc = u32::from_be_bytes([rtp[8], rtp[9], rtp[10], rtp[11]]);
        tx.outbound.ssrc_states.insert(
            ssrc,
            SsrcState {
                initialized: true,
                roc: u32::MAX,
                s_l: u16::MAX,
                replay: ReplayWindow::default(),
            },
        );
        assert!(matches!(
            tx.outbound.protect_rtp(&rtp),
            Err(SrtpError::KeyExhausted)
        ));

        // Force SRTCP index to 0x8000_0000 (31-bit space exhausted).
        tx.outbound.srtcp_index = SRTCP_E_FLAG;
        assert!(matches!(
            tx.outbound.protect_rtcp(&sample_rtcp()),
            Err(SrtpError::KeyExhausted)
        ));
        assert_eq!(tx.outbound.srtcp_index, SRTCP_E_FLAG);
    }

    #[test]
    fn sdes_local_ssrc_isolation_rejects_reflection_and_wrong_outbound_ssrc() {
        let local_ssrc = 0x1234_5678;
        let peer_ssrc = 0x8765_4321;
        for profile in [
            SrtpProfile::AeadAes128Gcm,
            SrtpProfile::AeadAes256Gcm,
            SrtpProfile::Aes128CmSha1_80,
        ] {
            let master: Vec<u8> = (0..profile.master_key_salt_len())
                .map(|i| (i as u8).wrapping_mul(17).wrapping_add(5))
                .collect();
            let mut local =
                SrtpContextPair::from_sdes_master_with_local_ssrc(profile, &master, local_ssrc)
                    .unwrap();
            let mut peer =
                SrtpContextPair::from_sdes_master_with_local_ssrc(profile, &master, peer_ssrc)
                    .unwrap();

            // Outbound RTP/RTCP with wrong SSRC fails before mutating sender state.
            let mut wrong_rtp = sample_rtp(1);
            wrong_rtp[8..12].copy_from_slice(&peer_ssrc.to_be_bytes());
            let err = local.outbound.protect_rtp(&wrong_rtp).unwrap_err();
            assert!(matches!(err, SrtpError::SsrcCollision { ssrc } if ssrc == peer_ssrc));
            assert_eq!(err.diagnostic().unwrap().code(), "srtp.ssrc_collision");
            assert!(local.outbound.ssrc_states.is_empty());

            let mut wrong_rtcp = sample_rtcp();
            wrong_rtcp[4..8].copy_from_slice(&peer_ssrc.to_be_bytes());
            assert!(matches!(
                local.outbound.protect_rtcp(&wrong_rtcp),
                Err(SrtpError::SsrcCollision { ssrc }) if ssrc == peer_ssrc
            ));
            assert_eq!(local.outbound.srtcp_index, 0);

            // Reflected outbound RTP/RTCP is rejected by inbound before replay/decrypt.
            let mut own_rtp = sample_rtp(1);
            own_rtp[8..12].copy_from_slice(&local_ssrc.to_be_bytes());
            let srtp = local.outbound.protect_rtp(&own_rtp).unwrap();
            assert!(matches!(
                local.inbound.unprotect_rtp(&srtp),
                Err(SrtpError::SsrcCollision { ssrc }) if ssrc == local_ssrc
            ));
            assert!(local.inbound.ssrc_states.is_empty());

            let mut own_rtcp = sample_rtcp();
            own_rtcp[4..8].copy_from_slice(&local_ssrc.to_be_bytes());
            let srtcp = local.outbound.protect_rtcp(&own_rtcp).unwrap();
            assert!(matches!(
                local.inbound.unprotect_rtcp(&srtcp),
                Err(SrtpError::SsrcCollision { ssrc }) if ssrc == local_ssrc
            ));
            assert!(local.inbound.srtcp_replay.is_empty());

            // Distinct peer SSRC succeeds in both directions.
            assert_eq!(peer.inbound.unprotect_rtp(&srtp).unwrap(), own_rtp);
            assert_eq!(peer.inbound.unprotect_rtcp(&srtcp).unwrap(), own_rtcp);

            let mut peer_rtp = sample_rtp(2);
            peer_rtp[8..12].copy_from_slice(&peer_ssrc.to_be_bytes());
            let peer_srtp = peer.outbound.protect_rtp(&peer_rtp).unwrap();
            assert_eq!(local.inbound.unprotect_rtp(&peer_srtp).unwrap(), peer_rtp);

            let mut peer_rtcp = sample_rtcp();
            peer_rtcp[4..8].copy_from_slice(&peer_ssrc.to_be_bytes());
            let peer_srtcp = peer.outbound.protect_rtcp(&peer_rtcp).unwrap();
            assert_eq!(
                local.inbound.unprotect_rtcp(&peer_srtcp).unwrap(),
                peer_rtcp
            );
        }
    }
}
