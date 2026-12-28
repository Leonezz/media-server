//! ISO/IEC 23001-7 Common Encryption (`cenc` AES-128-CTR and `cbcs` AES-128-CBC pattern) helpers.

use std::fmt;

use aes::{
    Aes128,
    cipher::{Block, BlockCipherDecrypt, BlockCipherEncrypt, KeyInit, KeyIvInit, StreamCipher},
};
use bytes::Bytes;
use codec_common::video::VideoCodecCommon;
use codec_h264::slice::AvcParameterSets;
use codec_hevc::slice::HevcParameterSets;
use ctr::Ctr128BE;
use mp4_formats::{
    boxes::{
        SampleEntry,
        cenc::{ProtectionSystemSpecificHeaderBox, SampleEncryptionSubsample, TrackEncryptionBox},
    },
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box},
};
use rand::RngCore;
use zeroize::Zeroize;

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
        self.key.zeroize();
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
    pub iv_seed: Option<[u8; 8]>,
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
            iv_seed: None,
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
            iv_seed: None,
            pssh,
        }
    }

    pub fn with_per_sample_iv_size(mut self, size: u8) -> Self {
        self.per_sample_iv_size = size;
        self
    }

    /// Inject a deterministic 8-byte IV prefix seed (intended for reproducible tests).
    /// When unset, every track instance generates an independent CSPRNG prefix.
    pub fn with_iv_seed(mut self, seed: [u8; 8]) -> Self {
        self.iv_seed = Some(seed);
        self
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
        if self.scheme == CencScheme::Cenc && self.per_sample_iv_size == 0 {
            return Err(Mp4AdapterError::CencError(
                "AES-128-CTR (cenc) requires per_sample_iv_size of 8 or 16".to_owned(),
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
        CencInitMetadata::try_new(self.scheme, self.key.kid(), &self.pssh)
    }
}

/// Per-track-instance IV counter state for non-repeating AES-128-CTR (`cenc`) nonces.
///
/// For 8-byte IVs, `iv[0..8]` advances from a unique 64-bit prefix while `Ctr128BE` counts blocks
/// in the expanded low 64 bits `iv[8..16]`. For 16-byte IVs, `iv[0..8]` advances from the unique
/// 64-bit prefix and `iv[8..16]` stays zero for within-sample AES-CTR block counting, ensuring
/// adjacent >16B samples and separate track instances never share `(Key, IV, block_counter)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CencIvState {
    base: u64,
    next_seq: u64,
    max_samples: u64,
}

impl CencIvState {
    pub(crate) fn from_config(cfg: &CencProtectionConfig, domain: u8) -> Self {
        let base = match cfg.iv_seed {
            Some(seed) => u64::from_be_bytes(seed) ^ (u64::from(domain) << 56),
            None => {
                let mut raw = [0u8; 8];
                rand::rng().fill_bytes(&mut raw);
                u64::from_be_bytes(raw)
            }
        };
        let max_samples = match cfg.per_sample_iv_size {
            8 => u64::from(u32::MAX),
            16 => u64::MAX,
            _ => u64::MAX,
        };
        Self {
            base,
            next_seq: 0,
            max_samples,
        }
    }

    pub(crate) fn next_iv(&mut self, per_sample_iv_size: u8) -> Mp4AdapterResult<Bytes> {
        match per_sample_iv_size {
            0 => Ok(Bytes::new()),
            8 => {
                if self.next_seq >= self.max_samples {
                    return Err(Mp4AdapterError::CencError(
                        "CENC 8-byte per-sample IV counter exhausted".to_owned(),
                    ));
                }
                let val = self.base.wrapping_add(self.next_seq);
                self.next_seq += 1;
                Ok(Bytes::copy_from_slice(&val.to_be_bytes()))
            }
            16 => {
                let next = self.next_seq.checked_add(1).ok_or_else(|| {
                    Mp4AdapterError::CencError(
                        "CENC 16-byte per-sample IV counter exhausted".to_owned(),
                    )
                })?;
                let hi = self.base.wrapping_add(self.next_seq);
                self.next_seq = next;
                let mut iv = [0u8; 16];
                iv[0..8].copy_from_slice(&hi.to_be_bytes());
                Ok(Bytes::copy_from_slice(&iv))
            }
            other => Err(Mp4AdapterError::CencError(format!(
                "unsupported per_sample_iv_size {other}"
            ))),
        }
    }
}

/// A PSSH SystemID and its complete serialized box, kept together so a
/// manifest cannot accidentally assign one protection system to another.
#[derive(Clone, PartialEq, Eq)]
pub struct CencPssh {
    system_id: [u8; 16],
    bytes: Bytes,
}

impl fmt::Debug for CencPssh {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CencPssh")
            .field("system_id", &self.system_id)
            .field("length", &self.bytes.len())
            .finish()
    }
}

