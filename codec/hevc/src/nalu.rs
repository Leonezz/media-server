//! ITU-T H.265 §7.3.1.2 2-byte NAL Unit Header, 6-bit [`HevcNaluType`] (`0..=63`, Table 7-1),
//! and zero-copy [`HevcNalUnit`].

use std::{borrow::Cow, num::NonZeroU8};

use bytes::{Buf, Bytes};
use codec_h26x::ParameterKind;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireCodecError,
    WireDecode, WireEncode, WireInspect, WireInspectWith, WireSchema, ebsp::unescape_ebsp_to_rbsp,
    inspect_rbsp,
};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    params::{HevcPps, HevcSps, HevcVps},
    slice::{HevcParameterSets, SlicePps, SliceSps, inspect_slice, is_base_slice},
};

/// Closed 6-bit ITU-T H.265 Table 7-1 NAL unit type (`0..=63`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(rename_all = "SCREAMING_SNAKE_CASE", table = "hevc.nal_unit_type", spec = media_standards::H265_V10, clause = "Table 7-1")]
pub enum HevcNaluType {
    /// Trailing picture (sub-layer non-reference).
    #[inspect(value = 0)]
    TrailN,
    /// Trailing picture (sub-layer reference).
    #[inspect(value = 1)]
    TrailR,
    /// Temporal sub-layer access picture (sub-layer non-reference).
    #[inspect(value = 2)]
    TsaN,
    /// Temporal sub-layer access picture (sub-layer reference).
    #[inspect(value = 3)]
    TsaR,
    /// Stepwise temporal sub-layer access picture (sub-layer non-reference).
    #[inspect(value = 4)]
    StsaN,
    /// Stepwise temporal sub-layer access picture (sub-layer reference).
    #[inspect(value = 5)]
    StsaR,
    /// Random access decodable leading picture (sub-layer non-reference).
    #[inspect(value = 6)]
    RadlN,
    /// Random access decodable leading picture (sub-layer reference).
    #[inspect(value = 7)]
    RadlR,
    /// Random access skipped leading picture (sub-layer non-reference).
    #[inspect(value = 8)]
    RaslN,
    /// Random access skipped leading picture (sub-layer reference).
    #[inspect(value = 9)]
    RaslR,
    /// Reserved non-IRAP VCL type for a sub-layer non-reference picture.
    #[inspect(value = 10, status = reserved)]
    RsvVclN10,
    /// Reserved non-IRAP VCL type for a sub-layer reference picture.
    #[inspect(value = 11, status = reserved)]
    RsvVclR11,
    /// Reserved non-IRAP VCL type for a sub-layer non-reference picture.
    #[inspect(value = 12, status = reserved)]
    RsvVclN12,
    /// Reserved non-IRAP VCL type for a sub-layer reference picture.
    #[inspect(value = 13, status = reserved)]
    RsvVclR13,
    /// Reserved non-IRAP VCL type for a sub-layer non-reference picture.
    #[inspect(value = 14, status = reserved)]
    RsvVclN14,
    /// Reserved non-IRAP VCL type for a sub-layer reference picture.
    #[inspect(value = 15, status = reserved)]
    RsvVclR15,
    /// Broken link access picture with leading pictures allowed.
    #[inspect(value = 16)]
    BlaWLp,
    /// Broken link access picture allowing only decodable leading pictures.
    #[inspect(value = 17)]
    BlaWRadl,
    /// Broken link access picture without leading pictures.
    #[inspect(value = 18)]
    BlaNLp,
    /// Instantaneous decoding refresh picture with decodable leading pictures allowed.
    #[inspect(value = 19)]
    IdrWRadl,
    /// Instantaneous decoding refresh picture without leading pictures.
    #[inspect(value = 20)]
    IdrNLp,
    /// Clean random access picture.
    #[inspect(value = 21)]
    CraNut,
    /// Reserved IRAP VCL type.
    #[inspect(value = 22, status = reserved)]
    RsvIrapVcl22,
    /// Reserved IRAP VCL type.
    #[inspect(value = 23, status = reserved)]
    RsvIrapVcl23,
    /// `24..=31`: Reserved non-IRAP VCL NAL unit types.
    #[inspect(label = "RSV_VCL", range = 24..=31, status = reserved)]
    ReservedVcl(u8),
    /// Video parameter set.
    #[inspect(value = 32)]
    VpsNut,
    /// Sequence parameter set.
    #[inspect(value = 33)]
    SpsNut,
    /// Picture parameter set.
    #[inspect(value = 34)]
    PpsNut,
    /// Access unit delimiter.
    #[inspect(value = 35)]
    AudNut,
    /// End of sequence.
    #[inspect(value = 36)]
    EosNut,
    /// End of bitstream.
    #[inspect(value = 37)]
    EobNut,
    /// Filler data.
    #[inspect(value = 38)]
    FdNut,
    /// Prefix supplemental enhancement information.
    #[inspect(value = 39)]
    PrefixSeiNut,
    /// Suffix supplemental enhancement information.
    #[inspect(value = 40)]
    SuffixSeiNut,
    /// `41..=47`: Reserved non-VCL NAL unit types.
    #[inspect(label = "RSV_NVCL", range = 41..=47, status = reserved)]
    ReservedNonVcl(u8),
    /// Unspecified non-VCL NAL unit types. RTP packetization uses a separate code space.
    #[inspect(label = "UNSPEC", range = 48..=63, status = unspecified)]
    Unspecified(u8),
}

