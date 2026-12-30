//! H.274 V4 §8.31. Both prefix and suffix SEIs carry this syntax.
//! H.266 D.12.14 supplies a new cropped grid and PicQuant for each
//! affected picture, including pictures that inherit an earlier message.
use wire_codec::{BitCursor, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.eoi_purpose", spec = media_standards::H274_V4, clause = "8.31.2")]
pub enum VvcOptimizationPurpose {
    #[inspect(status = unspecified)]
    Unknown = 0,
    Unsuitable = 1,
    Suitable = 2,
    Optimized = 3,
}

impl TryFrom<u8> for VvcOptimizationPurpose {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        match value {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Unsuitable),
            2 => Ok(Self::Suitable),
            3 => Ok(Self::Optimized),
            _ => Err(WireCodecError::InvalidData("invalid optimization purpose")),
        }
    }
}

impl From<VvcOptimizationPurpose> for u8 {
    fn from(value: VvcOptimizationPurpose) -> Self {
        value as u8
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.eoi_spatial_resampling", spec = media_standards::H274_V4, clause = "8.31.2")]
pub enum VvcSpatialResampling {
    Unchanged = 0,
    Downsampled = 1,
    Upsampled = 2,
    /// Decoder ignores this axis. The other axis remains independent.
    #[inspect(status = reserved)]
    Reserved = 3,
}

impl TryFrom<u8> for VvcSpatialResampling {
    type Error = WireCodecError;

    fn try_from(value: u8) -> WireCodecResult<Self> {
        match value {
            0 => Ok(Self::Unchanged),
            1 => Ok(Self::Downsampled),
            2 => Ok(Self::Upsampled),
            3 => Ok(Self::Reserved),
            _ => Err(WireCodecError::InvalidData(
                "invalid spatial resampling code",
            )),
        }
    }
}

impl From<VvcSpatialResampling> for u8 {
    fn from(value: VvcSpatialResampling) -> Self {
        value as u8
    }
}

/// H.274 Table 25 and Eq. (108). The individual bits are independent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum VvcOptimizationMethod {
    ObjectBased = 0x01,
    TemporalResampling = 0x02,
    SpatialResampling = 0x04,
    TemporalQuality = 0x08,
    SpatialQuality = 0x10,
    PrivacyProtection = 0x20,
}

/// H.274 Table 26. Combining the two overwrite indications is
/// discouraged, not prohibited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum VvcObjectOptimization {
    Blur = 0x01,
    CoarserQuantization = 0x02,
    ConstantOverwrite = 0x04,
    OtherOverwrite = 0x08,
    SizeDependent = 0x10,
}

/// H.274 Table 27.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum VvcPrivacyMethod {
    Blur = 0x01,
    Replace = 0x02,
    Mask = 0x04,
    Pixelize = 0x08,
}

/// H.274 Table 28.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum VvcProtectedInformation {
    Person = 0x01,
    Vehicle = 0x02,
    Location = 0x04,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="encoder_optimization_info", spec=media_standards::H274_V4, syntax="8.31.1", semantics="8.31.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.14", role = semantics))]
