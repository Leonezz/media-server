//! Film-grain metadata (§5.9.30). An inherited model keeps the new seed.

use wire_codec::{BitCursor, FieldSpec, ScopeSpec, WireSchema};

use super::{FilmGrain, HeaderContext, invalid, references::ReferenceMap};
use crate::{errors::Av1CodecResult, frame::Av1FrameType};

#[derive(WireSchema)]
#[wire(name = "film_grain_params", spec = media_standards::AV1, syntax = "5.9.30")]
#[wire_transient(
    apply_grain,
    domain = Flag,
    doc = "Enables film grain synthesis for this frame. When zero, all remaining film grain parameters are omitted."
)]
#[wire_transient(
    grain_seed,
    domain = Numeric,
    doc = "16-bit initial PRNG seed for film grain synthesis, replacing any inherited seed when update_grain is zero."
)]
#[wire_transient(
    update_grain,
    domain = Flag,
    doc = "Signals full film grain parameters on inter frames. A clear bit reuses the model from film_grain_params_ref_idx with the new seed."
)]
#[wire_transient(
    film_grain_params_ref_idx,
    domain = Numeric,
    doc = "Active reference slot supplying the film grain model when update_grain is zero."
)]
#[wire_transient(
    num_y_points,
    domain = Numeric,
    doc = "Number of luma intensity-to-scaling control points (0..=14). Zero disables luma grain synthesis."
)]
#[wire_scope(
    y_point,
    doc = "Luma scaling curve control point indexed from 0 to num_y_points - 1."
)]
#[wire_transient(
    point_y_value,
    domain = Numeric,
    doc = "Luma intensity coordinate of a scaling point. Coordinates strictly increase along the curve."
)]
#[wire_transient(
    point_y_scaling,
    domain = Numeric,
    doc = "8-bit luma grain scaling factor at the corresponding point_y_value."
)]
#[wire_transient(
    chroma_scaling_from_luma,
    domain = Flag,
    doc = "Reuses the luma scaling curve for chroma on non-monochrome streams, omitting separate Cb/Cr scaling curves and affine chroma scaling."
)]
#[wire_transient(
    num_cb_points,
    domain = Numeric,
    doc = "Number of Cb scaling curve control points (0..=10) when chroma curves are signaled independently."
)]
#[wire_scope(
    cb_point,
    doc = "Cb scaling curve control point indexed from 0 to num_cb_points - 1."
)]
#[wire_transient(
    point_cb_value,
    domain = Numeric,
    doc = "Cb intensity coordinate of a scaling point. Coordinates strictly increase along the curve."
)]
#[wire_transient(
    point_cb_scaling,
    domain = Numeric,
    doc = "8-bit Cb grain scaling factor at the corresponding point_cb_value."
)]
#[wire_transient(
    num_cr_points,
    domain = Numeric,
    doc = "Number of Cr scaling points from 0 to 10. In 4:2:0, the Cb and Cr point counts must both be zero or both be nonzero."
)]
#[wire_scope(
    cr_point,
    doc = "Cr scaling curve control point indexed from 0 to num_cr_points - 1."
)]
#[wire_transient(
    point_cr_value,
    domain = Numeric,
    doc = "Cr intensity coordinate of a scaling point. Coordinates strictly increase along the curve."
)]
#[wire_transient(
    point_cr_scaling,
    domain = Numeric,
    doc = "8-bit Cr grain scaling factor at the corresponding point_cr_value."
)]
#[wire_transient(
    grain_scaling_minus_8,
    domain = Numeric,
    doc = "Raw 2-bit value biased by -8 giving the right-shift (8..=11) applied when scaling synthesized grain."
)]
#[wire_transient(
    ar_coeff_lag,
    domain = Numeric,
    doc = "2-bit autoregressive neighborhood lag (0..=3) setting the per-plane coefficient count to 2 * lag * (lag + 1)."
)]
#[wire_scope(
    y_coeff,
    doc = "Luma autoregressive coefficient entry indexed across the causal neighborhood when num_y_points is non-zero."
)]
#[wire_scope(
    cb_coeff,
    doc = "Cb autoregressive coefficient entry indexed over the causal neighborhood plus an optional luma cross-tap when Cb grain is active."
)]
#[wire_scope(
    cr_coeff,
    doc = "Cr autoregressive coefficient entry indexed over the causal neighborhood plus an optional luma cross-tap when Cr grain is active."
)]
#[wire_transient(
    ar_coeffs_y_plus_128,
    domain = Numeric,
    doc = "8-bit unsigned luma autoregressive coefficient biased by +128 (decoded signed range -128..=127)."
)]
#[wire_transient(
    ar_coeffs_cb_plus_128,
    domain = Numeric,
    doc = "8-bit unsigned Cb autoregressive coefficient biased by +128 (decoded signed range -128..=127)."
)]
#[wire_transient(
    ar_coeffs_cr_plus_128,
    domain = Numeric,
    doc = "8-bit unsigned Cr autoregressive coefficient biased by +128 (decoded signed range -128..=127)."
)]
#[wire_transient(
    ar_coeff_shift_minus_6,
    domain = Numeric,
    doc = "Raw 2-bit value biased by -6 giving the right-shift (6..=9) applied to the autoregressive filter sum."
)]
#[wire_transient(
    grain_scale_shift,
    domain = Numeric,
    doc = "2-bit additional right-shift (0..=3) scaling down the initial Gaussian grain template amplitude."
)]
#[wire_transient(
    cb_mult,
    domain = Numeric,
    doc = "8-bit Cb sample multiplier (applied with -128 bias) for deriving the Cb scaling table input when num_cb_points is non-zero."
)]
#[wire_transient(
    cb_luma_mult,
    domain = Numeric,
    doc = "8-bit luma average multiplier (applied with -128 bias) for deriving the Cb scaling table input when num_cb_points is non-zero."
)]
#[wire_transient(
    cb_offset,
    domain = Numeric,
    doc = "9-bit offset (applied with -256 bias) added to the Cb scaling table input when num_cb_points is non-zero."
)]
#[wire_transient(
    cr_mult,
    domain = Numeric,
    doc = "8-bit Cr sample multiplier (applied with -128 bias) for deriving the Cr scaling table input when num_cr_points is non-zero."
)]
#[wire_transient(
    cr_luma_mult,
    domain = Numeric,
    doc = "8-bit luma average multiplier (applied with -128 bias) for deriving the Cr scaling table input when num_cr_points is non-zero."
)]
#[wire_transient(
    cr_offset,
    domain = Numeric,
    doc = "9-bit offset (applied with -256 bias) added to the Cr scaling table input when num_cr_points is non-zero."
)]
#[wire_transient(
    overlap_flag,
    domain = Flag,
    doc = "Enables overlap blending along horizontal and vertical borders of synthesized grain blocks."
)]
#[wire_transient(
    clip_to_restricted_range,
    domain = Flag,
    doc = "Clips samples after film grain synthesis to the restricted video range when set."
)]
struct Grain;

