//! ITU-T H.266 §§7.3.1.2 and 7.4.2.2, including decoder discard rules.

use std::num::NonZeroU8;

use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use crate::{VvcCodecError, VvcCodecResult};

// Keep the public code, spelling and the inspection value table in lockstep.
macro_rules! nalu_types {
    ($($name:ident = $code:tt => $label:tt $(, $status:ident)?;)+) => {
        /// H.266 Table 5. The code space is exactly five bits wide.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
        #[repr(u8)]
        #[inspect(table = "vvc.nal_unit_type", spec = media_standards::H266_V4, clause = "Table 5")]
        pub enum VvcNaluType {
            $(
                #[inspect(value = $code, label = $label $(, status = $status)?)]
                $name = $code,
            )+
        }

        impl VvcNaluType {
            pub const fn label(self) -> &'static str {
                match self { $(Self::$name => $label,)+ }
            }
        }

        impl TryFrom<u8> for VvcNaluType {
            type Error = VvcCodecError;
            fn try_from(code: u8) -> VvcCodecResult<Self> {
                match code {
                    $($code => Ok(Self::$name),)+
                    _ => Err(VvcCodecError::invalid(VvcNaluHeader::F.nal_unit_type, code)),
                }
            }
        }
    };
}

nalu_types! {
    TrailNut = 0 => "TRAIL_NUT";
    StsaNut = 1 => "STSA_NUT";
    RadlNut = 2 => "RADL_NUT";
    RaslNut = 3 => "RASL_NUT";
    RsvVcl4 = 4 => "RSV_VCL_4", reserved;
    RsvVcl5 = 5 => "RSV_VCL_5", reserved;
    RsvVcl6 = 6 => "RSV_VCL_6", reserved;
    IdrWRadl = 7 => "IDR_W_RADL";
    IdrNLp = 8 => "IDR_N_LP";
    CraNut = 9 => "CRA_NUT";
    GdrNut = 10 => "GDR_NUT";
    RsvIrap11 = 11 => "RSV_IRAP_11", reserved;
    OpiNut = 12 => "OPI_NUT";
    DciNut = 13 => "DCI_NUT";
    VpsNut = 14 => "VPS_NUT";
    SpsNut = 15 => "SPS_NUT";
    PpsNut = 16 => "PPS_NUT";
    PrefixApsNut = 17 => "PREFIX_APS_NUT";
    SuffixApsNut = 18 => "SUFFIX_APS_NUT";
    PhNut = 19 => "PH_NUT";
    AudNut = 20 => "AUD_NUT";
    EosNut = 21 => "EOS_NUT";
    EobNut = 22 => "EOB_NUT";
    PrefixSeiNut = 23 => "PREFIX_SEI_NUT";
    SuffixSeiNut = 24 => "SUFFIX_SEI_NUT";
    FdNut = 25 => "FD_NUT";
    RsvNvcl26 = 26 => "RSV_NVCL_26", reserved;
    RsvNvcl27 = 27 => "RSV_NVCL_27", reserved;
    Unspec28 = 28 => "UNSPEC_28", unspecified;
    Unspec29 = 29 => "UNSPEC_29", unspecified;
    Unspec30 = 30 => "UNSPEC_30", unspecified;
    Unspec31 = 31 => "UNSPEC_31", unspecified;
}

impl VvcNaluType {
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// Table 5 includes reserved VCL code points.
    pub const fn is_vcl(self) -> bool {
        self.code() <= Self::RsvIrap11.code()
    }

    pub const fn is_idr(self) -> bool {
        matches!(self, Self::IdrWRadl | Self::IdrNLp)
    }

    /// Assigned IRAP types only. GDR is gradual refresh, not an IRAP.
    pub const fn is_irap(self) -> bool {
        self.is_idr() || matches!(self, Self::CraNut)
    }

    pub const fn is_parameter_set(self) -> bool {
        matches!(
            self,
            Self::VpsNut | Self::SpsNut | Self::PpsNut | Self::PrefixApsNut | Self::SuffixApsNut
        )
    }

    pub const fn is_reserved(self) -> bool {
        matches!(
            self,
            Self::RsvVcl4
                | Self::RsvVcl5
                | Self::RsvVcl6
                | Self::RsvIrap11
                | Self::RsvNvcl26
                | Self::RsvNvcl27
        )
    }

    pub const fn is_unspecified(self) -> bool {
        self.code() >= Self::Unspec28.code()
    }