impl HevcNaluType {
    pub fn try_from_u8(val: u8) -> HevcCodecResult<Self> {
        if val > 63 {
            return Err(HevcCodecError::InvalidNaluType(val));
        }
        Ok(Self::from_6bits(val))
    }

    /// Extract the type even when a truncated NAL lacks its second header byte.
    pub const fn from_header_byte(first: u8) -> Self {
        Self::from_6bits(first >> 1)
    }

    pub const fn from_6bits(val: u8) -> Self {
        match val & 0x3F {
            0 => Self::TrailN,
            1 => Self::TrailR,
            2 => Self::TsaN,
            3 => Self::TsaR,
            4 => Self::StsaN,
            5 => Self::StsaR,
            6 => Self::RadlN,
            7 => Self::RadlR,
            8 => Self::RaslN,
            9 => Self::RaslR,
            10 => Self::RsvVclN10,
            11 => Self::RsvVclR11,
            12 => Self::RsvVclN12,
            13 => Self::RsvVclR13,
            14 => Self::RsvVclN14,
            15 => Self::RsvVclR15,
            16 => Self::BlaWLp,
            17 => Self::BlaWRadl,
            18 => Self::BlaNLp,
            19 => Self::IdrWRadl,
            20 => Self::IdrNLp,
            21 => Self::CraNut,
            22 => Self::RsvIrapVcl22,
            23 => Self::RsvIrapVcl23,
            v @ 24..=31 => Self::ReservedVcl(v),
            32 => Self::VpsNut,
            33 => Self::SpsNut,
            34 => Self::PpsNut,
            35 => Self::AudNut,
            36 => Self::EosNut,
            37 => Self::EobNut,
            38 => Self::FdNut,
            39 => Self::PrefixSeiNut,
            40 => Self::SuffixSeiNut,
            v @ 41..=47 => Self::ReservedNonVcl(v),
            v => Self::Unspecified(v),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::TrailN => 0,
            Self::TrailR => 1,
            Self::TsaN => 2,
            Self::TsaR => 3,
            Self::StsaN => 4,
            Self::StsaR => 5,
            Self::RadlN => 6,
            Self::RadlR => 7,
            Self::RaslN => 8,
            Self::RaslR => 9,
            Self::RsvVclN10 => 10,
            Self::RsvVclR11 => 11,
            Self::RsvVclN12 => 12,
            Self::RsvVclR13 => 13,
            Self::RsvVclN14 => 14,
            Self::RsvVclR15 => 15,
            Self::BlaWLp => 16,
            Self::BlaWRadl => 17,
            Self::BlaNLp => 18,
            Self::IdrWRadl => 19,
            Self::IdrNLp => 20,
            Self::CraNut => 21,
            Self::RsvIrapVcl22 => 22,
            Self::RsvIrapVcl23 => 23,
            Self::ReservedVcl(v) | Self::ReservedNonVcl(v) | Self::Unspecified(v) => v & 0x3F,
            Self::VpsNut => 32,
            Self::SpsNut => 33,
            Self::PpsNut => 34,
            Self::AudNut => 35,
            Self::EosNut => 36,
            Self::EobNut => 37,
            Self::FdNut => 38,
            Self::PrefixSeiNut => 39,
            Self::SuffixSeiNut => 40,
        }
    }