fn points<C: BitCursor>(
    b: &mut C,
    count: FieldSpec,
    max: u8,
    scope: ScopeSpec,
    value: FieldSpec,
    scaling: FieldSpec,
) -> Av1CodecResult<Vec<(u8, u8)>> {
    let n = b.try_map_bits(count, 4, |v| {
        (v <= u64::from(max))
            .then_some(v as u8)
            .ok_or_else(|| invalid(count.descriptor().name, "too many scaling points"))
    })?;
    let mut points = Vec::with_capacity(n as usize);
    for i in 0..n {
        let point = b.scope_indexed(scope, i.into(), |b| -> Av1CodecResult<_> {
            let x = b.try_map_bits(value, 8, |x| {
                points
                    .last()
                    .is_none_or(|&(prev, _)| x as u8 > prev)
                    .then_some(x as u8)
                    .ok_or_else(|| {
                        invalid(
                            value.descriptor().name,
                            "scaling points must be strictly increasing",
                        )
                    })
            })?;
            Ok((x, b.u8_bits(scaling, 8)?))
        })?;
        points.push(point);
    }
    Ok(points)
}

impl FilmGrain {
    pub(super) fn read<C: BitCursor>(
        b: &mut C,
        ctx: &HeaderContext<'_>,
        kind: Av1FrameType,
        references: &ReferenceMap,
    ) -> Av1CodecResult<Option<Self>> {
        let f = &Grain::F;
        if !b.bit(f.apply_grain)? {
            return Ok(None);
        }
        let seed = b.u16_bits(f.grain_seed, 16)?;
        if kind == Av1FrameType::Inter && !b.bit(f.update_grain)? {
            let slot = b.try_map_bits(f.film_grain_params_ref_idx, 3, |v| {
                references
                    .slots
                    .contains(&(v as u8))
                    .then_some(v as u8)
                    .ok_or_else(|| {
                        invalid(
                            "film_grain_params_ref_idx",
                            "not one of the frame references",
                        )
                    })
            })?;
            let mut inherited = ctx.reference(slot)?.grain.clone();
            if let Some(model) = &mut inherited {
                model.seed = seed;
            }
            return Ok(inherited);
        }
        let mut grain = Self {
            seed,
            ..Self::default()
        };
        let color = &ctx.sequence.color_config;
        let yuv420 = color.subsampling_x && color.subsampling_y;
        grain.points[0] = points(
            b,
            f.num_y_points,
            14,
            f.y_point,
            f.point_y_value,
            f.point_y_scaling,
        )?;
        grain.chroma_scaling_from_luma = !color.mono_chrome && b.bit(f.chroma_scaling_from_luma)?;
        let has_y = !grain.points[0].is_empty();
        if !color.mono_chrome && !grain.chroma_scaling_from_luma && (has_y || !yuv420) {
            grain.points[1] = points(
                b,
                f.num_cb_points,
                10,
                f.cb_point,
                f.point_cb_value,
                f.point_cb_scaling,
            )?;
            grain.points[2] = points(
                b,
                f.num_cr_points,
                10,
                f.cr_point,
                f.point_cr_value,
                f.point_cr_scaling,
            )?;
            if yuv420 && grain.points[1].is_empty() != grain.points[2].is_empty() {
                return Err(b.field_error(
                    f.num_cr_points,
                    invalid(
                        "num_cr_points",
                        "both 4:2:0 chroma curves must be present or absent",
                    ),
                ));
            }
        }
        grain.grain_scaling = b.u8_bits(f.grain_scaling_minus_8, 2)? + 8;
        grain.ar_coeff_lag = b.u8_bits(f.ar_coeff_lag, 2)?;
        let lag = usize::from(grain.ar_coeff_lag);
        let luma_count = 2 * lag * (lag + 1);
        for (i, (scope, field)) in [
            (f.y_coeff, f.ar_coeffs_y_plus_128),
            (f.cb_coeff, f.ar_coeffs_cb_plus_128),
            (f.cr_coeff, f.ar_coeffs_cr_plus_128),
        ]
        .into_iter()
        .enumerate()
        {
            if grain.points[i].is_empty() && (i == 0 || !grain.chroma_scaling_from_luma) {
                continue;
            }
            let n = luma_count + usize::from(i != 0 && has_y);
            for k in 0..n {
                let v = b.scope_indexed(scope, k as u32, |b| b.u8_bits(field, 8))?;
                grain.ar_coeffs[i].push((i16::from(v) - 128) as i8);
            }
        }
        grain.ar_coeff_shift = b.u8_bits(f.ar_coeff_shift_minus_6, 2)? + 6;
        grain.grain_scale_shift = b.u8_bits(f.grain_scale_shift, 2)?;
        for (i, (mult, luma, offset)) in [
            (f.cb_mult, f.cb_luma_mult, f.cb_offset),
            (f.cr_mult, f.cr_luma_mult, f.cr_offset),
        ]
        .into_iter()
        .enumerate()
        {
            if !grain.points[i + 1].is_empty() {
                grain.mult[i] = b.u8_bits(mult, 8)?;
                grain.luma_mult[i] = b.u8_bits(luma, 8)?;
                grain.offset[i] = b.u16_bits(offset, 9)?;
            }
        }
        grain.overlap_flag = b.bit(f.overlap_flag)?;
        grain.clip_to_restricted_range = b.bit(f.clip_to_restricted_range)?;
        Ok(Some(grain))
    }
}
