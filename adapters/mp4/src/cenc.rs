//! ISO/IEC 23001-7 Common Encryption (`cenc` AES-128-CTR and `cbcs` AES-128-CBC pattern) helpers.

use std::fmt;

use aes::{
    Aes128,
    cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit, KeyIvInit, StreamCipher},
};
use bytes::Bytes;
use codec_common::video::VideoCodecCommon;
use ctr::Ctr128BE;
use mp4_formats::{
    boxes::{
        SampleEntry,
        cenc::{ProtectionSystemSpecificHeaderBox, SampleEncryptionSubsample, TrackEncryptionBox},
    },
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};

use crate::errors::{Mp4AdapterError, Mp4AdapterResult};

/// ISO/IEC 23001-7 §8.1.1 W3C Common PSSH SystemID (`1077efec-c0b2-4d02-ace3-3c1e52e2fb4b`).
pub const COMMON_PSSH_SYSTEM_ID: [u8; 16] = [
    0x10, 0x77, 0xEF, 0xEC, 0xC0, 0xB2, 0x4D, 0x02, 0xAC, 0xE3, 0x3C, 0x1E, 0x52, 0xE2, 0xFB, 0x4B,
];

/// Format a 16-byte KID as canonical lowercase UUID (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`).
pub fn format_kid_uuid(kid: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (i, &b) in kid.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

/// Parse a 16-byte KID from hyphenated UUID or raw 32-hex string.
pub fn parse_kid_uuid(raw: &str) -> Mp4AdapterResult<[u8; 16]> {
    let hex: String = raw.trim().chars().filter(|&c| c != '-').collect();
    if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Mp4AdapterError::CencError(
            "KID must be a 32-hex-digit UUID".to_owned(),
        ));
    }
    let mut out = [0u8; 16];
    let bytes = hex.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = (hex_nibble(bytes[i * 2]) << 4) | hex_nibble(bytes[i * 2 + 1]);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => unreachable!("validated hex digit"),
    }
}

/// Secret-safe 128-bit CENC content key. Zeroed on drop and redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct CencKey {
    kid: [u8; 16],
    key: [u8; 16],
}

impl CencKey {
    pub fn new(kid: [u8; 16], key: [u8; 16]) -> Self {
        Self { kid, key }
    }

    pub fn kid(&self) -> [u8; 16] {
        self.kid
    }

    pub fn key_bytes(&self) -> &[u8; 16] {
        &self.key
    }
}

impl Drop for CencKey {
    fn drop(&mut self) {
        for b in &mut self.key {
            // SAFETY: volatile write keeps the zeroing from being optimized away on drop.
            unsafe {
                std::ptr::write_volatile(b, 0);
            }
        }
    }
}

impl fmt::Debug for CencKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CencKey")
            .field("kid", &format_kid_uuid(&self.kid))
            .field("key", &"<redacted>")
            .finish()
    }
}

/// Collection of CENC keys indexed by 16-byte Key ID (`KID`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CencKeyRing {
    keys: Vec<CencKey>,
}

impl CencKeyRing {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, key: CencKey) {
        if let Some(existing) = self.keys.iter_mut().find(|k| k.kid == key.kid) {
            *existing = key;
        } else {
            self.keys.push(key);
        }
    }

    pub fn with_key(mut self, key: CencKey) -> Self {
        self.insert(key);
        self
    }

    pub fn get(&self, kid: &[u8; 16]) -> Option<&CencKey> {
        self.keys.iter().find(|k| &k.kid == kid)
    }

    pub fn default_key(&self) -> Option<&CencKey> {
        self.keys.first()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }
}

/// Supported ISO/IEC 23001-7 protection schemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CencScheme {
    /// AES-128-CTR (`cenc`), full-sample or subsample clear headers.
    Cenc,
    /// AES-128-CBC pattern (`cbcs`), 1:9 video / full-block audio with constant IV.
    Cbcs,
}

impl CencScheme {
    pub const fn fourcc(self) -> FourCC {
        match self {
            Self::Cenc => FourCC::CENC,
            Self::Cbcs => FourCC::CBCS,
        }
    }

    pub fn from_fourcc(cc: FourCC) -> Option<Self> {
        if cc == FourCC::CENC {
            Some(Self::Cenc)
        } else if cc == FourCC::CBCS {
            Some(Self::Cbcs)
        } else {
            None
        }
    }

