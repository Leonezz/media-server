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

/// §7.16 consumes the chroma offsets only through these two thresholds.
/// Per §7.17.7.2 either zero threshold makes the pass a no-op.
pub(super) fn tip_thresholds(depth: Av2BitDepth, level: i16) -> Option<(u32, i16)> {
    // §7.14.2 Ac_Qlookup and the Side_Thresholds table in §9.2.
    const AC: [u8; 25] = [
        64, 40, 41, 43, 44, 45, 47, 48, 49, 51, 52, 54, 55, 57, 59, 60, 62, 64, 66, 68, 70, 72, 74,
        76, 78,
    ];
    const SIDE: [i16; 296] = [
        -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16,
        -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16,
        -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16, -16,
        -16, -16, -16, -14, -13, -11, -10, -9, -7, -6, -4, -3, -2, 0, 0, 2, 3, 5, 6, 7, 9, 10, 12,
        13, 15, 16, 17, 19, 20, 22, 23, 24, 26, 27, 29, 30, 32, 33, 34, 36, 37, 39, 40, 42, 43, 44,
        46, 47, 49, 50, 51, 53, 54, 56, 57, 59, 60, 61, 63, 64, 66, 67, 69, 70, 71, 73, 74, 76, 77,
        78, 80, 81, 83, 84, 86, 87, 88, 90, 91, 93, 94, 96, 101, 111, 120, 130, 140, 150, 160, 170,
        180, 190, 200, 210, 220, 230, 240, 249, 259, 269, 279, 289, 299, 309, 319, 329, 339, 349,
        359, 368, 378, 388, 398, 408, 418, 428, 438, 448, 458, 468, 478, 488, 497, 507, 517, 527,
        537, 547, 557, 567, 577, 587, 597, 607, 616, 626, 636, 646, 656, 666, 676, 686, 696, 706,
        716, 726, 736, 745, 755, 765, 775, 785, 795, 805, 815, 825, 835, 845, 855, 864, 874, 884,
        894, 904, 914, 924, 934, 944, 954, 964, 974, 984, 993, 1003, 1013, 1023, 1033, 1043, 1053,
        1063, 1073, 1083, 1093, 1103, 1112, 1122, 1132, 1142, 1152, 1162, 1172, 1182, 1192, 1202,
        1212, 1222, 1232, 1241, 1251, 1261, 1271, 1281, 1291, 1301, 1311, 1321, 1331, 1341, 1351,
        1360, 1370, 1380, 1390, 1400, 1410, 1420, 1430, 1440, 1450, 1460, 1470, 1480, 1489, 1499,
        1509, 1519, 1529, 1539, 1549, 1559, 1569, 1579, 1589, 1599, 1608, 1618, 1628, 1638, 1648,
        1658, 1668, 1678,
    ];
    const MAXQ_OFFSET: i16 = 24;
    const QUANT_TABLE_BITS: u32 = 3;
    let depth = depth.bits();
    let shift = MAXQ_OFFSET * i16::from(depth - 8);
    let q = level.clamp(1, i16::from(u8::MAX) + shift) - 1;
    let value = if level == 0 {
        u32::from(AC[0])
    } else {
        u32::from(AC[(q % MAXQ_OFFSET + 1) as usize]) << (q / MAXQ_OFFSET)
    };
    let quant = (value + (1 << (QUANT_TABLE_BITS - 1))) >> (QUANT_TABLE_BITS + 6);
    let index = (level - shift).clamp(0, SIDE.len() as i16 - 1) as usize;
    let side = (SIDE[index] + (1 << (12 - depth))).max(0) >> (13 - depth);
    (quant != 0 && side != 0).then_some((quant, side))
}

#[test]
fn tip_thresholds_distinguish_filter_strength_side_and_bit_depth() {
    use Av2BitDepth::{Eight, Ten};
    assert_eq!(tip_thresholds(Eight, -1), None);
    assert_eq!(tip_thresholds(Eight, 88), None);
    assert_eq!(tip_thresholds(Eight, 89), Some((1, 1)));
    assert_eq!(tip_thresholds(Ten, 118), None);
    assert_eq!(tip_thresholds(Ten, 119), Some((2, 1)));
    assert_eq!(tip_thresholds(Ten, 157), Some((7, 7)));
    for index in 158..=160 {
        assert_eq!(tip_thresholds(Ten, index), Some((7, 8)));
    }
    assert_eq!(tip_thresholds(Ten, 161), Some((8, 8)));
    assert_eq!(tip_thresholds(Ten, 303), Some((480, 160)));
}

