//! Pure-Rust SRTP & SRTCP encryption/decryption (RFC 3711, RFC 5764, RFC 7714).
//!
//! Supports all 3 DTLS-SRTP profiles negotiated by `dimpl`:
//! - `SRTP_AEAD_AES_128_GCM` (RFC 7714)
//! - `SRTP_AEAD_AES_256_GCM` (RFC 7714)
//! - `SRTP_AES128_CM_HMAC_SHA1_80` (RFC 3711)

use std::collections::HashMap;

use aes::{Aes128, Aes256};
use aes_gcm::{Aes128Gcm, Aes256Gcm, KeyInit, Nonce, aead::AeadInOut};
use byteorder::{BigEndian, ByteOrder};
use ctr::cipher::{KeyIvInit, StreamCipher};
use dimpl::SrtpProfile;
use utils::crypto::hmac::sha1_hmac;

use crate::errors::{WebRtcServerError, WebRtcServerResult};

type Aes128Ctr128BE = ctr::Ctr128BE<Aes128>;
type Aes256Ctr128BE = ctr::Ctr128BE<Aes256>;

const LABEL_SRTP_ENC: u8 = 0x00;
const LABEL_SRTP_AUTH: u8 = 0x01;
const LABEL_SRTP_SALT: u8 = 0x02;
const LABEL_SRTCP_ENC: u8 = 0x03;
const LABEL_SRTCP_AUTH: u8 = 0x04;
const LABEL_SRTCP_SALT: u8 = 0x05;

const GCM_TAG_LEN: usize = 16;
const SHA1_80_TAG_LEN: usize = 10;
const SRTCP_E_FLAG: u32 = 0x8000_0000;

/// Bidirectional SRTP/SRTCP cryptographic context for one WebRTC session.
pub struct SrtpContextPair {
    pub inbound: SrtpContext,
    pub outbound: SrtpContext,
}

