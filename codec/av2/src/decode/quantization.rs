//! Private quantization projection for rav2d. The backend reads sequence
//! offsets but uses only frame deltas, and omits the AC-to-DC inference.
//! Preserve the base index used for ranking references and initializing CDFs.

use super::DecodeError;
use crate::{
    assembly::Av2CodedFrame,
    frame::Av2DeltaQ,
    seq::{Av2BitDepth, Av2SequenceTransformQuantEntropyConfig as Modes},
};
#[cfg(feature = "decode")]
use {
    super::projection::copy_to,
    crate::{errors::Av2CodecError, frame::Av2Quantization},
    wire_codec::{BitRead, BitWrite, MsbBitReader, MsbBitWriter},
};

pub(super) fn needs_projection(m: &Modes) -> bool {
    (m.equal_ac_dc_q && m.uv_ac_delta_q_enabled)
        || [
            m.base_y_dc_delta_q,
            m.base_uv_dc_delta_q,
            m.base_uv_ac_delta_q,
        ]
        .into_iter()
        .any(|raw| Modes::base_delta(raw) != 0)
}

pub(super) fn tip_chroma(frame: &Av2CodedFrame) -> Option<[i16; 2]> {
    let info = frame.info();
    let deltas = info.delta_q_uv_ac()?.map(i16::from);
    if info
        .tip_filter
        .is_some_and(|filter| filter.apply_deblocking_filter_tip)
    {
        // §7.16 adds the sequence offset once, after §5.18.2's signed mean.
        let seq = frame.config().syntax();
        let base = Modes::base_delta(
            seq.sequence_transform_quant_entropy_config
                .base_uv_ac_delta_q,
        );
        Some(deltas.map(|d| d + base))
    } else {
        info.explicit_tip_q.map(|_| deltas)
    }
}

/// Check the same values on admission, when writing, and on backend output.
/// §7.14.2 and §7.17.6 both clip the index *before* using the plane adjustment
/// and clip again before dequantization or adding the filter adjustment.
pub(super) fn deltas(frame: &Av2CodedFrame) -> Result<Option<[i16; 5]>, DecodeError> {
    let seq = frame.config().syntax();
    let modes = &seq.sequence_transform_quant_entropy_config;
    let info = frame.info();
    let Some(tools) = &info.tools else {
        return Ok(None);
    };
    let project = needs_projection(modes);
    let ten_bit = seq.prefix.bit_depth_idc == Av2BitDepth::Ten;
    if !project && !ten_bit {
        return Ok(None);
    }
    let q = info.quantization.ok_or(DecodeError::InconsistentPicture)?;
    let mut deltas = q.effective_deltas(modes);
    let segments = &tools.segments;
    let (min, max) = segments.qindex_bounds;
    const BACKEND_MAX: i16 = u8::MAX as i16;
    // §7.14.2 permits 10-bit indices through 303. rav2d's dq_lookup
    // saturates at 255 even on the direct, unmodified bitstream path.
    if q.base_q_idx > BACKEND_MAX as u16
        || max > BACKEND_MAX
        || (ten_bit && deltas.iter().any(|&d| max + d > BACKEND_MAX))
    {
        return Err(DecodeError::Unsupported(
            "quantizer index above backend range",
        ));
    }
    if !project {
        return Ok(None);
    }
    if segments.coded_lossless() {
        // qindex is zero throughout, so all non-positive deltas select
        // Ac_Qlookup[0]. rav2d's lossless gate requires exactly zero.
        deltas = [0; 5];
    } else if segments.delta_q_res.is_some() {
        // CurrentQIndex may span [1, MaxQ] inside entropy-coded blocks.
        // With 8-bit positive deltas and no segment shift, the backend's
        // final saturation agrees for every index. An active UV filter
        // would still need the earlier saturation in §7.17.6.
        let [_, _, uac, _, vac] = deltas;
        let base = q.base_q_idx as i16;
        let clips_filter = tools.deblocking.as_ref().is_some_and(|filter| {
            let [_, _, u, v] = filter.apply_deblocking_filter;
            (u && uac != 0) || (v && vac != 0)
        });
        if ten_bit || (min, max) != (base, base) || deltas.iter().any(|&d| d < 0) || clips_filter {
            return Err(DecodeError::Unsupported("variable quantizer clipping"));
        }
    } else if deltas != [0; 5] {
        if min < 0 {
            return Err(DecodeError::Unsupported("variable quantizer clipping"));
        }
        if min == max {
            // One index permits an exact adjustment for every coefficient
            // and filter. A nonzero qindex must never select Ac_Qlookup[0].
            for d in &mut deltas {
                let target = (min + *d).max(i16::from(min != 0));
                *d = target.min(BACKEND_MAX) - min;
            }
        } else if deltas
            .iter()
            .any(|&d| d != 0 && (min + d <= 0 || max + d > BACKEND_MAX))
        {
            // One frame delta cannot represent different per-segment clips.
            return Err(DecodeError::Unsupported("variable quantizer clipping"));
        }
    }
    const LIMIT: i16 = 1 << (Av2DeltaQ::BITS - 1);
    if deltas.iter().any(|d| !(-LIMIT..LIMIT).contains(d)) {
        return Err(DecodeError::Unsupported(
            "effective quantizer delta outside signed field",
        ));
    }
    Ok(Some(deltas))
}

