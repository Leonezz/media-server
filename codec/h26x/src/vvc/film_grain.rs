//! H.274 §8.5. Synthesis is optional. The syntax describes the grain
//! independently of the decoded picture's chroma format and dimensions.
use wire_codec::{
    BitCursor, FieldSpec, InspectLabel, WireCodecError, WireCodecResult, WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficientsV4, CicpTransferCharacteristics},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.fg_model_id", spec = media_standards::H274_V4, clause = "Table 5")]
pub enum VvcFilmGrainModel {
    #[inspect(value = 0)]
    FrequencyFiltering,
    #[inspect(value = 1)]
    AutoRegression,
    #[inspect(range = 2..=3, status = reserved)]
    Reserved(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "h274.fg_blending_mode_id", spec = media_standards::H274_V4, clause = "Table 6")]
pub enum VvcFilmGrainBlending {
    #[inspect(value = 0)]
    Additive,
    #[inspect(value = 1)]
    Multiplicative,
    #[inspect(range = 2..=3, status = reserved)]
    Reserved(u8),
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "film_grain_characteristics", spec = media_standards::H274_V4, syntax = "8.5.1", semantics = "8.5.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.2", role = semantics))]
#[wire_transient(
    fg_characteristics_cancel_flag,
    domain = Flag,
    doc = "Cancel the preceding film grain model for this layer."
)]
#[wire_transient(
    fg_separate_colour_description_present_flag,
    domain = Flag,
    doc = "A separate colour description follows."
)]
#[wire_scope(presence, doc = "Model presence for Y, Cb or Cr.")]
#[wire_transient(
    fg_comp_model_present_flag,
    domain = Flag,
    doc = "Intensity intervals are present for this component."
)]
pub struct VvcFilmGrainCharacteristics {
    /// Original model code, including ignored values.
    #[wire(values = VvcFilmGrainModel)]
    pub fg_model_id: VvcFilmGrainModel,
    /// Absent when the input picture and VUI or external signalling supply this information.
    #[wire(domain = Structure)]
    pub colour: Option<VvcFilmGrainColour>,
    /// Original blending code, including ignored values.
    #[wire(values = VvcFilmGrainBlending)]
    pub fg_blending_mode_id: VvcFilmGrainBlending,
    /// Base-two logarithm of the model scale factor.
    #[wire(domain = Numeric)]
    pub fg_log2_scale_factor: u8,
    /// Luma, Cb and Cr. All three presence flags precede the first model.
    #[wire(domain = Structure, rename = "component")]
    pub components: [Option<VvcFilmGrainComponent>; 3],
    /// Applies past the current picture in output order.
    #[wire(domain = Flag)]
    pub fg_characteristics_persistence_flag: bool,
    /// Distinguishes no extension from an explicit zero presence flag.
    #[wire(domain = Structure)]
    pub extension: Option<VvcFilmGrainExtension>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "film_grain_colour", spec = media_standards::H274_V4, syntax = "8.5.1", semantics = "8.5.2")]
pub struct VvcFilmGrainColour {
    /// Model luma bit depth minus eight.
    #[wire(domain = Numeric)]
    pub fg_bit_depth_luma_minus8: u8,
    /// Model chroma bit depth minus eight.
    #[wire(domain = Numeric)]
    pub fg_bit_depth_chroma_minus8: u8,
    /// Full-range signal.
    #[wire(domain = Flag)]
    pub fg_full_range_flag: bool,
    /// Primaries of the grain model.
    #[wire(
        values = wire_codec::cicp::CicpColorPrimariesV4,
        reference(spec = media_standards::H273_V4, clause = "Table 2", role = value_table),
    )]
    pub fg_colour_primaries: CicpColorPrimaries,
    /// Transfer function of the grain model.
    #[wire(
        values = wire_codec::cicp::CicpTransferCharacteristicsV4,
        reference(spec = media_standards::H273_V4, clause = "Table 3", role = value_table),
    )]
    pub fg_transfer_characteristics: CicpTransferCharacteristics,
    /// Matrix of the grain model, independent of decoded chroma subsampling.
    #[wire(
        values = wire_codec::cicp::CicpMatrixCoefficientsV4,
        reference(spec = media_standards::H273_V4, clause = "Table 4", role = value_table),
    )]
    pub fg_matrix_coeffs: CicpMatrixCoefficientsV4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "film_grain_extension", spec = media_standards::H274_V4, syntax = "8.5.1", semantics = "8.5.2")]