/// §7.16 adds the sequence offset once, after §5.18.2's signed mean.
pub(super) fn tip_levels(frame: &Av2CodedFrame) -> Option<[i16; 3]> {
    let info = frame.info();
    let base = info.base_q_idx()? as i16;
    let modes = &frame
        .config()
        .syntax()
        .sequence_transform_quant_entropy_config;
    let offset = Modes::base_delta(modes.base_uv_ac_delta_q);
    let [u, v] = info
        .delta_q_uv_ac()?
        .map(|raw| base + i16::from(raw) + offset);
    Some([base, u, v])
}

pub(super) fn backend_tip_base(frame: &Av2CodedFrame) -> Option<u16> {
    let info = frame.info();
    info.explicit_tip_q
        .map(|q| q.inferred_base_q_idx)
        .or_else(|| info.base_q_idx())
}

/// The original deltas survive in the assembler even when a backend TIP
/// output uses zero. Every later filtered output is checked independently.
pub(super) fn tip_matches(frame: &Av2CodedFrame, actual: [i8; 2]) -> bool {
    let info = frame.info();
    if !info
        .tip_filter
        .is_some_and(|filter| filter.apply_deblocking_filter_tip)
    {
        return true;
    }
    let Some([base, u, v]) = tip_levels(frame) else {
        return false;
    };
    let Some(projected) = backend_tip_base(frame) else {
        return false;
    };
    let seq = frame.config().syntax();
    let depth = seq.prefix.bit_depth_idc;
    // The luma index must also round-trip through the backend's dq_lookup.
    let projected = projected as i16;
    if projected > i16::from(u8::MAX)
        || (projected != base && tip_thresholds(depth, projected) != tip_thresholds(depth, base))
    {
        return false;
    }
    [u, v].into_iter().zip(actual).all(|(expected, backend)| {
        let observed = projected + i16::from(backend);
        observed <= i16::from(u8::MAX)
            && (expected == observed
                || tip_thresholds(depth, expected) == tip_thresholds(depth, observed))
    })
}

/// A zero refresh mask implies immediate output (§6.17). No slot, SEF,
/// or later predictor can observe the backend's unfiltered interpolation.
pub(super) fn output_only(frame: &Av2CodedFrame) -> bool {
    frame.info().immediate_output_frame && frame.info().refresh_mask() == Some(0)
}

pub(super) fn local_tip(frame: &Av2CodedFrame) -> bool {
    let info = frame.info();
    info.tip_filter
        .is_some_and(|f| f.apply_deblocking_filter_tip)
        && output_only(frame)
        && (!tip_matches(frame, [0; 2])
            || (frame
                .config()
                .syntax()
                .sequence_filter_config
                .disable_loopfilters_across_tiles
                && info
                    .tile_info
                    .as_ref()
                    .is_some_and(|tiles| tiles.grid().tile_count() > 1)))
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
    let q = info.quantization.ok_or(DecodeError::InconsistentPicture)?;
    let original = q.effective_deltas(modes);
    let mut deltas = original;
    let segments = &tools.segments;
    let (min, max) = segments.qindex_bounds;
    const BACKEND_MAX: i16 = u8::MAX as i16;
    // §7.14.2 permits 10-bit indices through 303. rav2d's dq_lookup
    // saturates at 255 even on the direct, unmodified bitstream path.
    if (project || ten_bit)
        && (q.base_q_idx > BACKEND_MAX as u16
            || max > BACKEND_MAX
            || (ten_bit && deltas.iter().any(|&d| max + d > BACKEND_MAX)))
    {
        return Err(DecodeError::Unsupported(
            "quantizer index above backend range",
        ));
    }
    // Even with no sequence offsets, a negative frame delta can make
    // rav2d select index 0 where §7.14.2 requires index 1.
    if !project && !deltas.iter().any(|&d| d < 0) {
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
    Ok((project || deltas != original).then_some(deltas))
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
    // On the direct sequence path keep the original delta enable bits.
    // Only write_sequence enables all available planes unconditionally.
    let project = needs_projection(modes);
    if project || modes.y_dc_delta_q_enabled {
        delta(output, ydc)?;
    }
    let chroma = project && modes.base_uv_ac_delta_q.is_some();
    let dc = chroma || modes.uv_dc_delta_q_enabled;
    let ac = chroma || modes.uv_ac_delta_q_enabled;
    if (dc || ac) && modes.separate_uv_delta_q {
        output.write_bit(q.diff_uv_delta);
    }
    for (enabled, value) in [
        (dc, udc),
        (ac, uac),
        (dc && q.diff_uv_delta, vdc),
        (ac && q.diff_uv_delta, vac),
    ] {
        if enabled {
            delta(output, value)?;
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