    #[inline]
    pub const fn is_vcl(self) -> bool {
        self.as_u8() <= 31
    }

    /// Intra Random Access Point (`BLA_*`, `IDR_*`, `CRA_NUT`, `RSV_IRAP_VCL22/23`: types `16..=23`).
    #[inline]
    pub const fn is_irap(self) -> bool {
        let t = self.as_u8();
        t >= 16 && t <= 23
    }

    /// BLA, IDR or CRA. Reserved IRAP syntax alone does not start a GOP.
    #[inline]
    pub const fn is_random_access(self) -> bool {
        matches!(self.as_u8(), 16..=21)
    }

    #[inline]
    pub const fn is_idr(self) -> bool {
        matches!(self, Self::IdrWRadl | Self::IdrNLp)
    }

    /// Numbered slots maintained by the HEVC slice decoder.
    pub const fn parameter_kind(self) -> Option<ParameterKind> {
        match self {
            Self::VpsNut => Some(ParameterKind::Vps),
            Self::SpsNut => Some(ParameterKind::Sps),
            Self::PpsNut => Some(ParameterKind::Pps),
            _ => None,
        }
    }

    #[inline]
    pub const fn is_parameter_set(self) -> bool {
        self.parameter_kind().is_some()
    }
}

impl TryFrom<u8> for HevcNaluType {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<HevcNaluType> for u8 {
    #[inline]
    fn from(nalu_type: HevcNaluType) -> Self {
        nalu_type.as_u8()
    }
}

/// Validated 6-bit `nuh_layer_id` (`0..=63`, ITU-T H.265 §7.4.2.2).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcLayerId(u8);

impl HevcLayerId {
    pub const BASE: Self = Self(0);

