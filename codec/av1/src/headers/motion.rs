//! AV1 §5.9.24–29. Parameters are residuals around the primary reference
//! model, signaled with different translation and non-translation precision.

use wire_codec::{BitCursor, SyntaxValue, WireSchema};

use super::{FrameHeader, GlobalMotion, invalid, inverse_recenter};
use crate::errors::Av1CodecResult;

#[derive(WireSchema)]
#[wire(name = "global_motion_params", spec = media_standards::AV1, syntax = "5.9.24")]
#[wire_scope(
    reference,
    doc = "Global motion model for one logical reference frame, indexed 1..=7 (LAST through ALTREF)."
)]
#[wire_transient(
    is_global,
    domain = Flag,
    doc = "Signals a non-identity global motion model for this reference. When zero, identity motion is used and model fields are omitted."
)]
#[wire_transient(
    is_rot_zoom,
    domain = Flag,
    doc = "Selects a 4-parameter rotation-zoom model when is_global is set. When zero, is_translation distinguishes translation from affine."
)]
#[wire_transient(
    is_translation,
    domain = Flag,
    doc = "Selects a 2-parameter translation model when set or a 6-parameter affine model when zero."
)]
#[wire_scope(
    parameter,
    doc = "Single coded global motion matrix coefficient indexed by parameter slot (0..=1 translation, 2..=5 linear terms)."
)]
#[wire_scope(
    step,
    doc = "Sub-exponential unary continuation step indexed from 0 until termination or the final non-symmetric range."
)]
#[wire_transient(
    subexp_more_bits,
    domain = Flag,
    doc = "Continuation bit in subexponential coding. One advances to the next bucket and zero introduces the fixed-width offset within this bucket."
)]
#[wire_transient(
    subexp_bits,
    domain = Numeric,
    doc = "Fixed-width unsigned offset within the selected sub-exponential bucket after subexp_more_bits is zero."
)]
#[wire_transient(
    subexp_final_bits,
    domain = Numeric,
    doc = "Non-symmetric unsigned offset coding the remaining alphabet range at the final sub-exponential bucket."
)]
#[wire_computed(
    gm_param,
    domain = Numeric,
    syntax = "5.9.25",
    doc = "Global motion parameter after recentering on the previous model and restoring precision and identity offset."
)]
struct Motion;

fn subexp<C: BitCursor>(b: &mut C, symbols: u32) -> Av1CodecResult<u32> {
    let f = &Motion::F;
    let mut base = 0;
    let mut step = 0u32;
    loop {
        let width = 3 + step.saturating_sub(1);
        let size = 1 << width;
        if symbols - base <= 3 * size {
            return Ok(base + b.ns(f.subexp_final_bits, symbols - base)?);
        }
        if !b.scope_indexed(f.step, step, |b| b.bit(f.subexp_more_bits))? {
            return Ok(base + b.u32_bits(f.subexp_bits, width)?);
        }
        base += size;
        step += 1;
    }
}

fn parameter<C: BitCursor>(
    b: &mut C,
    index: usize,
    kind: u8,
    high_precision: bool,
    previous: i32,
) -> Av1CodecResult<i32> {
    let (magnitude_bits, precision) = match (index, kind) {
        (0 | 1, 1) => (8 + u32::from(high_precision), 2 + u32::from(high_precision)),
        (0 | 1, _) => (12, 6),
        _ => (12, 15),
    };
    let shift = 16 - precision;
    let identity = if index % 3 == 2 { 1 << 16 } else { 0 };
    let magnitude = 1i32 << magnitude_bits;
    let symbols = (2 * magnitude + 1) as u32;
    let center = (previous >> shift) - (identity >> shift) + magnitude;
    if !(0..symbols as i32).contains(&center) {
        return Err(invalid(
            "gm_params",
            "primary model is outside the representable range",
        ));
    }
    let center = center as u32;
    let coded = subexp(b, symbols)?;
    let value = if center * 2 <= symbols {
        inverse_recenter(center, coded)
    } else {
        symbols - 1 - inverse_recenter(symbols - 1 - center, coded)
    };
    let param = ((value as i32 - magnitude) << shift) + identity;
    b.computed(Motion::F.gm_param, || {
        (SyntaxValue::Int(param.into()), None)
    });
    Ok(param)
}

impl GlobalMotion {
    pub(super) fn read<C: BitCursor>(
        b: &mut C,
        primary: Option<&FrameHeader>,
        high_precision: bool,
    ) -> Av1CodecResult<[Self; 7]> {
        let f = &Motion::F;
        let mut models = [Self::default(); 7];
        for (i, current) in models.iter_mut().enumerate() {
            b.scope_indexed(f.reference, i as u32 + 1, |b| -> Av1CodecResult<()> {
                if !b.bit(f.is_global)? {
                    return Ok(());
                }
                current.kind = if b.bit(f.is_rot_zoom)? {
                    2
                } else if b.bit(f.is_translation)? {
                    1
                } else {
                    3
                };
                let previous = primary.map_or_else(Self::default, |h| h.global_motion[i]);
                let indices: &[usize] = match current.kind {
                    1 => &[0, 1],
                    2 => &[2, 3, 0, 1],
                    _ => &[2, 3, 4, 5, 0, 1],
                };
                for &index in indices {
                    current.params[index] = b.scope_indexed(f.parameter, index as u32, |b| {
                        parameter(
                            b,
                            index,
                            current.kind,
                            high_precision,
                            previous.params[index],
                        )
                    })?;
                }
                if current.kind == 2 {
                    current.params[4] = -current.params[3];
                    current.params[5] = current.params[2];
                }
                Ok(())
            })?;
        }
        Ok(models)
    }
}