    pub const fn hls_method_str(self) -> &'static str {
        match self {
            Self::Cenc => "SAMPLE-AES-CTR",
            Self::Cbcs => "SAMPLE-AES",
        }
    }

    pub const fn dash_value_str(self) -> &'static str {
        match self {
            Self::Cenc => "cenc",
            Self::Cbcs => "cbcs",
        }
    }
}

/// Track-level encryption parameters extracted from `encv`/`enca` `sinf`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CencTrackInfo {
    pub scheme: CencScheme,
    pub original_format: FourCC,
    pub crypt_byte_block: u8,
    pub skip_byte_block: u8,
    pub is_protected: bool,
    pub per_sample_iv_size: u8,
    pub kid: [u8; 16],
    pub constant_iv: Option<Bytes>,
}

impl CencTrackInfo {
    pub fn from_sample_entry(entry: &SampleEntry) -> Mp4AdapterResult<Option<Self>> {
        let SampleEntry::Encrypted { sinf, .. } = entry else {
            return Ok(None);
        };
        let schm = sinf
            .schm
            .as_ref()
            .ok_or_else(|| Mp4AdapterError::CencError("encrypted track missing schm".to_owned()))?;
        let scheme = CencScheme::from_fourcc(schm.scheme_type).ok_or_else(|| {
            Mp4AdapterError::CencError(format!(
                "unsupported protection scheme '{}'",
                schm.scheme_type
            ))
        })?;
        let tenc = sinf
            .schi
            .as_ref()
            .and_then(|s| s.tenc.as_ref())
            .ok_or_else(|| Mp4AdapterError::CencError("encrypted track missing tenc".to_owned()))?;
        if !matches!(tenc.default_per_sample_iv_size, 0 | 8 | 16) {
            return Err(Mp4AdapterError::CencError(format!(
                "unsupported per_sample_iv_size {}",
                tenc.default_per_sample_iv_size
            )));
        }
        Ok(Some(Self {
            scheme,
            original_format: sinf.frma.data_format,
            crypt_byte_block: tenc.default_crypt_byte_block,
            skip_byte_block: tenc.default_skip_byte_block,
            is_protected: tenc.default_is_protected != 0,
            per_sample_iv_size: tenc.default_per_sample_iv_size,
            kid: tenc.default_kid,
            constant_iv: tenc.default_constant_iv.clone(),
        }))
    }
}

/// Output protection configuration applied by `CmafSegmenter::with_cenc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CencProtectionConfig {
    pub scheme: CencScheme,
    pub key: CencKey,
    pub crypt_byte_block: u8,
    pub skip_byte_block: u8,
    pub per_sample_iv_size: u8,
    pub constant_iv: Option<[u8; 16]>,
    pub pssh: Vec<ProtectionSystemSpecificHeaderBox>,
}

impl CencProtectionConfig {
    /// Standard `cenc` (AES-128-CTR, 8-byte per-sample IV, 0:0 pattern).
    pub fn cenc(key: CencKey) -> Self {
        let pssh = vec![common_pssh(&[key.kid()])];
        Self {
            scheme: CencScheme::Cenc,
            key,
            crypt_byte_block: 0,
            skip_byte_block: 0,
            per_sample_iv_size: 8,
            constant_iv: None,
            pssh,
        }
    }

    /// Standard `cbcs` (AES-128-CBC, 1:9 video / 0:0 audio, 16-byte constant IV).
    pub fn cbcs(key: CencKey, constant_iv: [u8; 16]) -> Self {
        let pssh = vec![common_pssh(&[key.kid()])];
        Self {
            scheme: CencScheme::Cbcs,
            key,
            crypt_byte_block: 1,
            skip_byte_block: 9,
            per_sample_iv_size: 0,
            constant_iv: Some(constant_iv),
            pssh,
        }
    }

    pub fn with_pssh(mut self, pssh: Vec<ProtectionSystemSpecificHeaderBox>) -> Self {
        self.pssh = pssh;
        self
    }

