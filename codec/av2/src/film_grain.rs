//! AV2 v1.0.0 film grain models (§§5.14, 5.18.10.2, 6.13, 6.17.10.2).
//! A model can be transmitted before the sequence that uses it. The frame
//! assembler checks the selected slot's layer dependencies and chroma format.

use std::num::NonZeroU8;

use wire_codec::{BitCursor, FieldSpec, InspectLabel, ScopeSpec, SyntaxValue, WireSchema};

use crate::{
    codes::byte_codes,
    errors::{Av2CodecError, Av2CodecResult},
    seq::{Av2ChromaFormat, bounded_uvlc},
};

/// MAX_FILM_GRAIN, one slot for each bit of fgm_update_flags.
pub const MAX_FILM_GRAIN: usize = u8::BITS as usize;
const MAX_POINTS: u8 = 14;
const MIN_SCALING_BITS: u32 = 5;
const MIN_COEFFICIENT_BITS: u32 = 5;

byte_codes! {
    Av2FilmGrainBlockSize, "film_grain_block_size", "av2.film_grain_block_size", "6.17.10.2", {
        0 => Block16, "16 × 16";
        1 => Block32, "32 × 32";
    }
}

/// One or more slot updates, stored densely in increasing slot order.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "film_grain_obu", spec = media_standards::AV2, syntax = "5.14", semantics = "6.13")]
pub struct Av2FilmGrainObu {
    /// Bit i selects the model in slot i.
    #[wire(domain = Bitmask)]
    fgm_update_flags: NonZeroU8,
    /// Chroma format shared by all models in this OBU.
    #[wire(values = Av2ChromaFormat)]
    pub fgm_chroma_idc: Av2ChromaFormat,
    /// Models indexed in the wire tree by slot, including sparse masks.
    #[wire(
        domain = Structure,
        rename = "film_grain_model",
        syntax = "5.18.10.2",
        semantics = "6.17.10.2"
    )]
    models: Box<[Av2FilmGrainModel]>,
}

impl Av2FilmGrainObu {
    pub fn fgm_update_flags(&self) -> u8 {
        self.fgm_update_flags.get()
    }

    /// A slot outside the update mask has no definition in this OBU.
    pub fn model(&self, slot: u8) -> Option<&Av2FilmGrainModel> {
        let bit = 1_u8.checked_shl(u32::from(slot))?;
        let mask = self.fgm_update_flags();
        if mask & bit == 0 {
            return None;
        }
        self.models.get((mask & (bit - 1)).count_ones() as usize)
    }

    pub fn models(&self) -> impl Iterator<Item = (u8, &Av2FilmGrainModel)> {
        Self::slots(self.fgm_update_flags()).zip(self.models.iter())
    }

    fn slots(mask: u8) -> impl Iterator<Item = u8> {
        (0..MAX_FILM_GRAIN as u8).filter(move |&slot| mask & (1 << slot) != 0)
    }

    pub(crate) fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        let fgm_update_flags = b.try_map_bits(f.fgm_update_flags, u8::BITS, |v| {
            NonZeroU8::new(v as u8).ok_or_else(|| Av2CodecError::invalid("fgm_update_flags", v))
        })?;
        let id = bounded_uvlc(
            b,
            f.fgm_chroma_idc,
            "fgm_chroma_idc",
            Av2ChromaFormat::Yuv422.as_u8().into(),
        )?;
        let fgm_chroma_idc = Av2ChromaFormat::try_from(id as u8)?;
        let mask = fgm_update_flags.get();
        let mut models = Vec::with_capacity(mask.count_ones() as usize);
        for slot in Self::slots(mask) {
            models.push(b.scope_indexed(f.models, u32::from(slot), |b| {
                Av2FilmGrainModel::parse(b, fgm_chroma_idc)
            })?);
        }
        Ok(Self {
            fgm_update_flags,
            fgm_chroma_idc,
            models: models.into_boxed_slice(),
        })
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        // At most eight models, each with three bounded curves and AR filters.
        size_of_val(&*self.models)
            + self
                .models
                .iter()
                .map(Av2FilmGrainModel::retained_heap_bytes)
                .sum::<usize>()
    }
}

