//! Film-grain metadata (§5.9.30). An inherited model keeps the new seed.

use wire_codec::{BitCursor, FieldSpec, ScopeSpec, WireSchema};

use super::{FilmGrain, HeaderContext, invalid, references::ReferenceMap};
use crate::{errors::Av1CodecResult, frame::Av1FrameType};

#[derive(WireSchema)]
#[wire(name = "film_grain_params", spec = media_standards::AV1, syntax = "5.9.30")]
#[wire_transient(apply_grain)]
#[wire_transient(grain_seed)]
#[wire_transient(update_grain)]
#[wire_transient(film_grain_params_ref_idx)]
#[wire_transient(num_y_points)]
#[wire_scope(y_point)]
#[wire_transient(point_y_value)]
#[wire_transient(point_y_scaling)]
#[wire_transient(chroma_scaling_from_luma)]
#[wire_transient(num_cb_points)]
#[wire_scope(cb_point)]
#[wire_transient(point_cb_value)]
#[wire_transient(point_cb_scaling)]
#[wire_transient(num_cr_points)]
#[wire_scope(cr_point)]
#[wire_transient(point_cr_value)]
#[wire_transient(point_cr_scaling)]
#[wire_transient(grain_scaling_minus_8)]
#[wire_transient(ar_coeff_lag)]
#[wire_scope(y_coeff)]
#[wire_scope(cb_coeff)]
#[wire_scope(cr_coeff)]
#[wire_transient(ar_coeffs_y_plus_128)]
#[wire_transient(ar_coeffs_cb_plus_128)]
#[wire_transient(ar_coeffs_cr_plus_128)]
#[wire_transient(ar_coeff_shift_minus_6)]
#[wire_transient(grain_scale_shift)]
#[wire_transient(cb_mult)]
#[wire_transient(cb_luma_mult)]
#[wire_transient(cb_offset)]
#[wire_transient(cr_mult)]
#[wire_transient(cr_luma_mult)]
#[wire_transient(cr_offset)]
#[wire_transient(overlap_flag)]
#[wire_transient(clip_to_restricted_range)]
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
