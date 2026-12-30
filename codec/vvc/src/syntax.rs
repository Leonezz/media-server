//! Context-free non-parameter-set RBSP syntax.

use crate::{
    VvcApsPrefix, VvcCodecError, VvcCodecResult, VvcNaluType, VvcPpsPrefix, VvcProfileTierLevel,
    VvcSpsPrefix, VvcVpsPrefix,
    params::{MAX_PPS_ID, bounded_bits, bounded_ue},
    profile::zero,
};
use wire_codec::{BitCursor, InspectLabel, WireCodecError, WireSchema};

/// Decoded syntax for one NAL. Only the explicitly named prefixes have been
/// read for parameter sets, pictures and slices. A slice can refer to a
/// separate PH and never establishes a random access point by itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcSyntax {
    Vps(VvcVpsPrefix),
    Sps(VvcSpsPrefix),
    Pps(VvcPpsPrefix),
    Aps(VvcApsPrefix),
    PictureHeader(VvcPictureHeaderPrefix),
    Slice(VvcSlicePrefix),
    Aud(VvcAud),
    Dci(VvcDci),
    Opi(VvcOpi),
    EndOfSequence,
    EndOfBitstream,
    Filler { bytes: usize },
    Sei(std::sync::Arc<codec_h26x::VvcSeiMessages>),
    Discarded,
    Unspecified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "picture_header_structure", spec = media_standards::H266_V4, syntax = "7.3.2.8", semantics = "7.4.3.8")]
pub struct VvcPictureHeaderPrefix {
    /// Set for a declared GDR or IRAP picture. A clear bit excludes GDR but still permits IRAP.
    #[wire(domain = Flag)]
    pub ph_gdr_or_irap_pic_flag: bool,
    /// Forbid using this picture as a reference when set. A clear flag permits such use.
    #[wire(domain = Flag)]
    pub ph_non_ref_pic_flag: bool,
    /// The declared refresh picture is GDR when set and IRAP when clear.
    #[wire(domain = Flag)]
    pub ph_gdr_pic_flag: Option<bool>,
    /// Allow inter-predicted slices in this picture.
    #[wire(domain = Flag)]
    pub ph_inter_slice_allowed_flag: bool,
    /// Allow intra slices when inter slices are permitted.
    #[wire(domain = Flag)]
    pub ph_intra_slice_allowed_flag: Option<bool>,
    /// Picture parameter set selected for the current picture.
    #[wire(domain = Identifier)]
    pub ph_pic_parameter_set_id: u8,
}

impl VvcPictureHeaderPrefix {
    pub(crate) fn decode(
        b: &mut impl BitCursor,
        slice_kind: Option<VvcNaluType>,
    ) -> VvcCodecResult<Self> {
        let f = &Self::F;
        // §§3.58, 7.4.2.2, 7.4.3.8: a GDR slice cannot be mixed with other
        // NAL types. A standalone PH has no associated slice type yet.
        let ph_gdr_or_irap_pic_flag = b.try_map_bit(f.ph_gdr_or_irap_pic_flag, |flag| {
            if !flag && slice_kind == Some(VvcNaluType::GdrNut) {
                return Err(VvcCodecError::invalid(f.ph_gdr_or_irap_pic_flag, flag));
            }
            Ok(flag)
        })?;
        let ph_non_ref_pic_flag = b.bit(f.ph_non_ref_pic_flag)?;
        let ph_gdr_pic_flag = ph_gdr_or_irap_pic_flag
            .then(|| {
                b.try_map_bit(f.ph_gdr_pic_flag, |flag| {
                    if slice_kind.is_some_and(|kind| (kind == VvcNaluType::GdrNut) != flag) {
                        return Err(VvcCodecError::invalid(f.ph_gdr_pic_flag, flag));
                    }
                    Ok(flag)
                })
            })
            .transpose()?;
        let ph_inter_slice_allowed_flag = b.bit(f.ph_inter_slice_allowed_flag)?;
        let ph_intra_slice_allowed_flag = ph_inter_slice_allowed_flag
            .then(|| b.bit(f.ph_intra_slice_allowed_flag))
            .transpose()?;
        let ph_pic_parameter_set_id = bounded_ue(b, f.ph_pic_parameter_set_id, MAX_PPS_ID)?;
        Ok(Self {
            ph_gdr_or_irap_pic_flag,
            ph_non_ref_pic_flag,
            ph_gdr_pic_flag,
            ph_inter_slice_allowed_flag,
            ph_intra_slice_allowed_flag,
            ph_pic_parameter_set_id,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "slice_header", spec = media_standards::H266_V4, syntax = "7.3.7", semantics = "7.4.8")]
#[wire_transient(
    sh_picture_header_in_slice_header_flag,
    domain = Flag,
    doc = "Whether this slice includes picture_header_structure()."
)]
pub struct VvcSlicePrefix {
    /// Absent if the slice refers to a picture header in a separate NAL.
    #[wire(skip)]
    pub picture_header: Option<VvcPictureHeaderPrefix>,
}