#[wire_transient(
    eoi_cancel_flag,
    domain = Flag,
    doc = "Cancels earlier encoder optimization information in output order."
)]
#[wire_transient(
    eoi_orig_pic_dimensions_flag,
    domain = Flag,
    doc = "Original dimensions replace the two resampling operation codes."
)]
pub struct VvcEncoderOptimizationInfo {
    /// Persists until the next EOI-bearing picture or CLVS end.
    #[wire(domain = Flag)]
    pub eoi_persistence_flag: bool,
    /// Suitability and optimization for human viewing.
    #[wire(values = VvcOptimizationPurpose)]
    pub eoi_for_human_viewing_idc: VvcOptimizationPurpose,
    /// Suitability and optimization for machine analysis.
    #[wire(values = VvcOptimizationPurpose)]
    pub eoi_for_machine_analysis_idc: VvcOptimizationPurpose,
    /// Retained verbatim. The decoder ignores these bits.
    #[wire(domain = Reserved)]
    pub eoi_reserved_zero_2bits: u8,
    /// Original optimization mask. Zero is application-defined.
    #[wire(domain = Bitmask, reference(spec=media_standards::H274_V4,clause="Table 25",role=value_table))]
    pub eoi_type: u16,
    /// Object processing methods, including reserved high bits.
    #[wire(domain = Bitmask, reference(spec=media_standards::H274_V4,clause="Table 26",role=value_table))]
    pub eoi_object_based_idc: Option<u16>,
    /// QP difference. Zero is explicitly unknown or unspecified.
    #[wire(domain = Numeric)]
    pub eoi_quant_threshold_delta: Option<u16>,
    /// True adds the threshold to PicQuant. False subtracts it.
    #[wire(domain = Flag)]
    pub eoi_pic_quant_object_flag: Option<bool>,
    /// False for subsampling, true for upsampling.
    #[wire(domain = Flag)]
    pub eoi_temporal_resampling_type_flag: Option<bool>,
    /// Number of excluded or inserted pictures. Zero means unknown or variable.
    #[wire(domain = Numeric)]
    pub eoi_num_int_pics: Option<u8>,
    /// A positive indication refers only to the PU carrying this SEI.
    #[wire(domain = Flag)]
    pub eoi_src_pic_flag: Option<bool>,
    /// Original width in luma samples minus one.
    #[wire(domain = Numeric)]
    pub eoi_orig_pic_width_minus1: Option<u16>,
    /// Original height in luma samples minus one.
    #[wire(domain = Numeric)]
    pub eoi_orig_pic_height_minus1: Option<u16>,
    /// Horizontal spatial resampling operation.
    #[wire(values = VvcSpatialResampling)]
    pub eoi_spatial_hor_resampling_type_idc: Option<VvcSpatialResampling>,
    /// Vertical spatial resampling operation.
    #[wire(values = VvcSpatialResampling)]
    pub eoi_spatial_ver_resampling_type_idc: Option<VvcSpatialResampling>,
    /// Privacy techniques, including reserved high bits.
    #[wire(domain = Bitmask, reference(spec=media_standards::H274_V4,clause="Table 27",role=value_table))]
    pub eoi_privacy_protection_method_idc: Option<u16>,
    /// Protected categories, including reserved high bits.
    #[wire(domain = Bitmask, reference(spec=media_standards::H274_V4,clause="Table 28",role=value_table))]
    pub eoi_privacy_info_type: Option<u8>,
}

// A transmitted zero is meaningful. A nonzero mask containing only
// unassigned bits is ignored at the scope specified by §8.31.2.
fn effective(value: u16, mask: u16) -> Option<u8> {
    let low = value & mask;
    (value == 0 || low != 0).then_some(low as u8)
}

impl VvcEncoderOptimizationInfo {
    /// None means the entire EOI is ignored. A mixed mask still
    /// describes the known methods. Any extension stays opaque.
    pub fn effective_type(&self) -> Option<u8> {
        effective(self.eoi_type, 0x003f)
    }

    pub fn indicates(&self, method: VvcOptimizationMethod) -> bool {
        self.eoi_type & method as u16 != 0
    }

    pub fn effective_object_based_idc(&self) -> Option<u8> {
        effective(self.eoi_object_based_idc?, 0x001f)
    }

    pub fn effective_privacy_protection_method_idc(&self) -> Option<u8> {
        effective(self.eoi_privacy_protection_method_idc?, 0x000f)
    }

    pub fn effective_privacy_info_type(&self) -> Option<u8> {
        effective(u16::from(self.eoi_privacy_info_type?), 0x07)
    }