// The three branches have independent bit widths. They use the same coding
// rules but have distinct field names on the wire.
macro_rules! grain_curve {
    ($curve:ident, $point:ident, $name:tt, $scope:tt, $value:tt, $scaling:tt) => {
        /// A piecewise linear scaling curve for a single colour plane.
        #[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
        #[wire(name = $name, spec = media_standards::AV2, syntax = "5.18.10.2", semantics = "6.17.10.2")]
        pub struct $curve {
            /// Width of each coded increment, minus one.
            #[wire(domain = Numeric)]
            pub point_value_increment_bits_minus_1: u8,
            /// Width of each scaling value, minus five.
            #[wire(domain = Numeric)]
            pub point_scaling_bits_minus_5: u8,
            /// Control points in increasing sample order.
            #[wire(rename = $scope, domain = Structure)]
            pub points: Box<[$point]>,
        }

        /// A control point after accumulation of the coded increments.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
        #[wire(name = $scope, spec = media_standards::AV2, syntax = "5.18.10.2", semantics = "6.17.10.2")]
        #[wire_computed(sample, domain = Numeric, doc = "Sample coordinate after adding the encoded increment.")]
        pub struct $point {
            /// The wire value is an increment from the preceding coordinate.
            #[wire(rename = $value, domain = Numeric)]
            pub value: u8,
            /// Scaling value at this coordinate.
            #[wire(rename = $scaling, domain = Numeric)]
            pub scaling: u8,
        }

        impl $curve {
            fn parse<B: BitCursor>(b: &mut B, count: u8) -> Av2CodecResult<Self> {
                let f = Self::F;
                let point_value_increment_bits_minus_1 = b.u8_bits(f.point_value_increment_bits_minus_1, 3)?;
                let point_scaling_bits_minus_5 = b.u8_bits(f.point_scaling_bits_minus_5, 2)?;
                let incr_bits = u32::from(point_value_increment_bits_minus_1) + 1;
                let scale_bits = u32::from(point_scaling_bits_minus_5) + MIN_SCALING_BITS;
                let mut points = Vec::with_capacity(usize::from(count));
                let mut previous = None;
                for i in 0..u32::from(count) {
                    let point = b.scope_indexed(f.points, i, |b| -> Av2CodecResult<_> {
                        let p = $point::F;
                        let value = coordinate(b, p.value, incr_bits, previous)?;
                        b.computed(p.sample, || (SyntaxValue::UInt(value.into()), None));
                        Ok($point { value, scaling: b.u8_bits(p.scaling, scale_bits)? })
                    })?;
                    previous = Some(point.value);
                    points.push(point);
                }
                Ok(Self {
                    point_value_increment_bits_minus_1, point_scaling_bits_minus_5,
                    points: points.into_boxed_slice(),
                })
            }
        }
    };
}

grain_curve!(
    Av2YCurve,
    Av2YPoint,
    "y_curve",
    "point_y",
    "point_y_value",
    "point_y_scaling"
);
grain_curve!(
    Av2CbCurve,
    Av2CbPoint,
    "cb_curve",
    "point_cb",
    "point_cb_value",
    "point_cb_scaling"
);
grain_curve!(
    Av2CrCurve,
    Av2CrPoint,
    "cr_curve",
    "point_cr",
    "point_cr_value",
    "point_cr_scaling"
);

fn coordinate<B: BitCursor>(
    b: &mut B,
    field: FieldSpec,
    bits: u32,
    previous: Option<u8>,
) -> Av2CodecResult<u8> {
    b.try_map_bits(field, bits, |delta| {
        let sample = u64::from(previous.unwrap_or(0)) + delta;
        if previous.is_some() && delta == 0 {
            return Err(Av2CodecError::invalid(field.descriptor().name, sample));
        }
        u8::try_from(sample).map_err(|_| Av2CodecError::invalid(field.descriptor().name, sample))
    })
}

fn count<B: BitCursor>(b: &mut B, field: FieldSpec, required: Option<bool>) -> Av2CodecResult<u8> {
    b.try_map_bits(field, 4, |v| {
        if v > u64::from(MAX_POINTS) || required.is_some_and(|present| present != (v != 0)) {
            return Err(Av2CodecError::invalid(field.descriptor().name, v));
        }
        Ok(v as u8)
    })
}