    pub fn validate(&self) -> Mp4AdapterResult<()> {
        if !matches!(self.per_sample_iv_size, 0 | 8 | 16) {
            return Err(Mp4AdapterError::CencError(
                "per_sample_iv_size must be 0, 8, or 16".to_owned(),
            ));
        }
        if self.per_sample_iv_size == 0 && self.constant_iv.is_none() {
            return Err(Mp4AdapterError::CencError(
                "constant_iv is required when per_sample_iv_size is 0".to_owned(),
            ));
        }
        if self.crypt_byte_block > 15 || self.skip_byte_block > 15 {
            return Err(Mp4AdapterError::CencError(
                "pattern crypt/skip block counts must be <= 15".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn pattern_for(&self, is_video: bool) -> (u8, u8) {
        match self.scheme {
            CencScheme::Cenc => (0, 0),
            CencScheme::Cbcs if is_video => (self.crypt_byte_block, self.skip_byte_block),
            CencScheme::Cbcs => (0, 0),
        }
    }

    pub fn to_tenc(&self, is_video: bool) -> TrackEncryptionBox {
        let (crypt, skip) = self.pattern_for(is_video);
        TrackEncryptionBox {
            full_header: FullBoxHeader::new(u8::from(self.scheme == CencScheme::Cbcs), 0),
            default_crypt_byte_block: crypt,
            default_skip_byte_block: skip,
            default_is_protected: 1,
            default_per_sample_iv_size: self.per_sample_iv_size,
            default_kid: self.key.kid(),
            default_constant_iv: (self.per_sample_iv_size == 0)
                .then(|| self.constant_iv.map(|iv| Bytes::copy_from_slice(&iv)))
                .flatten(),
        }
    }

    pub fn init_metadata(&self) -> Mp4AdapterResult<CencInitMetadata> {
        let mut pssh_boxes = Vec::with_capacity(self.pssh.len());
        for p in &self.pssh {
            pssh_boxes.push(encode_box(FourCC::PSSH, p)?);
        }
        Ok(CencInitMetadata {
            scheme: self.scheme,
            kid: self.key.kid(),
            pssh_boxes,
        })
    }

    pub(crate) fn next_iv(&self, track_id: u32, sample_seq: u64) -> Bytes {
        match self.per_sample_iv_size {
            0 => Bytes::new(),
            8 => {
                let mut iv = [0u8; 8];
                iv[0..4].copy_from_slice(&track_id.to_be_bytes());
                iv[4..8].copy_from_slice(&(sample_seq as u32).to_be_bytes());
                Bytes::copy_from_slice(&iv)
            }
            16 => {
                let mut iv = [0u8; 16];
                iv[0..4].copy_from_slice(&track_id.to_be_bytes());
                iv[8..16].copy_from_slice(&sample_seq.to_be_bytes());
                Bytes::copy_from_slice(&iv)
            }
            _ => Bytes::new(),
        }
    }
}

/// Public non-secret CENC metadata exposed on `CmafInitSegment`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CencInitMetadata {
    pub scheme: CencScheme,
    pub kid: [u8; 16],
    /// Complete serialized `pssh` boxes ready for base64 emission in DASH `<cenc:pssh>`.
    pub pssh_boxes: Vec<Bytes>,
}

/// Construct a version-1 W3C Common PSSH box listing `kids`.
pub fn common_pssh(kids: &[[u8; 16]]) -> ProtectionSystemSpecificHeaderBox {
    ProtectionSystemSpecificHeaderBox {
        full_header: FullBoxHeader::new(1, 0),
        system_id: COMMON_PSSH_SYSTEM_ID,
        key_ids: kids.to_vec(),
        data: Bytes::new(),
    }
}

/// Build AVC/HEVC length-prefixed NALU subsample ranges leaving length prefixes and NALU headers clear.
pub fn build_video_subsamples(
    sample: &[u8],
    codec: VideoCodecCommon,
    nalu_len_size: u8,
) -> Vec<SampleEncryptionSubsample> {
    let hdr_len = match codec {
        VideoCodecCommon::AVC => 1usize,
        VideoCodecCommon::HEVC => 2usize,
        _ => return Vec::new(),
    };
    let len_size = usize::from(nalu_len_size);
    if len_size == 0 || len_size > 4 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + len_size <= sample.len() {
        let mut nalu_len = 0usize;
        for &b in &sample[pos..pos + len_size] {
            nalu_len = (nalu_len << 8) | usize::from(b);
        }
        let nalu_end = pos.saturating_add(len_size).saturating_add(nalu_len);
        if nalu_len == 0 || nalu_end > sample.len() {
            // Fall back to full-sample protection if framing is unexpected.
            return Vec::new();
        }
        let total = len_size + nalu_len;
        let base_clear = len_size + hdr_len.min(nalu_len);
        if total <= base_clear || nalu_len <= hdr_len || base_clear > usize::from(u16::MAX) {
            if total <= usize::from(u16::MAX) {
                out.push(SampleEncryptionSubsample {
                    bytes_of_clear_data: total as u16,
                    bytes_of_protected_data: 0,
                });
            } else {
                let mut rem = total;
                while rem > usize::from(u16::MAX) {
                    out.push(SampleEncryptionSubsample {
                        bytes_of_clear_data: u16::MAX,
                        bytes_of_protected_data: 0,
                    });
                    rem -= usize::from(u16::MAX);
                }
                out.push(SampleEncryptionSubsample {
                    bytes_of_clear_data: rem as u16,
                    bytes_of_protected_data: 0,
                });
            }
        } else {
            let prot = nalu_end - (pos + base_clear);
            out.push(SampleEncryptionSubsample {
                bytes_of_clear_data: base_clear as u16,
                bytes_of_protected_data: prot as u32,
            });
        }
        pos = nalu_end;
    }
    if pos < sample.len() {
        return Vec::new();
    }
    out
}

fn expand_iv_16(iv: &[u8]) -> Mp4AdapterResult<[u8; 16]> {
    let mut out = [0u8; 16];
    match iv.len() {
        8 => out[..8].copy_from_slice(iv),
        16 => out.copy_from_slice(iv),
        other => {
            return Err(Mp4AdapterError::CencError(format!(
                "invalid CENC IV length {other}, expected 8 or 16"
            )));
        }
    }
    Ok(out)
}

fn validate_subsamples(
    data_len: usize,
    subsamples: &[SampleEncryptionSubsample],
) -> Mp4AdapterResult<()> {
    if subsamples.is_empty() {
        return Ok(());
    }
    let mut total = 0usize;
    for s in subsamples {
        total = total
            .checked_add(usize::from(s.bytes_of_clear_data))
            .and_then(|v| v.checked_add(s.bytes_of_protected_data as usize))
            .ok_or_else(|| Mp4AdapterError::CencError("subsample size overflow".to_owned()))?;
    }
    if total != data_len {
        return Err(Mp4AdapterError::CencError(format!(
            "subsample total {total} does not match sample length {data_len}"
        )));
    }
    Ok(())
}

/// Encrypt a sample buffer in place using `cenc` (CTR) or `cbcs` (CBC pattern).
pub fn encrypt_sample(
    scheme: CencScheme,
    key: &CencKey,
    iv: &[u8],
    crypt_byte_block: u8,
    skip_byte_block: u8,
    data: &mut [u8],
    subsamples: &[SampleEncryptionSubsample],
) -> Mp4AdapterResult<()> {
    transform_sample(
        scheme,
        key,
        iv,
        crypt_byte_block,
        skip_byte_block,
        data,
        subsamples,
        true,
    )
}

/// Decrypt a sample buffer in place using `cenc` (CTR) or `cbcs` (CBC pattern).
pub fn decrypt_sample(
    scheme: CencScheme,
    key: &CencKey,
    iv: &[u8],
    crypt_byte_block: u8,
    skip_byte_block: u8,
    data: &mut [u8],
    subsamples: &[SampleEncryptionSubsample],
) -> Mp4AdapterResult<()> {
    transform_sample(
        scheme,
        key,
        iv,
        crypt_byte_block,
        skip_byte_block,
        data,
        subsamples,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn transform_sample(
    scheme: CencScheme,
    key: &CencKey,
    iv: &[u8],
    crypt_byte_block: u8,
    skip_byte_block: u8,
    data: &mut [u8],
    subsamples: &[SampleEncryptionSubsample],
    encrypt: bool,
) -> Mp4AdapterResult<()> {
    validate_subsamples(data.len(), subsamples)?;
    let iv16 = expand_iv_16(iv)?;
    match scheme {
        CencScheme::Cenc => {
            let mut cipher = Ctr128BE::<Aes128>::new(key.key_bytes().into(), (&iv16).into());
            if subsamples.is_empty() {
                cipher.apply_keystream(data);
                return Ok(());
            }
            let mut pos = 0usize;
            for sub in subsamples {
                pos += usize::from(sub.bytes_of_clear_data);
                let prot = sub.bytes_of_protected_data as usize;
                if prot > 0 {
                    cipher.apply_keystream(&mut data[pos..pos + prot]);
                }
                pos += prot;
            }
            Ok(())
        }
        CencScheme::Cbcs => {
            let cipher = Aes128::new(key.key_bytes().into());
            let crypt_n = usize::from(crypt_byte_block);
            let skip_n = usize::from(skip_byte_block);
            let process_range = |buf: &mut [u8]| {
                let mut prev = iv16;
                let mut block = Block::<Aes128>::default();
                for (blk_idx, chunk) in buf.as_chunks_mut::<16>().0.iter_mut().enumerate() {
                    let do_crypt = if crypt_n == 0 && skip_n == 0 {
                        true
                    } else {
                        let cycle = crypt_n + skip_n;
                        (blk_idx % cycle) < crypt_n
                    };
                    if !do_crypt {
                        continue;
                    }
                    if encrypt {
                        for (dst, (&p, &v)) in block.iter_mut().zip(chunk.iter().zip(prev.iter())) {
                            *dst = p ^ v;
                        }
                        cipher.encrypt_block(&mut block);
                        chunk.copy_from_slice(&block);
                        prev.copy_from_slice(&block);
                    } else {
                        let mut ct = [0u8; 16];
                        ct.copy_from_slice(chunk);
                        block.copy_from_slice(&ct);
                        cipher.decrypt_block(&mut block);
                        for (dst, (&d, &v)) in chunk.iter_mut().zip(block.iter().zip(prev.iter())) {
                            *dst = d ^ v;
                        }
                        prev = ct;
                    }
                }
            };
            if subsamples.is_empty() {
                process_range(data);
                return Ok(());
            }
            let mut pos = 0usize;
            for sub in subsamples {
                pos += usize::from(sub.bytes_of_clear_data);
                let prot = sub.bytes_of_protected_data as usize;
                if prot > 0 {
                    process_range(&mut data[pos..pos + prot]);
                }
                pos += prot;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cenc_key_debug_redacts_secret_material() {
        let kid = [0x11; 16];
        let secret = [
            0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A,
            0x0B, 0x0C,
        ];
        let k = CencKey::new(kid, secret);
        let dbg = format!("{k:?}");
        assert!(dbg.contains("<redacted>"));
        assert!(!dbg.contains("deadbeef"));
        assert_eq!(parse_kid_uuid(&format_kid_uuid(&kid)).unwrap(), kid);
    }

    #[test]
    fn cenc_ctr_and_cbcs_pattern_roundtrip_preserve_clear_headers() {
        let key = CencKey::new([0x01; 16], [0x22; 16]);
        let iv8 = [0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02];
        let iv16 = [0x33; 16];

        // Synthetic 4-byte length-prefixed AVC IDR NALU (200 bytes payload).
        let mut sample = Vec::new();
        sample.extend_from_slice(&200u32.to_be_bytes());
        sample.push(0x65);
        for i in 0..199u8 {
            sample.push(i);
        }
        let subs = build_video_subsamples(&sample, VideoCodecCommon::AVC, 4);
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].bytes_of_clear_data, 5);
        assert_eq!(subs[0].bytes_of_protected_data, 199);

        let mut ct_cenc = sample.clone();
        encrypt_sample(CencScheme::Cenc, &key, &iv8, 0, 0, &mut ct_cenc, &subs).unwrap();
        assert_eq!(&ct_cenc[..5], &sample[..5]);
        assert_ne!(&ct_cenc[5..], &sample[5..]);
        decrypt_sample(CencScheme::Cenc, &key, &iv8, 0, 0, &mut ct_cenc, &subs).unwrap();
        assert_eq!(ct_cenc, sample);

        let mut ct_cbcs = sample.clone();
        encrypt_sample(CencScheme::Cbcs, &key, &iv16, 1, 9, &mut ct_cbcs, &subs).unwrap();
        assert_eq!(&ct_cbcs[..5], &sample[..5]);
        // First 16-byte protected block encrypted; blocks 1..10 clear; trailing < 16 bytes clear.
        assert_ne!(&ct_cbcs[5..21], &sample[5..21]);
        assert_eq!(&ct_cbcs[21..165], &sample[21..165]);
        assert_eq!(&ct_cbcs[197..], &sample[197..]);
        decrypt_sample(CencScheme::Cbcs, &key, &iv16, 1, 9, &mut ct_cbcs, &subs).unwrap();
        assert_eq!(ct_cbcs, sample);
    }
}