    pub fn try_new(id: u8) -> HevcCodecResult<Self> {
        if id > 63 {
            return Err(HevcCodecError::InvalidLayerId(id));
        }
        Ok(Self(id))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for HevcLayerId {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<HevcLayerId> for u8 {
    #[inline]
    fn from(layer_id: HevcLayerId) -> Self {
        layer_id.0
    }
}

impl InspectLabel for HevcLayerId {}

/// Validated non-zero 3-bit `nuh_temporal_id_plus1` (`1..=7`, ITU-T H.265 §7.4.2.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HevcTemporalIdPlus1(NonZeroU8);

impl Default for HevcTemporalIdPlus1 {
    fn default() -> Self {
        Self::TID0
    }
}

impl HevcTemporalIdPlus1 {
    /// TemporalId `0` (`nuh_temporal_id_plus1 == 1`).
    pub const TID0: Self = Self(NonZeroU8::new(1).unwrap());

    pub fn try_new(val: u8) -> HevcCodecResult<Self> {
        if val == 0 || val > 7 {
            return Err(HevcCodecError::InvalidTemporalIdPlus1(val));
        }
        Ok(Self(NonZeroU8::new(val).unwrap()))
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0.get()
    }

    #[inline]
    pub const fn temporal_id(self) -> u8 {
        self.0.get() - 1
    }
}

impl TryFrom<u8> for HevcTemporalIdPlus1 {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl TryFrom<NonZeroU8> for HevcTemporalIdPlus1 {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(value: NonZeroU8) -> Result<Self, Self::Error> {
        Self::try_new(value.get())
    }
}

impl From<HevcTemporalIdPlus1> for u8 {
    #[inline]
    fn from(tid_plus1: HevcTemporalIdPlus1) -> Self {
        tid_plus1.get()
    }
}

impl From<HevcTemporalIdPlus1> for NonZeroU8 {
    #[inline]
    fn from(tid_plus1: HevcTemporalIdPlus1) -> Self {
        tid_plus1.0
    }
}

impl InspectLabel for HevcTemporalIdPlus1 {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        let label = match self.temporal_id() {
            0 => "TemporalId 0",
            1 => "TemporalId 1",
            2 => "TemporalId 2",
            3 => "TemporalId 3",
            4 => "TemporalId 4",
            5 => "TemporalId 5",
            _ => "TemporalId 6",
        };
        Some(Cow::Borrowed(label))
    }
}

/// 2-byte HEVC `nal_unit_header()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::H265_V10, syntax = "7.3.1.2", semantics = "7.4.2.2")]
#[wire(name = "hevc_nalu_header")]
#[wire_scope(
    nalu_header,
    doc = "Packed 2-byte NAL unit header containing forbidden_zero_bit, 6-bit nal_unit_type, 6-bit nuh_layer_id, and 3-bit nuh_temporal_id_plus1."
)]
#[wire_transient(
    forbidden_zero_bit,
    domain = Fixed,
    doc = "Forbidden bit at the start of the NAL unit.",
    constraint = "7.4.2.2",
    note = "Must be zero."
)]
pub struct HevcNaluHeader {
    /// Selects the syntax of the raw byte sequence payload.
    #[wire(values = HevcNaluType)]
    pub nal_unit_type: HevcNaluType,
    /// Layer to which this NAL unit belongs.
    #[wire(domain = Identifier, rename = "nuh_layer_id")]
    pub layer_id: HevcLayerId,
    /// Temporal sub-layer identifier plus one.
    #[wire(
        domain = Identifier,
        rename = "nuh_temporal_id_plus1",
        constraint = "7.4.2.2",
        note = "Zero is forbidden."
    )]
    pub temporal_id_plus1: HevcTemporalIdPlus1,
}

impl HevcNaluHeader {
    pub const LEN: usize = 2;

    pub const fn new(nal_unit_type: HevcNaluType) -> Self {
        Self {
            nal_unit_type,
            layer_id: HevcLayerId::BASE,
            temporal_id_plus1: HevcTemporalIdPlus1::TID0,
        }
    }

    pub const fn is_base_vcl(self) -> bool {
        self.layer_id.get() == 0 && self.nal_unit_type.is_vcl()
    }

    /// Read a NAL header without consuming or copying the following EBSP.
    pub fn from_prefix(nal: &[u8]) -> HevcCodecResult<Self> {
        Self::from_bytes(
            *nal.first_chunk()
                .ok_or(HevcCodecError::TruncatedNalHeader)?,
        )
    }

    pub fn from_bytes(bytes: [u8; 2]) -> HevcCodecResult<Self> {
        let word = u16::from_be_bytes(bytes);
        if codec_h26x::forbidden_zero_bit(bytes[0]) {
            return Err(HevcCodecError::NonZeroForbiddenBit);
        }
        let nal_unit_type = HevcNaluType::from_header_byte(bytes[0]);
        let layer_id = HevcLayerId(((word >> 3) & 0x3F) as u8);
        let tid_plus1 = HevcTemporalIdPlus1::try_new((word & 0x07) as u8)?;
        Ok(Self {
            nal_unit_type,
            layer_id,
            temporal_id_plus1: tid_plus1,
        })
    }