/// Scaling functions, auto-regressive filters and synthesis parameters for
/// one slot. The per-picture random seed belongs to the frame header.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "film_grain_model", spec = media_standards::AV2, syntax = "5.18.10.2", semantics = "6.17.10.2")]
#[wire_transient(num_y_points, domain = Numeric, doc = "Number of luma curve points.")]
#[wire_transient(num_cb_points, domain = Numeric, doc = "Number of Cb curve points.")]
#[wire_transient(num_cr_points, domain = Numeric, doc = "Number of Cr curve points.")]
#[wire_scope(y_coefficient, doc = "One luma auto-regressive filter tap.")]
#[wire_scope(cb_coefficient, doc = "One Cb auto-regressive filter tap.")]
#[wire_scope(cr_coefficient, doc = "One Cr auto-regressive filter tap.")]
#[wire_computed(
    coefficient,
    domain = Numeric,
    doc = "Signed filter tap after subtraction of the coding bias."
)]
pub struct Av2FilmGrainModel {
    /// Chroma scaling uses the luma curve.
    #[wire(domain = Flag)]
    pub chroma_scaling_from_luma: bool,
    /// Luma scaling function when signalled.
    #[wire(domain = Structure)]
    pub y_curve: Option<Av2YCurve>,
    /// Independent Cb scaling function when signalled.
    #[wire(domain = Structure)]
    pub cb_curve: Option<Av2CbCurve>,
    /// Independent Cr scaling function when signalled.
    #[wire(domain = Structure)]
    pub cr_curve: Option<Av2CrCurve>,
    /// Shift applied to the product of grain and scaling function, minus eight.
    #[wire(domain = Numeric)]
    pub grain_scaling_minus_8: u8,
    /// Auto-regressive neighbourhood radius.
    #[wire(domain = Numeric)]
    pub ar_coeff_lag: u8,
    /// Coded width of luma taps, minus five, even for an empty neighbourhood.
    #[wire(domain = Numeric)]
    pub bits_per_ar_coeff_y_minus_5: Option<u8>,
    /// Signed luma auto-regressive coefficients.
    #[wire(domain = Numeric)]
    pub ar_coeffs_y: Box<[i8]>,
    /// Coded width of Cb taps, minus five.
    #[wire(domain = Numeric)]
    pub bits_per_ar_coeff_cb_minus_5: Option<u8>,
    /// Signed Cb auto-regressive coefficients.
    #[wire(domain = Numeric)]
    pub ar_coeffs_cb: Box<[i8]>,
    /// Coded width of Cr taps, minus five.
    #[wire(domain = Numeric)]
    pub bits_per_ar_coeff_cr_minus_5: Option<u8>,
    /// Signed Cr auto-regressive coefficients.
    #[wire(domain = Numeric)]
    pub ar_coeffs_cr: Box<[i8]>,
    /// Shift of the auto-regressive coefficients, minus six.
    #[wire(domain = Numeric)]
    pub ar_coeff_shift_minus_6: u8,
    /// Downshift of Gaussian noise before template generation.
    #[wire(domain = Numeric)]
    pub grain_scale_shift: u8,
    /// Multiplier for Cb samples.
    #[wire(domain = Numeric)]
    pub cb_mult: Option<u8>,
    /// Multiplier for luma in the Cb index.
    #[wire(domain = Numeric)]
    pub cb_luma_mult: Option<u8>,
    /// Offset for the Cb index.
    #[wire(domain = Numeric)]
    pub cb_offset: Option<u16>,
    /// Multiplier for Cr samples.
    #[wire(domain = Numeric)]
    pub cr_mult: Option<u8>,
    /// Multiplier for luma in the Cr index.
    #[wire(domain = Numeric)]
    pub cr_luma_mult: Option<u8>,
    /// Offset for the Cr index.
    #[wire(domain = Numeric)]
    pub cr_offset: Option<u16>,
    /// Apply overlap between adjacent grain blocks.
    #[wire(domain = Flag)]
    pub overlap_flag: bool,
    /// Clip to studio range after grain synthesis.
    #[wire(domain = Flag)]
    pub clip_to_restricted_range: bool,
    /// Use the luma clipping limits for chroma as well.
    #[wire(domain = Flag)]
    pub fg_mc_identity: bool,
    /// Grain block dimensions before overlap.
    #[wire(values = Av2FilmGrainBlockSize)]
    pub film_grain_block_size: Av2FilmGrainBlockSize,
}