    /// The source grid before spatial resampling, including 65536.
    pub fn original_size(&self) -> Option<(u32, u32)> {
        Some((
            u32::from(self.eoi_orig_pic_width_minus1?) + 1,
            u32::from(self.eoi_orig_pic_height_minus1?) + 1,
        ))
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Self>> {
        use VvcOptimizationMethod::*;
        let f = Self::F;
        if b.bit(f.eoi_cancel_flag)? {
            return Ok(None);
        }
        let persistence = b.bit(f.eoi_persistence_flag)?;
        let human = b.try_map_bits(f.eoi_for_human_viewing_idc, 2, |v| {
            VvcOptimizationPurpose::try_from(v as u8)
        })?;
        let machine = b.try_map_bits(f.eoi_for_machine_analysis_idc, 2, |v| {
            let code = VvcOptimizationPurpose::try_from(v as u8)?;
            if code == VvcOptimizationPurpose::Unsuitable && human == code {
                return Err(WireCodecError::InvalidData(
                    "EOI marks both uses unsuitable",
                ));
            }
            Ok(code)
        })?;
        let reserved = b.u8_bits(f.eoi_reserved_zero_2bits, 2)?;
        let kind = b.try_map_bits(f.eoi_type, 16, |v| {
            let mask = v as u16;
            if !persistence && mask & (TemporalResampling as u16 | TemporalQuality as u16) != 0 {
                return Err(WireCodecError::InvalidData(
                    "temporal optimization requires persistent EOI",
                ));
            }
            Ok(mask)
        })?;
        let uses = |flag: VvcOptimizationMethod| kind & flag as u16 != 0;
        let objects = uses(ObjectBased)
            .then(|| b.u16_bits(f.eoi_object_based_idc, 16))
            .transpose()?;
        let delta = objects
            .is_some_and(|mask| mask & VvcObjectOptimization::CoarserQuantization as u16 != 0)
            .then(|| {
                b.try_map_ue(f.eoi_quant_threshold_delta, |v| {
                    (v <= 1023)
                        .then_some(v as u16)
                        .ok_or(WireCodecError::InvalidData(
                            "EOI quantization threshold exceeds 1023",
                        ))
                })
            })
            .transpose()?;
        let object_flag = delta
            .is_some_and(|d| d > 0)
            .then(|| b.bit(f.eoi_pic_quant_object_flag))
            .transpose()?;
        let temporal = uses(TemporalResampling)
            .then(|| b.bit(f.eoi_temporal_resampling_type_flag))
            .transpose()?;
        let count = temporal
            .is_some()
            .then(|| {
                b.try_map_ue(f.eoi_num_int_pics, |v| {
                    (v <= 63)
                        .then_some(v as u8)
                        .ok_or(WireCodecError::InvalidData(
                            "EOI intermediate picture count exceeds 63",
                        ))
                })
            })
            .transpose()?;
        let source = (temporal == Some(true) && count.is_some_and(|v| v > 0))
            .then(|| b.bit(f.eoi_src_pic_flag))
            .transpose()?;
        let (width, height, hor, ver) = if !uses(SpatialResampling) {
            (None, None, None, None)
        } else if b.bit(f.eoi_orig_pic_dimensions_flag)? {
            (
                Some(b.u16_bits(f.eoi_orig_pic_width_minus1, 16)?),
                Some(b.u16_bits(f.eoi_orig_pic_height_minus1, 16)?),
                None,
                None,
            )
        } else {
            let x = b.try_map_bits(f.eoi_spatial_hor_resampling_type_idc, 2, |v| {
                VvcSpatialResampling::try_from(v as u8)
            })?;
            let y = b.try_map_bits(f.eoi_spatial_ver_resampling_type_idc, 2, |v| {
                let y = VvcSpatialResampling::try_from(v as u8)?;
                if y == VvcSpatialResampling::Unchanged && x == y {
                    return Err(WireCodecError::InvalidData(
                        "EOI spatial resampling leaves both axes unchanged",
                    ));
                }
                Ok(y)
            })?;
            (None, None, Some(x), Some(y))
        };
        let privacy = uses(PrivacyProtection);
        Ok(Some(Self {
            eoi_persistence_flag: persistence,
            eoi_for_human_viewing_idc: human,
            eoi_for_machine_analysis_idc: machine,
            eoi_reserved_zero_2bits: reserved,
            eoi_type: kind,
            eoi_object_based_idc: objects,
            eoi_quant_threshold_delta: delta,
            eoi_pic_quant_object_flag: object_flag,
            eoi_temporal_resampling_type_flag: temporal,
            eoi_num_int_pics: count,
            eoi_src_pic_flag: source,
            eoi_orig_pic_width_minus1: width,
            eoi_orig_pic_height_minus1: height,
            eoi_spatial_hor_resampling_type_idc: hor,
            eoi_spatial_ver_resampling_type_idc: ver,
            eoi_privacy_protection_method_idc: privacy
                .then(|| b.u16_bits(f.eoi_privacy_protection_method_idc, 16))
                .transpose()?,
            eoi_privacy_info_type: privacy
                .then(|| b.u8_bits(f.eoi_privacy_info_type, 8))
                .transpose()?,
        }))
    }
}