impl SrtpContextPair {
    /// Construct inbound/outbound SRTP contexts from DTLS-SRTP exported keying material.
    ///
    /// If `is_server` is `true`, inbound decrypts with `client_write` keys and outbound
    /// encrypts with `server_write` keys (and vice versa for client role).
    pub fn from_dtls_keying_material(
        keying_material: &[u8],
        profile: SrtpProfile,
        is_server: bool,
    ) -> WebRtcServerResult<Self> {
        let (key_len, salt_len) = profile_key_salt_lens(profile)?;
        let expected_len = key_len * 2 + salt_len * 2;
        if keying_material.len() < expected_len {
            return Err(WebRtcServerError::Srtp(format!(
                "keying material too short: expected {}, got {}",
                expected_len,
                keying_material.len()
            )));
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
}

fn profile_key_salt_lens(profile: SrtpProfile) -> WebRtcServerResult<(usize, usize)> {
    match profile {
        SrtpProfile::AES128_CM_SHA1_80 => Ok((16, 14)),
        SrtpProfile::AEAD_AES_128_GCM => Ok((16, 12)),
        SrtpProfile::AEAD_AES_256_GCM => Ok((32, 12)),
        other => Err(WebRtcServerError::Srtp(format!(
            "unsupported SRTP profile: {:?}",
            other
        ))),
    }
}

/// RFC 3711 §4.3.1 / RFC 7714 §11 key derivation function (key_derivation_rate = 0).
///
/// The master salt (12 bytes for AES-GCM or 14 bytes for AES-CM) is copied into `iv[..len]`
/// with trailing zero padding, and the 8-bit label is always XORed at byte index 7.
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

/// Per-SSRC rollover counter (ROC) & highest sequence number tracker (RFC 3711 §3.3.1).
#[derive(Debug, Default)]
struct SsrcState {
    initialized: bool,
    roc: u32,
    s_l: u16,
}

impl SsrcState {
    /// Estimate ROC for an incoming/outgoing RTP sequence number `seq`.
    fn estimate_roc(&self, seq: u16) -> u32 {
        if !self.initialized {
            return 0;
        }
        let s_l = self.s_l;
        if s_l < 32768 {
            if seq.wrapping_sub(s_l) > 32768 {
                self.roc.wrapping_sub(1)
            } else {
                self.roc
            }
        } else if s_l.wrapping_sub(32768) > seq {
            self.roc.wrapping_add(1)
        } else {
            self.roc
        }
    }

    fn update(&mut self, seq: u16, roc: u32) {
        if !self.initialized {
            self.initialized = true;
            self.s_l = seq;
            self.roc = roc;
            return;
        }
        let old_idx = ((self.roc as u64) << 16) | (self.s_l as u64);
        let new_idx = ((roc as u64) << 16) | (seq as u64);
        if new_idx > old_idx {
            self.roc = roc;
            self.s_l = seq;
        }
    }
}

/// Unidirectional SRTP / SRTCP context.
pub struct SrtpContext {
    profile: SrtpProfile,
    srtp_enc_key: Vec<u8>,
    srtp_auth_key: Vec<u8>,
    srtp_salt: Vec<u8>,
    srtcp_enc_key: Vec<u8>,
    srtcp_auth_key: Vec<u8>,
    srtcp_salt: Vec<u8>,
    ssrc_states: HashMap<u32, SsrcState>,
    srtcp_index: u32,
}

impl SrtpContext {
    pub fn new(
        profile: SrtpProfile,
        master_key: &[u8],
        master_salt: &[u8],
    ) -> WebRtcServerResult<Self> {
        let (key_len, salt_len) = profile_key_salt_lens(profile)?;
        if master_key.len() != key_len || master_salt.len() != salt_len {
            return Err(WebRtcServerError::Srtp(
                "master key/salt length mismatch for profile".into(),
            ));
        }

        let srtp_enc_key = derive_key(master_key, master_salt, LABEL_SRTP_ENC, key_len);
        let srtp_salt = derive_key(master_key, master_salt, LABEL_SRTP_SALT, salt_len);
        let srtcp_enc_key = derive_key(master_key, master_salt, LABEL_SRTCP_ENC, key_len);
        let srtcp_salt = derive_key(master_key, master_salt, LABEL_SRTCP_SALT, salt_len);

        let (srtp_auth_key, srtcp_auth_key) = if profile == SrtpProfile::AES128_CM_SHA1_80 {
            (
                derive_key(master_key, master_salt, LABEL_SRTP_AUTH, 20),
                derive_key(master_key, master_salt, LABEL_SRTCP_AUTH, 20),
            )
        } else {
            (Vec::new(), Vec::new())
        };

        Ok(Self {
            profile,
            srtp_enc_key,
            srtp_auth_key,
            srtp_salt,
            srtcp_enc_key,
            srtcp_auth_key,
            srtcp_salt,
            ssrc_states: HashMap::new(),
            srtcp_index: 0,
        })
    }

    /// Encrypt a plaintext RTP packet into SRTP.
    pub fn protect_rtp(&mut self, rtp: &[u8]) -> WebRtcServerResult<Vec<u8>> {
        let header_len = parse_rtp_header_len(rtp)?;
        let seq = BigEndian::read_u16(&rtp[2..4]);
        let ssrc = BigEndian::read_u32(&rtp[8..12]);

        let state = self.ssrc_states.entry(ssrc).or_default();
        let roc = state.estimate_roc(seq);
        state.update(seq, roc);

        match self.profile {
            SrtpProfile::AEAD_AES_128_GCM | SrtpProfile::AEAD_AES_256_GCM => {
                let nonce = build_gcm_srtp_nonce(&self.srtp_salt, ssrc, roc, seq);
                let aad = &rtp[..header_len];
                let mut payload = rtp[header_len..].to_vec();
                let tag = gcm_encrypt(&self.srtp_enc_key, &nonce, aad, &mut payload)?;
                let mut out = Vec::with_capacity(rtp.len() + GCM_TAG_LEN);
                out.extend_from_slice(aad);
                out.extend_from_slice(&payload);
                out.extend_from_slice(&tag);
                Ok(out)
            }
            SrtpProfile::AES128_CM_SHA1_80 => {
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
                Ok(out)
            }
            _ => Err(WebRtcServerError::Srtp("unsupported SRTP profile".into())),
        }
    }

    /// Decrypt and authenticate an SRTP packet into plaintext RTP.
    pub fn unprotect_rtp(&mut self, srtp: &[u8]) -> WebRtcServerResult<Vec<u8>> {
        let header_len = parse_rtp_header_len(srtp)?;
        let seq = BigEndian::read_u16(&srtp[2..4]);
        let ssrc = BigEndian::read_u32(&srtp[8..12]);

        let state = self.ssrc_states.entry(ssrc).or_default();
        let roc = state.estimate_roc(seq);

        let plaintext = match self.profile {
            SrtpProfile::AEAD_AES_128_GCM | SrtpProfile::AEAD_AES_256_GCM => {
                if srtp.len() < header_len + GCM_TAG_LEN {
                    return Err(WebRtcServerError::Srtp("SRTP GCM packet too short".into()));
                }
                let nonce = build_gcm_srtp_nonce(&self.srtp_salt, ssrc, roc, seq);
                let aad = &srtp[..header_len];
                let tag_start = srtp.len() - GCM_TAG_LEN;
                let mut payload = srtp[header_len..tag_start].to_vec();
                let tag = &srtp[tag_start..];
                gcm_decrypt(&self.srtp_enc_key, &nonce, aad, &mut payload, tag)?;
                let mut out = Vec::with_capacity(header_len + payload.len());
                out.extend_from_slice(aad);
                out.extend_from_slice(&payload);
                out
            }
            SrtpProfile::AES128_CM_SHA1_80 => {
                if srtp.len() < header_len + SHA1_80_TAG_LEN {
                    return Err(WebRtcServerError::Srtp(
                        "SRTP HMAC-SHA1 packet too short".into(),
                    ));
                }
                let tag_start = srtp.len() - SHA1_80_TAG_LEN;
                let auth_part = &srtp[..tag_start];
                let expected_tag = &srtp[tag_start..];

                let mut auth_input = Vec::with_capacity(auth_part.len() + 4);
                auth_input.extend_from_slice(auth_part);
                auth_input.extend_from_slice(&roc.to_be_bytes());
                let full_tag = sha1_hmac(&self.srtp_auth_key, &auth_input);
                if !constant_time_eq(&full_tag[..SHA1_80_TAG_LEN], expected_tag) {
                    return Err(WebRtcServerError::Srtp(
                        "SRTP authentication tag mismatch".into(),
                    ));
                }

                let iv = build_ctr_srtp_iv(&self.srtp_salt, ssrc, roc, seq);
                let mut out = auth_part.to_vec();
                let mut cipher =
                    Aes128Ctr128BE::new_from_slices(&self.srtp_enc_key, &iv).expect("valid key/iv");
                cipher.apply_keystream(&mut out[header_len..]);
                out
            }
            _ => return Err(WebRtcServerError::Srtp("unsupported SRTP profile".into())),
        };

        self.ssrc_states.entry(ssrc).or_default().update(seq, roc);
        Ok(plaintext)
    }

    /// Encrypt a plaintext RTCP compound packet into SRTCP.
    pub fn protect_rtcp(&mut self, rtcp: &[u8]) -> WebRtcServerResult<Vec<u8>> {
        if rtcp.len() < 8 {
            return Err(WebRtcServerError::Srtp(
                "RTCP packet shorter than 8 bytes".into(),
            ));
        }
        let ssrc = BigEndian::read_u32(&rtcp[4..8]);
        let index = self.srtcp_index & 0x7FFF_FFFF;
        self.srtcp_index = self.srtcp_index.wrapping_add(1) & 0x7FFF_FFFF;
        let e_and_index = (SRTCP_E_FLAG | index).to_be_bytes();

        match self.profile {
            SrtpProfile::AEAD_AES_128_GCM | SrtpProfile::AEAD_AES_256_GCM => {
                let nonce = build_gcm_srtcp_nonce(&self.srtcp_salt, ssrc, index);
                let mut aad = [0u8; 12];
                aad[..8].copy_from_slice(&rtcp[..8]);
                aad[8..12].copy_from_slice(&e_and_index);

                let mut body = rtcp[8..].to_vec();
                let tag = gcm_encrypt(&self.srtcp_enc_key, &nonce, &aad, &mut body)?;
                let mut out = Vec::with_capacity(rtcp.len() + GCM_TAG_LEN + 4);
                out.extend_from_slice(&rtcp[..8]);
                out.extend_from_slice(&body);
                out.extend_from_slice(&tag);
                out.extend_from_slice(&e_and_index);
                Ok(out)
            }
            SrtpProfile::AES128_CM_SHA1_80 => {
                let iv = build_ctr_srtcp_iv(&self.srtcp_salt, ssrc, index);
                let mut out = Vec::with_capacity(rtcp.len() + 4 + SHA1_80_TAG_LEN);
                out.extend_from_slice(rtcp);
                let mut cipher = Aes128Ctr128BE::new_from_slices(&self.srtcp_enc_key, &iv)
                    .expect("valid key/iv");
                cipher.apply_keystream(&mut out[8..]);
                out.extend_from_slice(&e_and_index);

                let full_tag = sha1_hmac(&self.srtcp_auth_key, &out);
                out.extend_from_slice(&full_tag[..SHA1_80_TAG_LEN]);
                Ok(out)
            }
            _ => Err(WebRtcServerError::Srtp("unsupported SRTP profile".into())),
        }
    }

    /// Decrypt and authenticate an SRTCP packet into plaintext RTCP.
    pub fn unprotect_rtcp(&mut self, srtcp: &[u8]) -> WebRtcServerResult<Vec<u8>> {
        if srtcp.len() < 12 {
            return Err(WebRtcServerError::Srtp("SRTCP packet too short".into()));
        }
        let ssrc = BigEndian::read_u32(&srtcp[4..8]);

        match self.profile {
            SrtpProfile::AEAD_AES_128_GCM | SrtpProfile::AEAD_AES_256_GCM => {
                if srtcp.len() < 8 + GCM_TAG_LEN + 4 {
                    return Err(WebRtcServerError::Srtp("SRTCP GCM packet too short".into()));
                }
                let idx_start = srtcp.len() - 4;
                let e_and_index_bytes = &srtcp[idx_start..];
                let e_and_index = BigEndian::read_u32(e_and_index_bytes);
                let encrypted = (e_and_index & SRTCP_E_FLAG) != 0;
                let index = e_and_index & 0x7FFF_FFFF;

                let tag_start = idx_start - GCM_TAG_LEN;
                let tag = &srtcp[tag_start..idx_start];
                let nonce = build_gcm_srtcp_nonce(&self.srtcp_salt, ssrc, index);

                if encrypted {
                    let mut aad = [0u8; 12];
                    aad[..8].copy_from_slice(&srtcp[..8]);
                    aad[8..12].copy_from_slice(e_and_index_bytes);
                    let mut body = srtcp[8..tag_start].to_vec();
                    gcm_decrypt(&self.srtcp_enc_key, &nonce, &aad, &mut body, tag)?;
                    let mut out = Vec::with_capacity(8 + body.len());
                    out.extend_from_slice(&srtcp[..8]);
                    out.extend_from_slice(&body);
                    Ok(out)
                } else {
                    let mut aad = Vec::with_capacity(tag_start + 4);
                    aad.extend_from_slice(&srtcp[..tag_start]);
                    aad.extend_from_slice(e_and_index_bytes);
                    let mut empty = Vec::new();
                    gcm_decrypt(&self.srtcp_enc_key, &nonce, &aad, &mut empty, tag)?;
                    Ok(srtcp[..tag_start].to_vec())
                }
            }
            SrtpProfile::AES128_CM_SHA1_80 => {
                if srtcp.len() < 8 + 4 + SHA1_80_TAG_LEN {
                    return Err(WebRtcServerError::Srtp(
                        "SRTCP HMAC-SHA1 packet too short".into(),
                    ));
                }
                let tag_start = srtcp.len() - SHA1_80_TAG_LEN;
                let auth_part = &srtcp[..tag_start];
                let expected_tag = &srtcp[tag_start..];

                let full_tag = sha1_hmac(&self.srtcp_auth_key, auth_part);
                if !constant_time_eq(&full_tag[..SHA1_80_TAG_LEN], expected_tag) {
                    return Err(WebRtcServerError::Srtp(
                        "SRTCP authentication tag mismatch".into(),
                    ));
                }

                let idx_start = tag_start - 4;
                let e_and_index = BigEndian::read_u32(&srtcp[idx_start..tag_start]);
                let encrypted = (e_and_index & SRTCP_E_FLAG) != 0;
                let index = e_and_index & 0x7FFF_FFFF;

                let mut out = srtcp[..idx_start].to_vec();
                if encrypted {
                    let iv = build_ctr_srtcp_iv(&self.srtcp_salt, ssrc, index);
                    let mut cipher = Aes128Ctr128BE::new_from_slices(&self.srtcp_enc_key, &iv)
                        .expect("valid key/iv");
                    cipher.apply_keystream(&mut out[8..]);
                }
                Ok(out)
            }
            _ => Err(WebRtcServerError::Srtp("unsupported SRTP profile".into())),
        }
    }
}

fn parse_rtp_header_len(rtp: &[u8]) -> WebRtcServerResult<usize> {
    if rtp.len() < 12 {
        return Err(WebRtcServerError::Srtp(
            "RTP packet shorter than 12 bytes".into(),
        ));
    }
    let cc = (rtp[0] & 0x0F) as usize;
    let has_ext = (rtp[0] & 0x10) != 0;
    let mut offset = 12 + cc * 4;
    if rtp.len() < offset {
        return Err(WebRtcServerError::Srtp("RTP CSRC list truncated".into()));
    }
    if has_ext {
        if rtp.len() < offset + 4 {
            return Err(WebRtcServerError::Srtp(
                "RTP header extension truncated".into(),
            ));
        }
        let ext_words = BigEndian::read_u16(&rtp[offset + 2..offset + 4]) as usize;
        offset += 4 + ext_words * 4;
        if rtp.len() < offset {
            return Err(WebRtcServerError::Srtp(
                "RTP header extension payload truncated".into(),
            ));
        }
    }
    Ok(offset)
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

fn gcm_encrypt(
    key: &[u8],
    nonce: &[u8; 12],
    aad: &[u8],
    payload: &mut [u8],
) -> WebRtcServerResult<[u8; GCM_TAG_LEN]> {
    let nonce = Nonce::from(*nonce);
    let tag = match key.len() {
        16 => {
            let cipher = Aes128Gcm::new_from_slice(key)
                .map_err(|e| WebRtcServerError::Srtp(e.to_string()))?;
            cipher
                .encrypt_inout_detached(&nonce, aad, payload.into())
                .map_err(|e| {
                    WebRtcServerError::Srtp(format!("AES-128-GCM encrypt failed: {}", e))
                })?
        }
        32 => {
            let cipher = Aes256Gcm::new_from_slice(key)
                .map_err(|e| WebRtcServerError::Srtp(e.to_string()))?;
            cipher
                .encrypt_inout_detached(&nonce, aad, payload.into())
                .map_err(|e| {
                    WebRtcServerError::Srtp(format!("AES-256-GCM encrypt failed: {}", e))
                })?
        }
        _ => return Err(WebRtcServerError::Srtp("invalid AES-GCM key length".into())),
    };
    let mut out = [0u8; GCM_TAG_LEN];
    out.copy_from_slice(tag.as_slice());
    Ok(out)
}

fn gcm_decrypt(
    key: &[u8],
    nonce: &[u8; 12],
    aad: &[u8],
    payload: &mut [u8],
    tag: &[u8],
) -> WebRtcServerResult<()> {
    let nonce = Nonce::from(*nonce);
    let tag_arr: [u8; GCM_TAG_LEN] = tag
        .try_into()
        .map_err(|_| WebRtcServerError::Srtp("invalid GCM tag length".into()))?;
    let tag = aes_gcm::Tag::from(tag_arr);
    match key.len() {
        16 => {
            let cipher = Aes128Gcm::new_from_slice(key)
                .map_err(|e| WebRtcServerError::Srtp(e.to_string()))?;
            cipher
                .decrypt_inout_detached(&nonce, aad, payload.into(), &tag)
                .map_err(|_| WebRtcServerError::Srtp("AES-128-GCM auth/decrypt failed".into()))
        }
        32 => {
            let cipher = Aes256Gcm::new_from_slice(key)
                .map_err(|e| WebRtcServerError::Srtp(e.to_string()))?;
            cipher
                .decrypt_inout_detached(&nonce, aad, payload.into(), &tag)
                .map_err(|_| WebRtcServerError::Srtp("AES-256-GCM auth/decrypt failed".into()))
        }
        _ => Err(WebRtcServerError::Srtp("invalid AES-GCM key length".into())),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rtp(seq: u16) -> Vec<u8> {
        let mut pkt = vec![
            0x80, 96, // V=2, PT=96
            0, 0, // seq
            0x00, 0x01, 0x5f, 0x90, // timestamp
            0x12, 0x34, 0x56, 0x78, // SSRC
            0x65, 0x88, 0x84, 0x21, 0xde, 0xad, 0xbe, 0xef, // payload
        ];
        BigEndian::write_u16(&mut pkt[2..4], seq);
        pkt
    }

    fn sample_rtcp() -> Vec<u8> {
        vec![
            0x81, 206, 0x00, 0x02, // V=2, FMT=1 (PLI), PT=206, len=2
            0xaa, 0xbb, 0xcc, 0xdd, // sender SSRC
            0x12, 0x34, 0x56, 0x78, // media SSRC
        ]
    }

    #[test]
    fn test_srtp_and_srtcp_roundtrip_all_profiles() {
        for profile in [
            SrtpProfile::AEAD_AES_128_GCM,
            SrtpProfile::AEAD_AES_256_GCM,
            SrtpProfile::AES128_CM_SHA1_80,
        ] {
            let km: Vec<u8> = (0..profile.keying_material_len())
                .map(|i| (i as u8).wrapping_mul(37).wrapping_add(11))
                .collect();

            let mut client =
                SrtpContextPair::from_dtls_keying_material(&km, profile, false).unwrap();
            let mut server =
                SrtpContextPair::from_dtls_keying_material(&km, profile, true).unwrap();

            // Client -> Server RTP
            let rtp = sample_rtp(42);
            let srtp = client.outbound.protect_rtp(&rtp).unwrap();
            assert_ne!(srtp, rtp);
            let decrypted = server.inbound.unprotect_rtp(&srtp).unwrap();
            assert_eq!(decrypted, rtp);

            // Tampered SRTP must fail authentication
            let mut tampered = srtp.clone();
            let last = tampered.len() - 1;
            tampered[last] ^= 0x01;
            assert!(server.inbound.unprotect_rtp(&tampered).is_err());

            // Server -> Client RTCP
            let rtcp = sample_rtcp();
            let srtcp = server.outbound.protect_rtcp(&rtcp).unwrap();
            assert_ne!(srtcp, rtcp);
            let decrypted_rtcp = client.inbound.unprotect_rtcp(&srtcp).unwrap();
            assert_eq!(decrypted_rtcp, rtcp);

            // Tampered SRTCP must fail authentication
            let mut tampered_rtcp = srtcp.clone();
            tampered_rtcp[9] ^= 0x80;
            assert!(client.inbound.unprotect_rtcp(&tampered_rtcp).is_err());
        }
    }
}