impl CencPssh {
    pub fn system_id(&self) -> [u8; 16] {
        self.system_id
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Public non-secret CENC metadata exposed on `CmafInitSegment`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CencInitMetadata {
    pub scheme: CencScheme,
    pub kid: [u8; 16],
    pub pssh_boxes: Vec<CencPssh>,
}

impl CencInitMetadata {
    pub fn try_new(
        scheme: CencScheme,
        kid: [u8; 16],
        headers: &[ProtectionSystemSpecificHeaderBox],
    ) -> Mp4AdapterResult<Self> {
        let mut pssh_boxes = Vec::with_capacity(headers.len());
        for header in headers {
            pssh_boxes.push(CencPssh {
                system_id: header.system_id,
                bytes: encode_box(FourCC::PSSH, header)?,
            });
        }
        Ok(Self {
            scheme,
            kid,
            pssh_boxes,
        })
    }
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

/// Parameter-set snapshot needed to compute full clear VCL slice header lengths for CENC video tracks.
#[derive(Debug, Clone)]
pub enum CencVideoParams {
    Avc(AvcParameterSets),
    Hevc(HevcParameterSets),
}

fn push_clear_chunks(out: &mut Vec<SampleEncryptionSubsample>, mut clear: usize) {
    while clear > usize::from(u16::MAX) {
        out.push(SampleEncryptionSubsample {
            bytes_of_clear_data: u16::MAX,
            bytes_of_protected_data: 0,
        });
        clear -= usize::from(u16::MAX);
    }
    if clear > 0 {
        out.push(SampleEncryptionSubsample {
            bytes_of_clear_data: clear as u16,
            bytes_of_protected_data: 0,
        });
    }
}

fn push_clear_and_protected(
    out: &mut Vec<SampleEncryptionSubsample>,
    mut clear: usize,
    protected: usize,
) -> Mp4AdapterResult<()> {
    let prot_u32 = u32::try_from(protected)
        .map_err(|_| Mp4AdapterError::CencError("protected subsample exceeds u32::MAX".into()))?;
    while clear > usize::from(u16::MAX) {
        out.push(SampleEncryptionSubsample {
            bytes_of_clear_data: u16::MAX,
            bytes_of_protected_data: 0,
        });
        clear -= usize::from(u16::MAX);
    }
    out.push(SampleEncryptionSubsample {
        bytes_of_clear_data: clear as u16,
        bytes_of_protected_data: prot_u32,
    });
    Ok(())
}

/// Build compliant AVC/HEVC length-prefixed NALU subsample ranges:
/// - All non-VCL NALUs (SPS, PPS, VPS, AUD, SEI, etc.) stay 100% clear.
/// - Adjacent clear spans are merged to minimize `saiz`/`senc` overhead.
/// - Every VCL slice leaves its length prefix and complete parsed slice header in clear data.
/// - Invalid framing, unsupported codecs, or unparseable slice headers fail closed with an error.
pub fn build_video_subsamples(
    sample: &[u8],
    codec: VideoCodecCommon,
    nalu_len_size: u8,
    params: &CencVideoParams,
) -> Mp4AdapterResult<Vec<SampleEncryptionSubsample>> {
    match (codec, params) {
        (VideoCodecCommon::AVC, CencVideoParams::Avc(_))
        | (VideoCodecCommon::HEVC, CencVideoParams::Hevc(_)) => {}
        _ => {
            return Err(Mp4AdapterError::UnsupportedCodec(format!(
                "CENC subsample parsing is not supported for {codec:?}"
            )));
        }
    }
    let len_size = usize::from(nalu_len_size);
    if len_size == 0 || len_size > 4 {
        return Err(Mp4AdapterError::CencError(format!(
            "invalid NALU length size {nalu_len_size}, expected 1..=4"
        )));
    }
    let mut local_avc = None::<AvcParameterSets>;
    let mut local_hevc = None::<HevcParameterSets>;
    let mut out = Vec::new();
    let mut pending_clear = 0usize;
    let mut pos = 0usize;

    while pos < sample.len() {
        if pos + len_size > sample.len() {
            return Err(Mp4AdapterError::CencError(
                "truncated NALU length prefix in CENC video sample".to_owned(),
            ));
        }
        let mut nalu_len = 0usize;
        for &b in &sample[pos..pos + len_size] {
            nalu_len = (nalu_len << 8) | usize::from(b);
        }
        let nalu_start = pos + len_size;
        let nalu_end = nalu_start.checked_add(nalu_len).ok_or_else(|| {
            Mp4AdapterError::CencError("NALU length overflow in CENC video sample".to_owned())
        })?;
        if nalu_len == 0 || nalu_end > sample.len() {
            return Err(Mp4AdapterError::CencError(
                "invalid NALU length prefix in CENC video sample".to_owned(),
            ));
        }
        let nalu = &sample[nalu_start..nalu_end];
        let total = len_size + nalu_len;

        match params {
            CencVideoParams::Avc(initial_sets) => {
                let nal_type = nalu[0] & 0x1F;
                if matches!(nal_type, 7 | 8) {
                    let sets = local_avc.get_or_insert_with(|| initial_sets.clone());
                    sets.observe_bytes(Bytes::copy_from_slice(nalu));
                }
                if !(1..=5).contains(&nal_type) {
                    pending_clear += total;
                } else if matches!(nal_type, 2..=4) {
                    return Err(Mp4AdapterError::CencError(format!(
                        "AVC data partition NAL type {nal_type} is not supported for CENC"
                    )));
                } else {
                    let sets = local_avc.as_ref().unwrap_or(initial_sets);
                    let (_, _, slice_hdr_len) = sets.slice_and_data(nalu).map_err(|e| {
                        Mp4AdapterError::CencError(format!(
                            "failed to parse AVC slice header for CENC subsamples: {e}"
                        ))
                    })?;
                    let clear_in_nal = len_size + slice_hdr_len.min(nalu_len);
                    let prot = total.saturating_sub(clear_in_nal);
                    if prot == 0 {
                        pending_clear += total;
                    } else {
                        push_clear_and_protected(&mut out, pending_clear + clear_in_nal, prot)?;
                        pending_clear = 0;
                    }
                }
            }
            CencVideoParams::Hevc(initial_sets) => {
                if nalu_len < 2 {
                    return Err(Mp4AdapterError::CencError(
                        "truncated 2-byte HEVC NALU header in CENC video sample".to_owned(),
                    ));
                }
                let nal_type = (nalu[0] >> 1) & 0x3F;
                if matches!(nal_type, 32..=34) {
                    let sets = local_hevc.get_or_insert_with(|| initial_sets.clone());
                    sets.observe_bytes(Bytes::copy_from_slice(nalu));
                }
                if nal_type >= 32 {
                    pending_clear += total;
                } else {
                    let sets = local_hevc.as_ref().unwrap_or(initial_sets);
                    let (_, slice_hdr_len) = sets.slice_and_data(nalu).map_err(|e| {
                        Mp4AdapterError::CencError(format!(
                            "failed to parse HEVC slice header for CENC subsamples: {e}"
                        ))
                    })?;
                    let clear_in_nal = len_size + slice_hdr_len.min(nalu_len);
                    let prot = total.saturating_sub(clear_in_nal);
                    if prot == 0 {
                        pending_clear += total;
                    } else {
                        push_clear_and_protected(&mut out, pending_clear + clear_in_nal, prot)?;
                        pending_clear = 0;
                    }
                }
            }
        }
        pos = nalu_end;
    }

    if pending_clear > 0 {
        push_clear_chunks(&mut out, pending_clear);
    }
    Ok(out)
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

        // Real libx264 High profile SPS/PPS + multi-NALU IDR sample with SEI + SPS + PPS + slice.
        let sps: &[u8] = &[
            0x67, 0x64, 0x00, 0x0A, 0xAC, 0xD3, 0x08, 0x36, 0xC0, 0x44, 0x00, 0x00, 0x03, 0x00,
            0x04, 0x00, 0x00, 0x03, 0x00, 0xC8, 0x3C, 0x48, 0x94, 0xE0,
        ];
        let pps: &[u8] = &[0x68, 0xEA, 0xA3, 0xCB, 0x22, 0xC0];
        let mut sets = AvcParameterSets::default();
        assert!(sets.observe_bytes(Bytes::copy_from_slice(sps)));
        assert!(sets.observe_bytes(Bytes::copy_from_slice(pps)));
        let params = CencVideoParams::Avc(sets.clone());

        let sei: &[u8] = &[0x06, 0x05, 0x04, 0xDE, 0xAD, 0xBE, 0xEF, 0x80];
        let mut idr = vec![0x65, 0x88, 0x84, 0x00, 0xCF, 0xCC];
        idr.extend(0..199u8);
        let (_, _, hdr_len) = sets.slice_and_data(&idr).unwrap();

        let mut sample = Vec::new();
        for nal in [sei, sps, pps, idr.as_slice()] {
            sample.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            sample.extend_from_slice(nal);
        }
        let prefix_clear = (4 + sei.len()) + (4 + sps.len()) + (4 + pps.len()) + 4 + hdr_len;
        let prot_len = idr.len() - hdr_len;
        let subs = build_video_subsamples(&sample, VideoCodecCommon::AVC, 4, &params).unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(usize::from(subs[0].bytes_of_clear_data), prefix_clear);
        assert_eq!(subs[0].bytes_of_protected_data as usize, prot_len);

        let mut ct_cenc = sample.clone();
        encrypt_sample(CencScheme::Cenc, &key, &iv8, 0, 0, &mut ct_cenc, &subs).unwrap();
        assert_eq!(&ct_cenc[..prefix_clear], &sample[..prefix_clear]);
        assert_ne!(&ct_cenc[prefix_clear..], &sample[prefix_clear..]);
        decrypt_sample(CencScheme::Cenc, &key, &iv8, 0, 0, &mut ct_cenc, &subs).unwrap();
        assert_eq!(ct_cenc, sample);

        let mut ct_cbcs = sample.clone();
        encrypt_sample(CencScheme::Cbcs, &key, &iv16, 1, 9, &mut ct_cbcs, &subs).unwrap();
        assert_eq!(&ct_cbcs[..prefix_clear], &sample[..prefix_clear]);
        assert_ne!(
            &ct_cbcs[prefix_clear..prefix_clear + 16],
            &sample[prefix_clear..prefix_clear + 16]
        );
        assert_eq!(
            &ct_cbcs[prefix_clear + 16..prefix_clear + 160],
            &sample[prefix_clear + 16..prefix_clear + 160]
        );
        decrypt_sample(CencScheme::Cbcs, &key, &iv16, 1, 9, &mut ct_cbcs, &subs).unwrap();
        assert_eq!(ct_cbcs, sample);
    }

    #[test]
    fn cenc_iv_state_exhaustion_and_zero_iv_validation() {
        let key = CencKey::new([0x02; 16], [0x33; 16]);
        let invalid = CencProtectionConfig::cenc(key.clone()).with_per_sample_iv_size(0);
        assert!(matches!(
            invalid.validate(),
            Err(Mp4AdapterError::CencError(_))
        ));

        let mut iv8 = CencIvState::from_config(&CencProtectionConfig::cenc(key.clone()), 1);
        iv8.next_seq = u64::from(u32::MAX);
        assert!(matches!(iv8.next_iv(8), Err(Mp4AdapterError::CencError(_))));

        let cfg16 = CencProtectionConfig::cenc(key)
            .with_per_sample_iv_size(16)
            .with_iv_seed([0x10; 8]);
        let mut iv16 = CencIvState::from_config(&cfg16, 1);
        let a = iv16.next_iv(16).unwrap();
        let b = iv16.next_iv(16).unwrap();
        assert_eq!(&a[8..16], &[0u8; 8]);
        assert_eq!(&b[8..16], &[0u8; 8]);
        assert_eq!(
            u64::from_be_bytes(a[0..8].try_into().unwrap()) + 1,
            u64::from_be_bytes(b[0..8].try_into().unwrap())
        );
        iv16.next_seq = u64::MAX;
        assert!(matches!(
            iv16.next_iv(16),
            Err(Mp4AdapterError::CencError(_))
        ));
    }
}