    /// §§7.4.2.4.3–4. The first such non-VCL NAL between two pictures
    /// marks the new AU. Prefix SEI and UNSPEC_28/29 can also be between
    /// slices, in which case the previous picture is still incomplete.
    pub(crate) const fn is_au_prefix(self, previous_complete: bool) -> bool {
        use VvcNaluType::*;
        match self {
            AudNut | OpiNut | DciNut | VpsNut | SpsNut | PpsNut | PrefixApsNut | PhNut => true,
            PrefixSeiNut | Unspec28 | Unspec29 => previous_complete,
            _ => false,
        }
    }

    /// §§7.4.2.4.3–4. These NAL units cannot precede a PU's first slice.
    pub(crate) const fn requires_preceding_vcl(self) -> bool {
        use VvcNaluType::*;
        matches!(
            self,
            SuffixApsNut | SuffixSeiNut | FdNut | EosNut | EobNut | Unspec30 | Unspec31
        )
    }

    const fn requires_tid_zero(self) -> bool {
        self.is_irap()
            || matches!(
                self,
                Self::GdrNut
                    | Self::RsvIrap11
                    | Self::OpiNut
                    | Self::DciNut
                    | Self::VpsNut
                    | Self::SpsNut
                    | Self::EosNut
                    | Self::EobNut
            )
    }
}

impl From<VvcNaluType> for u8 {
    fn from(value: VvcNaluType) -> Self {
        value.code()
    }
}

/// Six-bit wire value. Values above 55 require the entire NAL to be discarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VvcLayerId(u8);

impl VvcLayerId {
    pub const BASE: Self = Self(0);
    pub const MAX_ASSIGNED: u8 = 55;
    pub const fn get(self) -> u8 {
        self.0
    }
    pub const fn is_reserved(self) -> bool {
        self.0 > Self::MAX_ASSIGNED
    }
}

impl TryFrom<u8> for VvcLayerId {
    type Error = VvcCodecError;
    fn try_from(value: u8) -> VvcCodecResult<Self> {
        if value >= (1 << LAYER_BITS) {
            return Err(VvcCodecError::invalid(VvcNaluHeader::F.nuh_layer_id, value));
        }
        Ok(Self(value))
    }
}

impl From<VvcLayerId> for u8 {
    fn from(value: VvcLayerId) -> Self {
        value.get()
    }
}

impl InspectLabel for VvcLayerId {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VvcTemporalIdPlus1(NonZeroU8);

impl VvcTemporalIdPlus1 {
    pub const TID0: Self = Self(NonZeroU8::MIN);
    pub const TID1: Self = Self(NonZeroU8::new(2).unwrap());
    pub const fn get(self) -> u8 {
        self.0.get()
    }
}

impl TryFrom<u8> for VvcTemporalIdPlus1 {
    type Error = VvcCodecError;
    fn try_from(value: u8) -> VvcCodecResult<Self> {
        NonZeroU8::new(value)
            .filter(|n| n.get() < (1 << TEMPORAL_BITS))
            .map(Self)
            .ok_or_else(|| VvcCodecError::invalid(VvcNaluHeader::F.nuh_temporal_id_plus1, value))
    }
}

impl From<VvcTemporalIdPlus1> for u8 {
    fn from(value: VvcTemporalIdPlus1) -> Self {
        value.get()
    }
}

impl InspectLabel for VvcTemporalIdPlus1 {}

const LAYER_BITS: u32 = 6;
const TEMPORAL_BITS: u32 = 3;
const TYPE_BITS: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "vvc_nal_unit_header", spec = media_standards::H266_V4, syntax = "7.3.1.2", semantics = "7.4.2.2")]
#[wire_scope(nalu_header, doc = "Two-byte VVC NAL unit header.")]
#[wire_transient(forbidden_zero_bit, domain = Fixed, doc = "Must be zero.")]
pub struct VvcNaluHeader {
    /// Reserved zero bit. If set, a V4 decoder discards the NAL unit.
    #[wire(domain = Reserved)]
    pub nuh_reserved_zero_bit: bool,
    /// Layer identifier, with 56 through 63 reserved for future use.
    #[wire(domain = Identifier)]
    pub nuh_layer_id: VvcLayerId,
    /// Selects the RBSP syntax.
    #[wire(values = VvcNaluType)]
    pub nal_unit_type: VvcNaluType,
    /// Temporal sublayer index plus one. Zero is forbidden.
    #[wire(domain = Numeric)]
    pub nuh_temporal_id_plus1: VvcTemporalIdPlus1,
}