#[wire_transient(fg_spatial_resolution_present_flag, domain = Flag, doc = "Model dimensions follow.")]
pub struct VvcFilmGrainExtension {
    /// No dimensions means that the model uses the input picture size.
    #[wire(domain = Structure)]
    pub resolution: Option<VvcFilmGrainSize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "film_grain_size", spec = media_standards::H274_V4, syntax = "8.5.1", semantics = "8.5.2")]
pub struct VvcFilmGrainSize {
    /// Original model width in luma samples, including reserved zero.
    #[wire(domain = Numeric)]
    pub fg_pic_width_in_luma_samples: u32,
    /// Original model height in luma samples, including reserved zero.
    #[wire(domain = Numeric)]
    pub fg_pic_height_in_luma_samples: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "film_grain_component", spec = media_standards::H274_V4, syntax = "8.5.1", semantics = "8.5.2")]
#[wire_transient(
    fg_num_intensity_intervals_minus1,
    domain = Numeric,
    doc = "Number of intervals minus one."
)]
pub struct VvcFilmGrainComponent {
    /// Number of signalled coefficients per fixed-size row minus one.
    #[wire(domain = Numeric)]
    pub fg_num_model_values_minus1: u8,
    /// One to 256 intervals in original order. Intervals may overlap.
    #[wire(domain = Structure, rename = "interval")]
    pub intervals: Box<[VvcFilmGrainInterval]>,
}

const COEFFICIENTS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "film_grain_interval", spec = media_standards::H274_V4, syntax = "8.5.1", semantics = "8.5.2")]
#[wire_scope(value, doc = "Model coefficient in syntax order.")]
pub struct VvcFilmGrainInterval {
    /// First included intensity.
    #[wire(domain = Numeric)]
    pub fg_intensity_interval_lower_bound: u8,
    /// Last included intensity.
    #[wire(domain = Numeric)]
    pub fg_intensity_interval_upper_bound: u8,
    /// Inline storage for at most six values. Use the component's model_values
    /// to retrieve exactly the signalled prefix without inferred coefficients.
    #[wire(domain = Numeric)]
    fg_comp_model_value: [i32; COEFFICIENTS],
}

impl VvcFilmGrainColour {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let y = b.u8_bits(f.fg_bit_depth_luma_minus8, 3)?;
        let c = b.u8_bits(f.fg_bit_depth_chroma_minus8, 3)?;
        let fg_full_range_flag = b.bit(f.fg_full_range_flag)?;
        let fg_colour_primaries = b.try_map_bits(f.fg_colour_primaries, 8, |v| {
            CicpColorPrimaries::from_u8_opt(v as u8).ok_or(WireCodecError::InvalidData(
                "forbidden grain colour primaries",
            ))
        })?;
        let fg_transfer_characteristics =
            b.try_map_bits(f.fg_transfer_characteristics, 8, |v| {
                CicpTransferCharacteristics::from_u8_opt(v as u8).ok_or(
                    WireCodecError::InvalidData("forbidden grain transfer characteristics"),
                )
            })?;
        let fg_matrix_coeffs = b.try_map_bits(f.fg_matrix_coeffs, 8, |v| {
            use CicpMatrixCoefficientsV4::{Identity, YCgCo, YCgCoRe, YCgCoRo};
            match CicpMatrixCoefficientsV4::from_u8_opt(v as u8) {
                Some(Identity | YCgCoRe | YCgCoRo) if y != c => Err(WireCodecError::InvalidData(
                    "grain matrix requires equal bit depths",
                )),
                Some(YCgCo) if c != y && c != y + 1 => Err(WireCodecError::InvalidData(
                    "invalid YCgCo grain bit depths",
                )),
                Some(code) => Ok(code),
                None => Err(WireCodecError::InvalidData(
                    "forbidden grain matrix coefficients",
                )),
            }
        })?;
        Ok(Self {
            fg_bit_depth_luma_minus8: y,
            fg_bit_depth_chroma_minus8: c,
            fg_full_range_flag,
            fg_colour_primaries,
            fg_transfer_characteristics,
            fg_matrix_coeffs,
        })
    }
}

impl VvcFilmGrainExtension {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        fn dimension(b: &mut impl BitCursor, f: FieldSpec) -> WireCodecResult<u32> {
            b.try_map_ue(f, |n| {
                (n <= 65_536)
                    .then_some(n as u32)
                    .ok_or(WireCodecError::InvalidData(
                        "film grain dimension exceeds 65536",
                    ))
            })
        }
        let f = Self::F;
        let resolution = if b.bit(f.fg_spatial_resolution_present_flag)? {
            let s = VvcFilmGrainSize::F;
            Some(b.scope(f.resolution, |b| -> WireCodecResult<_> {
                Ok(VvcFilmGrainSize {
                    fg_pic_width_in_luma_samples: dimension(b, s.fg_pic_width_in_luma_samples)?,
                    fg_pic_height_in_luma_samples: dimension(b, s.fg_pic_height_in_luma_samples)?,
                })
            })?)
        } else {
            None
        };
        Ok(Self { resolution })
    }
}

