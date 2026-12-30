//! ITU-T H.274 §8.22. Depths and disparities have distinct presence
//! flags. Preserve both the original binary values and their precision.
use super::{VvcSeiPayload, buffer_bytes};
use crate::{SeiData, SeiPayload};
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.depth_representation_type", spec = media_standards::H274_V4, clause = "Table 17")]
pub enum VvcDepthRepresentationType {
    #[inspect(value = 0)]
    InverseZ,
    #[inspect(value = 1)]
    Disparity,
    #[inspect(value = 2)]
    Z,
    #[inspect(value = 3)]
    NonlinearDisparity,
    /// Decoders allow codes 4 to 15 and ignore all bits following the code.
    #[inspect(range = 4..=15, status = reserved)]
    Reserved(u8),
}

impl VvcDepthRepresentationType {
    pub const fn code(self) -> u8 {
        match self {
            Self::InverseZ => 0,
            Self::Disparity => 1,
            Self::Z => 2,
            Self::NonlinearDisparity => 3,
            Self::Reserved(code) => code,
        }
    }

    fn parse(value: u64) -> WireCodecResult<Self> {
        Ok(match value {
            0 => Self::InverseZ,
            1 => Self::Disparity,
            2 => Self::Z,
            3 => Self::NonlinearDisparity,
            4..=15 => Self::Reserved(value as u8),
            _ => {
                return Err(WireCodecError::InvalidData(
                    "invalid depth representation type",
                ));
            }
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.da_exponent", spec = media_standards::H274_V4, clause = "8.22.2.1")]
pub enum VvcDepthExponent {
    #[inspect(range = 0..=126)]
    Specified(u8),
    /// Code 127 affects only the value of this one parameter.
    #[inspect(value = 127, status = reserved)]
    Unspecified,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "depth_rep_info_element", spec = media_standards::H274_V4, syntax = "8.22.1.1", semantics = "8.22.2.1")]
pub struct VvcDepthElement {
    /// True for a negative depth or disparity.
    #[wire(domain = Flag)]
    pub da_sign_flag: bool,
    /// Biased binary exponent, with a separate rule for zero.
    #[wire(values = VvcDepthExponent)]
    pub da_exponent: VvcDepthExponent,
    /// Mantissa width in bits minus one.
    #[wire(domain = Numeric)]
    pub da_mantissa_len_minus1: u8,
    /// Exact mantissa, including leading zeros implied by its width.
    #[wire(domain = Numeric)]
    pub da_mantissa: u32,
}

/// A set flag remains visible even when a later reserved type requires
/// the decoder to ignore the rest of the payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcDepthParameter {
    Absent,
    Ignored,
    Present(VvcDepthElement),
}

impl VvcDepthParameter {
    fn read(
        b: &mut impl BitCursor,
        scope: FieldSpec,
        flag: bool,
        ignored: bool,
    ) -> WireCodecResult<Self> {
        if !flag {
            return Ok(Self::Absent);
        }
        if ignored {
            return Ok(Self::Ignored);
        }
        b.scope(scope, |b| {
            let f = VvcDepthElement::F;
            let da_sign_flag = b.bit(f.da_sign_flag)?;
            let da_exponent = match b.u8_bits(f.da_exponent, 7)? {
                127 => VvcDepthExponent::Unspecified,
                code => VvcDepthExponent::Specified(code),
            };
            let da_mantissa_len_minus1 = b.u8_bits(f.da_mantissa_len_minus1, 5)?;
            let da_mantissa = b.u32_bits(f.da_mantissa, u32::from(da_mantissa_len_minus1) + 1)?;
            Ok(Self::Present(VvcDepthElement {
                da_sign_flag,
                da_exponent,
                da_mantissa_len_minus1,
                da_mantissa,
            }))
        })
    }

    /// H.274 §8.22.2, Table 18. Binary64 represents all specified
    /// values exactly, even with a 32-bit mantissa and an implicit one.
    pub fn value(self) -> Option<f64> {
        let Self::Present(v) = self else { return None };
        let VvcDepthExponent::Specified(e) = v.da_exponent else {
            return None;
        };
        let fraction =
            f64::from(v.da_mantissa) * 2f64.powi(-1 - i32::from(v.da_mantissa_len_minus1));
        let value = if e == 0 {
            fraction * 2f64.powi(-30)
        } else {
            (1.0 + fraction) * 2f64.powi(i32::from(e) - 31)
        };
        Some(if v.da_sign_flag { -value } else { value })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "depth_representation_info", spec = media_standards::H274_V4, syntax = "8.22.1", semantics = "8.22.2")]
#[wire_transient(z_near_flag, domain = Flag, doc = "Nearest depth is signalled.")]
#[wire_transient(z_far_flag, domain = Flag, doc = "Farthest depth is signalled.")]
#[wire_transient(d_min_flag, domain = Flag, doc = "Minimum disparity is signalled.")]
#[wire_transient(d_max_flag, domain = Flag, doc = "Maximum disparity is signalled.")]
#[wire_transient(
    depth_nonlinear_representation_num_minus1,
    domain = Numeric,
    doc = "Interior point count minus one."
)]
#[wire_scope(point, doc = "One interior point of the nonlinear disparity mapping.")]
pub struct VvcDepthRepresentationInfo {
    /// Interpretation of the decoded luma values in an auxiliary depth picture.
    #[wire(values = VvcDepthRepresentationType)]
    pub depth_representation_type: VvcDepthRepresentationType,
    /// View identifier for disparities, independent of the SDI layer index.
    #[wire(domain = Identifier)]
    pub disparity_ref_view_id: Option<u16>,
    /// Nearest depth, in the same unspecified units as z_far.
    #[wire(domain = Structure)]
    pub z_near: VvcDepthParameter,
    /// Farthest depth, in the same unspecified units as z_near.
    #[wire(domain = Structure)]
    pub z_far: VvcDepthParameter,
    /// Minimum disparity in primary-picture luma sample widths.
    #[wire(domain = Structure)]
    pub d_min: VvcDepthParameter,
    /// Maximum disparity in primary-picture luma sample widths.
    #[wire(domain = Structure)]
    pub d_max: VvcDepthParameter,
    /// Transmitted deviations in order, beginning at syntax index one.
    #[wire(domain = Numeric)]
    pub depth_nonlinear_representation_model: Box<[u16]>,
}