impl VvcNaluHeader {
    pub const LEN: usize = 2;

    pub const fn new(nal_unit_type: VvcNaluType) -> Self {
        Self {
            nuh_reserved_zero_bit: false,
            nuh_layer_id: VvcLayerId::BASE,
            nal_unit_type,
            nuh_temporal_id_plus1: if matches!(nal_unit_type, VvcNaluType::StsaNut) {
                VvcTemporalIdPlus1::TID1
            } else {
                VvcTemporalIdPlus1::TID0
            },
        }
    }

    pub fn from_prefix(nal: &[u8]) -> VvcCodecResult<Self> {
        Self::decode_prefix(nal).map(|(header, _)| header)
    }

    pub const fn temporal_id(self) -> u8 {
        self.nuh_temporal_id_plus1.get() - 1
    }

    pub const fn must_discard(self) -> bool {
        self.nuh_reserved_zero_bit
            || self.nuh_layer_id.is_reserved()
            || self.nal_unit_type.is_reserved()
    }

    fn validate_tid(
        kind: VvcNaluType,
        layer: VvcLayerId,
        reserved: bool,
        tid: VvcTemporalIdPlus1,
    ) -> VvcCodecResult<VvcTemporalIdPlus1> {
        // §7.4.2.2. A future header is removed before applying the
        // type-specific constraints of this version of the specification.
        if reserved || layer.is_reserved() {
            return Ok(tid);
        }
        // §7.4.3.3: VPS layer IDs increase strictly and the first
        // layer is independent. Other STSA layers require VPS context.
        let base_stsa = kind == VvcNaluType::StsaNut && layer == VvcLayerId::BASE;
        if (kind.requires_tid_zero() && tid != VvcTemporalIdPlus1::TID0)
            || (base_stsa && tid == VvcTemporalIdPlus1::TID0)
        {
            return Err(VvcCodecError::invalid(
                Self::F.nuh_temporal_id_plus1,
                tid.get(),
            ));
        }
        Ok(tid)
    }

    pub fn to_bytes(self) -> VvcCodecResult<[u8; Self::LEN]> {
        Self::validate_tid(
            self.nal_unit_type,
            self.nuh_layer_id,
            self.nuh_reserved_zero_bit,
            self.nuh_temporal_id_plus1,
        )?;
        Ok([
            (u8::from(self.nuh_reserved_zero_bit) << LAYER_BITS) | self.nuh_layer_id.get(),
            (self.nal_unit_type.code() << TEMPORAL_BITS) | self.nuh_temporal_id_plus1.get(),
        ])
    }
}

impl WireInspect for VvcNaluHeader {
    type Error = VvcCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> VvcCodecResult<Self> {
        let f = &Self::F;
        c.msb_fields::<2, _, _, VvcCodecError, _>(f.nalu_header, |b| {
            b.try_map_bit(f.forbidden_zero_bit, |v| {
                if v {
                    Err(VvcCodecError::invalid(f.forbidden_zero_bit, v))
                } else {
                    Ok(v)
                }
            })?;
            let nuh_reserved_zero_bit = b.bit(f.nuh_reserved_zero_bit)?;
            let nuh_layer_id = b.try_map_bits(f.nuh_layer_id, LAYER_BITS, |v| {
                VvcLayerId::try_from(v as u8)
            })?;
            let nal_unit_type = b.try_map_bits(f.nal_unit_type, TYPE_BITS, |v| {
                VvcNaluType::try_from(v as u8)
            })?;
            let nuh_temporal_id_plus1 =
                b.try_map_bits(f.nuh_temporal_id_plus1, TEMPORAL_BITS, |v| {
                    Self::validate_tid(
                        nal_unit_type,
                        nuh_layer_id,
                        nuh_reserved_zero_bit,
                        VvcTemporalIdPlus1::try_from(v as u8)?,
                    )
                })?;
            Ok(Self {
                nuh_reserved_zero_bit,
                nuh_layer_id,
                nal_unit_type,
                nuh_temporal_id_plus1,
            })
        })
    }
}

impl WireDecode for VvcNaluHeader {
    type Error = VvcCodecError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> VvcCodecResult<Self> {
        Self::decode_wire(r)
    }
}

impl WireEncode for VvcNaluHeader {
    type Error = VvcCodecError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> VvcCodecResult<()> {
        w.write_slice(&self.to_bytes()?);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

pub use crate::unit::VvcNalUnit;