#[cfg(feature = "decode")]
pub(super) fn write_sequence(
    modes: &mut Modes,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    // §5.4.8. Make every offset explicit from the sequence restart, keeping
    // separate_uv_delta_q unchanged for the matrix syntax in §5.18.6.2.
    let chroma = modes.base_uv_ac_delta_q.is_some();
    modes.equal_ac_dc_q = false;
    modes.base_y_dc_delta_q = Some(Modes::ZERO_BASE);
    modes.y_dc_delta_q_enabled = true;
    modes.base_uv_dc_delta_q = chroma.then_some(Modes::ZERO_BASE);
    modes.uv_dc_delta_q_enabled = chroma;
    modes.base_uv_ac_delta_q = chroma.then_some(Modes::ZERO_BASE);
    modes.uv_ac_delta_q_enabled = chroma;
    output.write_bit(false);
    for raw in [
        modes.base_y_dc_delta_q,
        modes.base_uv_dc_delta_q,
        modes.base_uv_ac_delta_q,
    ]
    .into_iter()
    .flatten()
    {
        output
            .write_bits(Modes::BASE_BITS, u64::from(raw))
            .map_err(Av2CodecError::from)?;
        output.write_bit(true);
    }
    Ok(())
}

#[cfg(feature = "decode")]
pub(super) fn write_frame(
    frame: &Av2CodedFrame,
    end: usize,
    input: &mut MsbBitReader<'_>,
    output: &mut MsbBitWriter,
) -> Result<(), DecodeError> {
    fn delta(output: &mut MsbBitWriter, value: i16) -> Result<(), DecodeError> {
        output.write_bit(value != 0);
        if value != 0 {
            output
                .write_su(Av2DeltaQ::BITS, i32::from(value))
                .map_err(Av2CodecError::from)?;
        }
        Ok(())
    }

    let Some([ydc, udc, uac, vdc, vac]) = deltas(frame)? else {
        return Ok(());
    };
    let info = frame.info();
    let seq = frame.config().syntax();
    let modes = &seq.sequence_transform_quant_entropy_config;
    let q = info.quantization.ok_or(DecodeError::InconsistentPicture)?;
    let (distance, width) = info
        .coded_quantization_bits
        .ok_or(DecodeError::InconsistentPicture)?;
    let start = end
        .checked_sub(usize::from(distance))
        .ok_or(DecodeError::InconsistentPicture)?;
    copy_to(
        input,
        output,
        start + Av2Quantization::base_bits(seq) as usize,
    )?;
    let skip = u32::from(width)
        .checked_sub(Av2Quantization::base_bits(seq))
        .ok_or(DecodeError::InconsistentPicture)?;
    input.skip_bits(skip).map_err(Av2CodecError::from)?;
    delta(output, ydc)?;
    if modes.base_uv_ac_delta_q.is_some() {
        if modes.separate_uv_delta_q {
            output.write_bit(q.diff_uv_delta);
        }
        delta(output, udc)?;
        delta(output, uac)?;
        if q.diff_uv_delta {
            delta(output, vdc)?;
            delta(output, vac)?;
        }
    }
    Ok(())
}

#[cfg(feature = "decode")]
pub(super) fn verify(frame: &Av2CodedFrame, raw: &rav2d::Picture) -> Result<(), DecodeError> {
    let Some(expected) = deltas(frame)? else {
        return Ok(());
    };
    let hdr = raw
        .frame_hdr
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    let q = &hdr.quant;
    let actual = [
        q.ydc_delta,
        q.udc_delta,
        q.uac_delta,
        q.vdc_delta,
        q.vac_delta,
    ]
    .map(i16::from);
    let info = frame.info();
    let segments = &info
        .tools
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?
        .segments;
    if Some(q.yac) != info.base_q_idx()
        || actual != expected
        || (hdr.delta.q.present != 0).then_some(hdr.delta.q.res_log2) != segments.delta_q_res
        || (hdr.all_lossless != 0) != segments.coded_lossless()
    {
        return Err(DecodeError::InconsistentPicture);
    }
    Ok(())
}