impl VvcDepthRepresentationInfo {
    /// A deviation from the linear mapping, using the one-based syntax
    /// index for interior points. Both endpoints are inferred to be zero.
    pub fn nonlinear_deviation(&self, index: usize) -> Option<u16> {
        let model = &self.depth_nonlinear_representation_model;
        if model.is_empty() {
            return None;
        }
        if index == 0 || index == model.len() + 1 {
            return Some(0);
        }
        model.get(index - 1).copied()
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let near = b.bit(f.z_near_flag)?;
        let far = b.bit(f.z_far_flag)?;
        let min = b.bit(f.d_min_flag)?;
        let max = b.bit(f.d_max_flag)?;
        let kind = b.try_map_ue(
            f.depth_representation_type,
            VvcDepthRepresentationType::parse,
        )?;
        let ignored = matches!(kind, VvcDepthRepresentationType::Reserved(_));
        let disparity_ref_view_id = if !ignored && (min || max) {
            Some(b.try_map_ue(f.disparity_ref_view_id, |v| {
                (v <= 1023)
                    .then_some(v as u16)
                    .ok_or(WireCodecError::InvalidData(
                        "invalid disparity reference view ID",
                    ))
            })?)
        } else {
            None
        };
        let z_near = VvcDepthParameter::read(b, f.z_near, near, ignored)?;
        let z_far = VvcDepthParameter::read(b, f.z_far, far, ignored)?;
        let d_min = VvcDepthParameter::read(b, f.d_min, min, ignored)?;
        let d_max = VvcDepthParameter::read(b, f.d_max, max, ignored)?;
        let mut model = Vec::new();
        if kind == VvcDepthRepresentationType::NonlinearDisparity {
            let n = b.try_map_ue(f.depth_nonlinear_representation_num_minus1, |v| {
                (v <= 62)
                    .then_some(v as u32)
                    .ok_or(WireCodecError::InvalidData(
                        "too many nonlinear depth segments",
                    ))
            })? + 1;
            model.reserve_exact(n as usize);
            for i in 1..=n {
                model.push(b.scope_indexed(f.point, i, |b| {
                    b.try_map_ue(f.depth_nonlinear_representation_model, |v| {
                        u16::try_from(v).map_err(|_| {
                            WireCodecError::InvalidData("invalid nonlinear depth deviation")
                        })
                    })
                })?);
            }
        }
        Ok(Self {
            depth_representation_type: kind,
            disparity_ref_view_id,
            z_near,
            z_far,
            d_min,
            d_max,
            depth_nonlinear_representation_model: model.into_boxed_slice(),
        })
    }
}

// An omitted message still updates a CLVS. D.2.2 requires equal payloads
// on intersecting targets. For whole-picture queries, keep at most the
// first update reaching each new layer, separately for subpicture lists.
// A list covers a singleton layer but cannot establish whole-picture
// coverage for a layer with several subpictures.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Omitted {
    covered: [u64; 2],
    updates: Vec<(u32, VvcDepthRepresentationInfo)>,
}

impl Omitted {
    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + buffer_bytes(&self.updates)
            + self
                .updates
                .iter()
                .map(|(_, d)| size_of_val(&*d.depth_nonlinear_representation_model))
                .sum::<usize>()
    }

    pub(super) fn keep(
        &mut self,
        header: SeiPayload,
        offset: u32,
        additional: u64,
        data: &SeiData<VvcSeiPayload>,
    ) {
        let scoped = matches!(data, SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) if sn.subpicture_ids().is_some());
        let covered = &mut self.covered[usize::from(scoped)];
        // Explicit layer IDs exceed the containing layer, so bit zero
        // can represent the implicit target even in a standalone reader.
        let targets = additional | 1;
        if targets & !*covered == 0 {
            return;
        }
        let info = match data {
            SeiData::Codec(VvcSeiPayload::DepthRepresentationInfo(d)) => d,
            SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => sn
                .nested
                .depth_representation_at(header, offset)
                .expect("first depth declaration in a wrapper"),
            _ => unreachable!("depth declaration"),
        };
        *covered |= targets;
        self.updates.push((offset, info.clone()));
    }

    pub(super) fn get(&self, offset: u32) -> Option<&VvcDepthRepresentationInfo> {
        let i = self.updates.binary_search_by_key(&offset, |e| e.0).ok()?;
        Some(&self.updates[i].1)
    }
}