/// H.274 §8.5.2 facts needed even when the model tables are omitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcFilmGrainSignal {
    Cancelled,
    /// A reserved model, blending mode or dimension cannot replace an earlier model.
    Ignored,
    Model {
        persistent: bool,
        /// None for a separate colour description. Otherwise the minimum
        /// input depths for Y, Cb and Cr, with None for unmodelled components.
        input_depths: Option<[Option<u8>; 3]>,
    },
}

impl VvcFilmGrainCharacteristics {
    /// H.274 §8.5.2 requires decoders to ignore the entire declaration
    /// on a reserved model, blending mode or dimension.
    pub fn ignored(&self) -> bool {
        matches!(self.fg_model_id, VvcFilmGrainModel::Reserved(_))
            || matches!(self.fg_blending_mode_id, VvcFilmGrainBlending::Reserved(_))
            || self.extension.and_then(|e| e.resolution).is_some_and(|s| {
                s.fg_pic_width_in_luma_samples == 0 || s.fg_pic_height_in_luma_samples == 0
            })
    }

    pub(super) fn signal(&self) -> VvcFilmGrainSignal {
        if self.ignored() {
            return VvcFilmGrainSignal::Ignored;
        }
        let input_depths = self.colour.is_none().then(|| {
            let signed = self.fg_model_id == VvcFilmGrainModel::AutoRegression;
            self.components.each_ref().map(|component| {
                let c = component.as_ref()?;
                // Signed n-bit values range from -2^(n-1) to 2^(n-1)-1.
                // Complementing negative values also handles the exact
                // negative endpoint. Unused slots are zero.
                let peak = c
                    .intervals
                    .iter()
                    .flat_map(|row| row.fg_comp_model_value)
                    .map(|v| if v < 0 { !v } else { v })
                    .max()
                    .unwrap_or_default();
                let bits = i32::BITS - peak.leading_zeros() + u32::from(signed);
                Some(bits.max(8) as u8)
            })
        });
        VvcFilmGrainSignal::Model {
            persistent: self.fg_characteristics_persistence_flag,
            input_depths,
        }
    }

    /// All six model coefficients, with §8.5.2 defaults only for absent fields.
    pub fn effective_model_values(
        &self,
        component: usize,
        interval: usize,
    ) -> Option<[i32; COEFFICIENTS]> {
        if self.ignored() {
            return None;
        }
        let values = self
            .components
            .get(component)?
            .as_ref()?
            .model_values(interval)?;
        let mut effective = [0; COEFFICIENTS];
        if self.fg_model_id == VvcFilmGrainModel::FrequencyFiltering {
            let horizontal = values.get(1).copied().unwrap_or(8);
            effective[1] = horizontal;
            effective[2] = horizontal;
        } else {
            effective[4] = 1;
        }
        effective[..values.len()].copy_from_slice(values);
        Some(effective)
    }

    pub(super) fn detail_bytes(&self) -> usize {
        self.components
            .iter()
            .flatten()
            .map(|c| size_of_val(&*c.intervals))
            .sum()
    }