impl VvcSlicePrefix {
    pub(crate) fn decode(b: &mut impl BitCursor, kind: VvcNaluType) -> VvcCodecResult<Self> {
        let in_slice = b.bit(Self::F.sh_picture_header_in_slice_header_flag)?;
        let picture_header = in_slice
            .then(|| {
                b.scope(VvcPictureHeaderPrefix::SCHEMA.root, |b| {
                    VvcPictureHeaderPrefix::decode(b, Some(kind))
                })
            })
            .transpose()?;
        Ok(Self { picture_header })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "vvc.aud_pic_type", spec = media_standards::H266_V4, clause = "Table 7")]
pub enum VvcAudPicType {
    #[inspect(value = 0, label = "I")]
    I,
    #[inspect(value = 1, label = "P, I")]
    POrI,
    #[inspect(value = 2, label = "B, P, I")]
    BOrPOrI,
    #[inspect(range = 3..=7, label = "Reserved", status = reserved)]
    Reserved(u8),
}

impl VvcAudPicType {
    pub const fn code(self) -> u8 {
        match self {
            Self::I => 0,
            Self::POrI => 1,
            Self::BOrPOrI => 2,
            Self::Reserved(value) => value,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "access_unit_delimiter_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.10", semantics = "7.4.3.10")]
pub struct VvcAud {
    /// The access unit is an intra random access point or gradual decoding refresh access unit.
    #[wire(domain = Flag)]
    pub aud_irap_or_gdr_flag: bool,
    /// Set of slice types permitted by the access unit delimiter.
    #[wire(values = VvcAudPicType)]
    pub aud_pic_type: VvcAudPicType,
}

impl VvcAud {
    pub(crate) fn decode(b: &mut impl BitCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let aud_irap_or_gdr_flag = b.bit(f.aud_irap_or_gdr_flag)?;
        let aud_pic_type = b.try_map_bits(f.aud_pic_type, 3, |v| {
            Ok::<_, VvcCodecError>(match v {
                0 => VvcAudPicType::I,
                1 => VvcAudPicType::POrI,
                2 => VvcAudPicType::BOrPOrI,
                v => VvcAudPicType::Reserved(v as u8),
            })
        })?;
        trailing_bits(b)?;
        Ok(Self {
            aud_irap_or_gdr_flag,
            aud_pic_type,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "decoding_capability_information_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.1", semantics = "7.4.3.1")]
#[wire_transient(
    dci_num_ptls_minus1,
    domain = Numeric,
    doc = "Number of profile-tier-level structures minus one."
)]
pub struct VvcDci {
    /// Nonzero values are ignored by conforming V4 decoders.
    #[wire(domain = Reserved)]
    pub dci_reserved_zero_4bits: u8,
    #[wire(skip)]
    pub profile_tier_levels: Vec<VvcProfileTierLevel>,
    /// Additional decoding capability data may follow the profile declarations when set.
    #[wire(domain = Flag)]
    pub dci_extension_flag: bool,
}

impl VvcDci {
    pub(crate) fn decode(b: &mut impl BitCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let dci_reserved_zero_4bits = b.u8_bits(f.dci_reserved_zero_4bits, 4)?;
        let count_minus1 = bounded_bits(b, f.dci_num_ptls_minus1, 4, 14)?;
        let mut profile_tier_levels = Vec::new();
        for i in 0..=count_minus1 {
            profile_tier_levels.push(b.scope_indexed(
                VvcProfileTierLevel::SCHEMA.root,
                u32::from(i),
                |b| VvcProfileTierLevel::decode(b, 0),
            )?);
        }
        let dci_extension_flag = b.bit(f.dci_extension_flag)?;
        if !dci_extension_flag {
            trailing_bits(b)?;
        }
        Ok(Self {
            dci_reserved_zero_4bits,
            profile_tier_levels,
            dci_extension_flag,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "operating_point_information_rbsp", spec = media_standards::H266_V4, syntax = "7.3.2.2", semantics = "7.4.3.2")]
#[wire_transient(opi_ols_info_present_flag, domain = Flag, doc = "Whether opi_ols_idx follows.")]
#[wire_transient(opi_htid_info_present_flag, domain = Flag, doc = "Whether opi_htid_plus1 follows.")]
pub struct VvcOpi {
    /// Index of the output layer set selected for the operating point.
    #[wire(domain = Numeric)]
    pub opi_ols_idx: Option<u32>,
    /// Exclusive TemporalId limit, or zero for IRAP and zero-recovery GDR pictures only.
    #[wire(domain = Numeric)]
    pub opi_htid_plus1: Option<u8>,
    /// Additional operating point data may follow the layer selection when set.
    #[wire(domain = Flag)]
    pub opi_extension_flag: bool,
}

impl VvcOpi {
    pub(crate) fn decode(b: &mut impl BitCursor) -> VvcCodecResult<Self> {
        let f = &Self::F;
        let ols = b.bit(f.opi_ols_info_present_flag)?;
        let htid = b.bit(f.opi_htid_info_present_flag)?;
        let opi_ols_idx = ols
            .then(|| {
                b.try_map_ue(f.opi_ols_idx, |value| {
                    if value > u64::from(crate::access::MAX_OLS_INDEX) {
                        return Err(VvcCodecError::invalid(f.opi_ols_idx, value));
                    }
                    Ok(value as u32)
                })
            })
            .transpose()?;
        let opi_htid_plus1 = htid.then(|| b.u8_bits(f.opi_htid_plus1, 3)).transpose()?;
        let opi_extension_flag = b.try_map_bit(f.opi_extension_flag, |extension| {
            if !ols && !htid && !extension {
                return Err(VvcCodecError::picture("empty operating point information"));
            }
            Ok(extension)
        })?;
        if !opi_extension_flag {
            trailing_bits(b)?;
        }
        Ok(Self {
            opi_ols_idx,
            opi_htid_plus1,
            opi_extension_flag,
        })
    }
}

#[derive(WireSchema)]
#[wire(name = "rbsp_trailing_bits", spec = media_standards::H266_V4, syntax = "7.3.2.16", semantics = "7.4.3.16")]
#[wire_transient(rbsp_stop_one_bit, domain = Fixed, doc = "Fixed stop bit equal to one.")]
#[wire_transient(rbsp_alignment_zero_bit, domain = Reserved, doc = "Fixed zero padding to byte alignment.")]
struct TrailingBits;

pub(crate) fn trailing_bits(b: &mut impl BitCursor) -> VvcCodecResult<()> {
    let f = &TrailingBits::F;
    b.scope(TrailingBits::SCHEMA.root, |b| {
        b.try_map_bit(f.rbsp_stop_one_bit, |v| {
            if v {
                Ok(())
            } else {
                Err(VvcCodecError::invalid(f.rbsp_stop_one_bit, v))
            }
        })?;
        while !b.is_byte_aligned() {
            zero(b, f.rbsp_alignment_zero_bit)?;
        }
        if b.has_bits(1) {
            return Err(WireCodecError::InvalidData(
                "unexpected data following rbsp_trailing_bits",
            )
            .into());
        }
        Ok(())
    })
}