    #[inline]
    pub const fn to_bytes(self) -> [u8; 2] {
        let word: u16 = ((self.nal_unit_type.as_u8() as u16) << 9)
            | ((self.layer_id.get() as u16) << 3)
            | (self.temporal_id_plus1.get() as u16);
        word.to_be_bytes()
    }
}

impl TryFrom<[u8; 2]> for HevcNaluHeader {
    type Error = HevcCodecError;

    #[inline]
    fn try_from(bytes: [u8; 2]) -> Result<Self, Self::Error> {
        Self::from_bytes(bytes)
    }
}

impl From<HevcNaluHeader> for [u8; 2] {
    #[inline]
    fn from(header: HevcNaluHeader) -> Self {
        header.to_bytes()
    }
}

impl WireInspect for HevcNaluHeader {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        c.msb_fields::<2, _, _, HevcCodecError, _>(f.nalu_header, |b| {
            b.try_map_bit(f.forbidden_zero_bit, |bit| {
                if bit {
                    Err(HevcCodecError::NonZeroForbiddenBit)
                } else {
                    Ok(false)
                }
            })?;
            let nal_unit_type =
                b.try_map_bits(f.nal_unit_type, 6, |v| HevcNaluType::try_from_u8(v as u8))?;
            let layer_id = b.try_map_bits(f.layer_id, 6, |v| HevcLayerId::try_new(v as u8))?;
            let temporal_id_plus1 = b.try_map_bits(f.temporal_id_plus1, 3, |v| {
                HevcTemporalIdPlus1::try_new(v as u8)
            })?;
            Ok(Self {
                nal_unit_type,
                layer_id,
                temporal_id_plus1,
            })
        })
        .map_err(|err| match err {
            HevcCodecError::Wire(WireCodecError::UnexpectedEof { .. }) => {
                HevcCodecError::TruncatedNalHeader
            }
            other => other,
        })
    }
}

impl WireDecode for HevcNaluHeader {
    type Error = HevcCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for HevcNaluHeader {
    type Error = HevcCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&self.to_bytes());
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

/// Header facts for one access unit. Parametric and auxiliary NALs keep
/// their original order. Only the first layer-zero VCL can identify the
/// base picture, irrespective of where another layer places its IRAP.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HevcAccessUnitHeaders {
    base: Option<HevcNaluType>,
    layered: bool,
}

impl HevcAccessUnitHeaders {
    pub fn from_nalus(units: &[HevcNalUnit]) -> Self {
        let mut headers = Self::default();
        for unit in units {
            headers.observe(unit.header);
        }
        headers
    }

    pub fn observe(&mut self, header: HevcNaluHeader) {
        self.layered |= header.layer_id != HevcLayerId::BASE;
        if header.is_base_vcl() {
            self.base.get_or_insert(header.nal_unit_type);
        }
    }

    pub fn base_vcl(self) -> Option<HevcNaluType> {
        self.base
    }

    pub fn is_layered(self) -> bool {
        self.layered
    }

    /// Only a base-layer BLA, IDR or CRA can start independent decoding.
    pub fn is_random_access(self) -> bool {
        self.base.is_some_and(HevcNaluType::is_random_access)
    }
}

/// Zero-copy ITU-T H.265 NAL unit (`2`-byte header + EBSP body [`Bytes`]).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "hevc_nalu", spec = media_standards::H265_V10, syntax = "7.3.1.1", semantics = "7.4.2.1")]
#[wire_opaque(
    unspecified_payload,
    rename = "ebsp_payload",
    id = "unspecified_ebsp_payload",
    doc = "Unspecified NAL unit payload with no identified application syntax.",
    table = "Table 7-1"
)]
pub struct HevcNalUnit {
    /// 2-byte HEVC NAL unit header identifying payload syntax type, layer ID, and temporal sub-layer.
    #[wire(domain = Structure)]
    pub header: HevcNaluHeader,
    /// EBSP containing the syntax selected by NAL unit type and layer, with emulation-prevention bytes retained.
    #[wire(domain = Structure, rename = "ebsp_payload")]
    pub payload: Bytes,
}