    /// A D.9 prefix contains only syntax elements. A D.2.1 payload may
    /// also contain a trailing one bit, which must not become a presence flag.
    pub(super) fn decode<B: BitCursor>(
        b: &mut B,
        has_extension: impl FnOnce(&B) -> bool,
    ) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.fg_characteristics_cancel_flag)? {
            return Ok(None);
        }
        let fg_model_id = match b.u8_bits(f.fg_model_id, 2)? {
            0 => VvcFilmGrainModel::FrequencyFiltering,
            1 => VvcFilmGrainModel::AutoRegression,
            n => VvcFilmGrainModel::Reserved(n),
        };
        let colour = b
            .bit(f.fg_separate_colour_description_present_flag)?
            .then(|| b.scope(f.colour, VvcFilmGrainColour::decode))
            .transpose()?;
        let fg_blending_mode_id = match b.u8_bits(f.fg_blending_mode_id, 2)? {
            0 => VvcFilmGrainBlending::Additive,
            1 => VvcFilmGrainBlending::Multiplicative,
            n => VvcFilmGrainBlending::Reserved(n),
        };
        let fg_log2_scale_factor = b.u8_bits(f.fg_log2_scale_factor, 4)?;
        let mut present = [false; 3];
        for (i, flag) in present.iter_mut().enumerate() {
            *flag = b.scope_indexed(f.presence, i as u32, |b| {
                b.bit(f.fg_comp_model_present_flag)
            })?;
        }
        let mut components = [None, None, None];
        for (i, slot) in components.iter_mut().enumerate() {
            if present[i] {
                // H.266 §7.4.3.4 permits up to 16 bits. The active SPS
                // supplies the actual depth for an inherited colour domain.
                let depth = colour.map_or(16, |v| {
                    8 + if i == 0 {
                        v.fg_bit_depth_luma_minus8
                    } else {
                        v.fg_bit_depth_chroma_minus8
                    }
                });
                *slot = Some(b.scope_indexed(f.components, i as u32, |b| {
                    VvcFilmGrainComponent::decode(b, fg_model_id, depth)
                })?);
            }
        }
        let fg_characteristics_persistence_flag = b.bit(f.fg_characteristics_persistence_flag)?;
        let extension = has_extension(b)
            .then(|| b.scope(f.extension, VvcFilmGrainExtension::decode))
            .transpose()?;
        Ok(Some(Self {
            fg_model_id,
            colour,
            fg_blending_mode_id,
            fg_log2_scale_factor,
            components,
            fg_characteristics_persistence_flag,
            extension,
        }))
    }
}

impl VvcFilmGrainComponent {
    /// Raw se(v) coefficients, excluding any inferred values.
    pub fn model_values(&self, interval: usize) -> Option<&[i32]> {
        self.intervals
            .get(interval)?
            .fg_comp_model_value
            .get(..=usize::from(self.fg_num_model_values_minus1))
    }

    fn decode(
        b: &mut impl BitCursor,
        model: VvcFilmGrainModel,
        depth: u8,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let count = usize::from(b.u8_bits(f.fg_num_intensity_intervals_minus1, 8)?) + 1;
        let last = b.try_map_bits(f.fg_num_model_values_minus1, 3, |n| {
            (n < COEFFICIENTS as u64)
                .then_some(n as u8)
                .ok_or(WireCodecError::InvalidData(
                    "more than six film grain coefficients",
                ))
        })?;
        // Two u(8) bounds followed by at least one bit per se(v).
        let minimum = 16 + usize::from(last) + 1;
        let mut intervals = Vec::with_capacity(b.available_bits_up_to(count * minimum) / minimum);
        for i in 0..count {
            intervals.push(b.scope_indexed(f.intervals, i as u32, |b| {
                VvcFilmGrainInterval::decode(b, model, depth, last)
            })?);
        }
        Ok(Self {
            fg_num_model_values_minus1: last,
            intervals: intervals.into_boxed_slice(),
        })
    }
}

impl VvcFilmGrainInterval {
    fn decode(
        b: &mut impl BitCursor,
        model: VvcFilmGrainModel,
        depth: u8,
        last: u8,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let fg_intensity_interval_lower_bound =
            b.u8_bits(f.fg_intensity_interval_lower_bound, 8)?;
        let fg_intensity_interval_upper_bound =
            b.u8_bits(f.fg_intensity_interval_upper_bound, 8)?;
        let mut row = [0; COEFFICIENTS];
        for j in 0..=usize::from(last) {
            row[j] = b.scope_indexed(f.value, j as u32, |b| {
                b.try_map_se(f.fg_comp_model_value, |v| {
                    let valid = match model {
                        VvcFilmGrainModel::FrequencyFiltering => {
                            let max = match j {
                                1 | 2 => 15,
                                3 | 4 => i64::from(row[j - 2]),
                                _ => (1i64 << depth) - 1,
                            };
                            (0..=max).contains(&v)
                        }
                        VvcFilmGrainModel::AutoRegression => {
                            let half = 1i64 << (depth - 1);
                            (-half..half).contains(&v)
                        }
                        VvcFilmGrainModel::Reserved(_) => true,
                    };
                    i32::try_from(v)
                        .ok()
                        .filter(|_| valid)
                        .ok_or(WireCodecError::InvalidData(
                            "film grain coefficient outside model range",
                        ))
                })
            })?;
        }
        Ok(Self {
            fg_intensity_interval_lower_bound,
            fg_intensity_interval_upper_bound,
            fg_comp_model_value: row,
        })
    }
}