impl Av2FilmGrainModel {
    fn parse<B: BitCursor>(b: &mut B, chroma: Av2ChromaFormat) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mono = chroma == Av2ChromaFormat::Monochrome;
        let chroma_scaling_from_luma = !mono && b.bit(f.chroma_scaling_from_luma)?;
        let y = count(b, f.num_y_points, None)?;
        let y_curve = (y != 0)
            .then(|| b.scope(f.y_curve, |b| Av2YCurve::parse(b, y)))
            .transpose()?;
        let (cb_curve, cr_curve) = if mono || chroma_scaling_from_luma {
            (None, None)
        } else {
            let cb = count(b, f.num_cb_points, None)?;
            let cb_curve = (cb != 0)
                .then(|| b.scope(f.cb_curve, |b| Av2CbCurve::parse(b, cb)))
                .transpose()?;
            let required = (chroma == Av2ChromaFormat::Yuv420).then_some(cb != 0);
            let cr = count(b, f.num_cr_points, required)?;
            let cr_curve = (cr != 0)
                .then(|| b.scope(f.cr_curve, |b| Av2CrCurve::parse(b, cr)))
                .transpose()?;
            (cb_curve, cr_curve)
        };
        let grain_scaling_minus_8 = b.u8_bits(f.grain_scaling_minus_8, 2)?;
        let ar_coeff_lag = b.u8_bits(f.ar_coeff_lag, 2)?;
        let lag = u32::from(ar_coeff_lag);
        let luma_taps = 2 * lag * (lag + 1);
        let chroma_taps = luma_taps + u32::from(y_curve.is_some());
        let (bits_per_ar_coeff_y_minus_5, ar_coeffs_y) = coefficients(
            b,
            f.bits_per_ar_coeff_y_minus_5,
            f.y_coefficient,
            f.ar_coeffs_y,
            y_curve.is_some().then_some(luma_taps),
        )?;
        let (bits_per_ar_coeff_cb_minus_5, ar_coeffs_cb) = coefficients(
            b,
            f.bits_per_ar_coeff_cb_minus_5,
            f.cb_coefficient,
            f.ar_coeffs_cb,
            (chroma_scaling_from_luma || cb_curve.is_some()).then_some(chroma_taps),
        )?;
        let (bits_per_ar_coeff_cr_minus_5, ar_coeffs_cr) = coefficients(
            b,
            f.bits_per_ar_coeff_cr_minus_5,
            f.cr_coefficient,
            f.ar_coeffs_cr,
            (chroma_scaling_from_luma || cr_curve.is_some()).then_some(chroma_taps),
        )?;
        let ar_coeff_shift_minus_6 = b.u8_bits(f.ar_coeff_shift_minus_6, 2)?;
        let grain_scale_shift = b.u8_bits(f.grain_scale_shift, 2)?;
        let cb = cb_curve.is_some();
        let cr = cr_curve.is_some();
        let cb_mult = cb.then(|| b.u8_bits(f.cb_mult, 8)).transpose()?;
        let cb_luma_mult = cb.then(|| b.u8_bits(f.cb_luma_mult, 8)).transpose()?;
        let cb_offset = cb.then(|| b.u16_bits(f.cb_offset, 9)).transpose()?;
        let cr_mult = cr.then(|| b.u8_bits(f.cr_mult, 8)).transpose()?;
        let cr_luma_mult = cr.then(|| b.u8_bits(f.cr_luma_mult, 8)).transpose()?;
        let cr_offset = cr.then(|| b.u16_bits(f.cr_offset, 9)).transpose()?;
        let overlap_flag = b.bit(f.overlap_flag)?;
        let clip_to_restricted_range = b.bit(f.clip_to_restricted_range)?;
        let fg_mc_identity = clip_to_restricted_range && b.bit(f.fg_mc_identity)?;
        let film_grain_block_size = b.try_map_bit(f.film_grain_block_size, |v| {
            Av2FilmGrainBlockSize::try_from(u8::from(v))
        })?;
        Ok(Self {
            chroma_scaling_from_luma,
            y_curve,
            cb_curve,
            cr_curve,
            grain_scaling_minus_8,
            ar_coeff_lag,
            bits_per_ar_coeff_y_minus_5,
            ar_coeffs_y,
            bits_per_ar_coeff_cb_minus_5,
            ar_coeffs_cb,
            bits_per_ar_coeff_cr_minus_5,
            ar_coeffs_cr,
            ar_coeff_shift_minus_6,
            grain_scale_shift,
            cb_mult,
            cb_luma_mult,
            cb_offset,
            cr_mult,
            cr_luma_mult,
            cr_offset,
            overlap_flag,
            clip_to_restricted_range,
            fg_mc_identity,
            film_grain_block_size,
        })
    }

    fn retained_heap_bytes(&self) -> usize {
        self.y_curve.as_ref().map_or(0, |c| size_of_val(&*c.points))
            + self
                .cb_curve
                .as_ref()
                .map_or(0, |c| size_of_val(&*c.points))
            + self
                .cr_curve
                .as_ref()
                .map_or(0, |c| size_of_val(&*c.points))
            + self.ar_coeffs_y.len()
            + self.ar_coeffs_cb.len()
            + self.ar_coeffs_cr.len()
    }
}

fn coefficients<B: BitCursor>(
    b: &mut B,
    width: FieldSpec,
    scope: ScopeSpec,
    coefficient: FieldSpec,
    taps: Option<u32>,
) -> Av2CodecResult<(Option<u8>, Box<[i8]>)> {
    let Some(taps) = taps else {
        return Ok((None, Box::default()));
    };
    let minus_5 = b.u8_bits(width, 2)?;
    let bits = u32::from(minus_5) + MIN_COEFFICIENT_BITS;
    let bias = 1_i16 << (bits - 1);
    let mut values = Vec::with_capacity(taps as usize);
    for index in 0..taps {
        values.push(b.scope_indexed(scope, index, |b| -> Av2CodecResult<i8> {
            let raw = b.u8_bits(coefficient, bits)?;
            let value = (i16::from(raw) - bias) as i8;
            b.computed(Av2FilmGrainModel::F.coefficient, || {
                (SyntaxValue::Int(value.into()), None)
            });
            Ok(value)
        })?);
    }
    Ok((Some(minus_5), values.into_boxed_slice()))
}