impl HevcNalUnit {
    pub fn new(header: HevcNaluHeader, payload: Bytes) -> Self {
        Self { header, payload }
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        HevcNaluHeader::LEN + self.payload.len()
    }

    /// Unescape emulation-prevention `0x00 0x00 0x03` sequences into RBSP (`Cow::Borrowed` when none present).
    pub fn rbsp_payload(&self) -> Cow<'_, [u8]> {
        unescape_ebsp_to_rbsp(&self.payload)
    }
}

impl WireInspect for HevcNalUnit {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_wire_with(c, &HevcParameterSets::default())
    }
}

impl WireInspectWith<&HevcParameterSets> for HevcNalUnit {
    type Error = HevcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        sets: &HevcParameterSets,
    ) -> HevcCodecResult<Self> {
        let f = &Self::F;
        let header = HevcNaluHeader::decode_wire(c)?;
        let start = c.current_byte_offset();
        // Unspecified NAL units can carry other vendors' data. Require all
        // transport discriminants and the RPU prefix before interpreting it.
        let mut prefix = [0];
        let dolby = header.nal_unit_type == HevcNaluType::Unspecified(62)
            && header.layer_id == HevcLayerId::BASE
            && header.temporal_id_plus1 == HevcTemporalIdPlus1::TID0
            && c.peek_up_to(&mut prefix) == 1
            && prefix[0] == codec_video_metadata::dovi::NAL_PREFIX;
        let field = if matches!(header.nal_unit_type, HevcNaluType::Unspecified(_)) && !dolby {
            f.unspecified_payload
        } else {
            f.payload
        };
        let payload = c.remaining_bytes(field);
        if C::TRACING {
            // The header has already been consumed. Trace just the known RBSP
            // prefix, leaving the full EBSP (including any tail) accessible.
            let tree = match header.nal_unit_type {
                // Higher layers can use a different parameter-set syntax and
                // ID space. Keep the raw range without a layer-zero parse.
                ty if ty.is_parameter_set() && header.layer_id != HevcLayerId::BASE => {
                    return Ok(Self { header, payload });
                }
                HevcNaluType::VpsNut => {
                    inspect_rbsp(HevcVps::F.vps_rbsp, &payload, |b| HevcVps::decode_rbsp(b)).tree
                }
                HevcNaluType::SpsNut => {
                    inspect_rbsp(HevcSps::F.sps_rbsp, &payload, |b| SliceSps::decode_rbsp(b)).tree
                }
                HevcNaluType::PpsNut => {
                    inspect_rbsp(HevcPps::F.pps_rbsp, &payload, |b| SlicePps::decode_rbsp(b)).tree
                }
                HevcNaluType::PrefixSeiNut if header.layer_id == HevcLayerId::BASE => {
                    crate::sei::inspect(&payload, sets).tree
                }
                HevcNaluType::PrefixSeiNut => codec_h26x::inspect_sei(&payload),
                HevcNaluType::SuffixSeiNut => crate::picture_hash::inspect_suffix(&payload),
                HevcNaluType::AudNut => codec_h26x::inspect_aud(&payload, true).tree,
                _ if dolby => codec_video_metadata::dovi::inspect_nalu(&payload).tree,
                _ if is_base_slice(header) => inspect_slice(&payload, header, sets),
                _ => return Ok(Self { header, payload }),
            };
            c.mount_subtree_here(start as u32, tree);
        }
        Ok(Self { header, payload })
    }
}

impl WireDecode for HevcNalUnit {
    type Error = HevcCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for HevcNalUnit {
    type Error = HevcCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.header.encode(writer)?;
        writer.write_slice(&self.payload);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
