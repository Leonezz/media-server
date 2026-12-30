//! Quantization, per-segment parameters, and in-loop filters (§5.9.11–20).

use wire_codec::{BitCursor, ScopeSpec, WireSchema};

use super::{Cdef, FrameHeader, LoopFilter, Quantization, Restoration, Segmentation};
use crate::{
    errors::Av1CodecResult,
    seq::{Av1ColorConfig, Av1SequenceHeader},
};

#[derive(WireSchema)]
#[wire(name = "quantization_params", spec = media_standards::AV1, syntax = "5.9.12")]
#[wire_transient(
    base_q_idx,
    domain = Numeric,
    doc = "Base frame quantizer index. Zero omits delta_q_present and permits lossless coding when the effective quantizer and deltas are zero."
)]
#[wire_scope(
    delta_q_y_dc,
    doc = "Optional signed quantizer delta for the luma DC component."
)]
#[wire_scope(
    delta_q_u_dc,
    doc = "Optional signed quantizer delta for the Cb DC component on non-monochrome frames (shared with Cr when diff_uv_delta is zero)."
)]
#[wire_scope(
    delta_q_u_ac,
    doc = "Optional signed quantizer delta for the Cb AC component on non-monochrome frames (shared with Cr when diff_uv_delta is zero)."
)]
#[wire_scope(
    delta_q_v_dc,
    doc = "Optional signed quantizer delta for the Cr DC component when diff_uv_delta is set."
)]
#[wire_scope(
    delta_q_v_ac,
    doc = "Optional signed quantizer delta for the Cr AC component when diff_uv_delta is set."
)]
#[wire_transient(
    delta_coded,
    domain = Flag,
    doc = "Indicates whether a signed 7-bit delta_q value follows in this component scope. Zero implies a delta of 0."
)]
#[wire_transient(
    delta_q,
    domain = Numeric,
    doc = "Signed 7-bit quantizer offset (-64..=63) added to base_q_idx for the enclosing component."
)]
#[wire_transient(
    diff_uv_delta,
    domain = Flag,
    doc = "Signals independent Cr DC and AC quantizer deltas when the sequence enables separate_uv_delta_q."
)]
#[wire_transient(
    using_qmatrix,
    domain = Flag,
    doc = "Enables quantization matrices for this frame and gates the per-plane qm_y, qm_u, and optional qm_v level indices."
)]
#[wire_transient(
    qm_y,
    domain = Numeric,
    doc = "4-bit quantization matrix level index (0..=15) for the luma plane when using_qmatrix is set."
)]
#[wire_transient(
    qm_u,
    domain = Numeric,
    doc = "4-bit quantization matrix level index (0..=15) for the Cb plane (also reused for Cr unless separate_uv_delta_q is set)."
)]
#[wire_transient(
    qm_v,
    domain = Numeric,
    doc = "4-bit quantization matrix level index (0..=15) for the Cr plane when using_qmatrix and separate_uv_delta_q are set."
)]
struct Quant;

fn delta<C: BitCursor>(b: &mut C, scope: ScopeSpec) -> Av1CodecResult<i8> {
    b.scope(scope, |b| {
        if b.bit(Quant::F.delta_coded)? {
            Ok(b.su(Quant::F.delta_q, 7)? as i8)
        } else {
            Ok(0)
        }
    })
}

impl Quantization {
    pub(super) fn read<C: BitCursor>(b: &mut C, color: &Av1ColorConfig) -> Av1CodecResult<Self> {
        let f = &Quant::F;
        let mut q = Self {
            base_q_idx: b.u8_bits(f.base_q_idx, 8)?,
            delta_q_y_dc: delta(b, f.delta_q_y_dc)?,
            ..Self::default()
        };
        if !color.mono_chrome {
            let separate = color.separate_uv_delta_q && b.bit(f.diff_uv_delta)?;
            q.delta_q_u_dc = delta(b, f.delta_q_u_dc)?;
            q.delta_q_u_ac = delta(b, f.delta_q_u_ac)?;
            (q.delta_q_v_dc, q.delta_q_v_ac) = if separate {
                (delta(b, f.delta_q_v_dc)?, delta(b, f.delta_q_v_ac)?)
            } else {
                (q.delta_q_u_dc, q.delta_q_u_ac)
            };
        }
        q.using_qmatrix = b.bit(f.using_qmatrix)?;
        if q.using_qmatrix {
            q.qm_y = b.u8_bits(f.qm_y, 4)?;
            q.qm_u = b.u8_bits(f.qm_u, 4)?;
            q.qm_v = if color.separate_uv_delta_q {
                b.u8_bits(f.qm_v, 4)?
            } else {
                q.qm_u
            };
        }
        Ok(q)
    }

    pub(super) fn lossless(&self, seg: &Segmentation) -> [bool; 8] {
        let zero_deltas = [
            self.delta_q_y_dc,
            self.delta_q_u_dc,
            self.delta_q_u_ac,
            self.delta_q_v_dc,
            self.delta_q_v_ac,
        ] == [0; 5];
        std::array::from_fn(|id| zero_deltas && seg.qindex(id, self.base_q_idx) == 0)
    }
}

#[derive(WireSchema)]
#[wire(name = "segmentation_params", spec = media_standards::AV1, syntax = "5.9.14")]
#[wire_transient(
    segmentation_enabled,
    domain = Flag,
    doc = "Enables frame segmentation. When zero, all remaining segmentation syntax is omitted and features default to disabled."
)]
#[wire_transient(
    segmentation_update_map,
    domain = Flag,
    doc = "Signals an updated segment ID map in tile data. With no primary reference, the update is implicit."
)]
#[wire_transient(
    segmentation_temporal_update,
    domain = Flag,
    doc = "Predicts updated segment IDs temporally from the primary reference map when segmentation_update_map is set."
)]
#[wire_transient(
    segmentation_update_data,
    domain = Flag,
    doc = "Selects new segment feature tables. A clear bit reuses the primary reference's tables and omits the per-segment syntax."
)]
#[wire_scope(
    segment,
    doc = "Feature table for one segment, indexed 0..=7 when segmentation_update_data is active."
)]
#[wire_scope(
    feature,
    doc = "Single segmentation feature entry indexed 0..=7 within a segment (quantizer, loop-filter levels, reference frame, skip, global MV)."
)]
#[wire_transient(
    feature_enabled,
    domain = Flag,
    doc = "Enables this feature for the enclosing segment and gates feature_value for value-bearing features (indices 0..=5)."
)]
#[wire_transient(
    feature_value,
    domain = Contextual,
    doc = "Segment feature data selected by the feature index. Index 0 carries a signed quantizer delta, 1–4 signed filter deltas, and 5 a reference code."
)]
struct Seg;

impl Segmentation {
    /// Apply SEG_LVL_ALT_Q to either the frame base or the running block index.
    pub fn qindex(&self, segment: usize, base: u8) -> u8 {
        if self.enabled && self.feature_enabled[segment][0] {
            (i16::from(base) + self.feature_data[segment][0]).clamp(0, 255) as u8
        } else {
            base
        }
    }

    pub(super) fn read<C: BitCursor>(
        b: &mut C,
        primary: Option<&FrameHeader>,
    ) -> Av1CodecResult<Self> {
        let f = &Seg::F;
        if !b.bit(f.segmentation_enabled)? {
            return Ok(Self::default());
        }
        let update_map = primary.is_none() || b.bit(f.segmentation_update_map)?;
        let temporal_update =
            primary.is_some() && update_map && b.bit(f.segmentation_temporal_update)?;
        let update_data = primary.is_none() || b.bit(f.segmentation_update_data)?;
        let mut seg = Self {
            enabled: true,
            update_map,
            temporal_update,
            update_data,
            ..Self::default()
        };
        if let Some(previous) = primary
            && !update_data
        {
            seg.feature_enabled = previous.segmentation.feature_enabled;
            seg.feature_data = previous.segmentation.feature_data;
            seg.last_active_seg_id = previous.segmentation.last_active_seg_id;
            seg.seg_id_pre_skip = previous.segmentation.seg_id_pre_skip;
            return Ok(seg);
        }
        for id in 0..8 {
            b.scope_indexed(f.segment, id as u32, |b| -> Av1CodecResult<()> {
                for feature in 0..8 {
                    b.scope_indexed(f.feature, feature as u32, |b| -> Av1CodecResult<()> {
                        if b.bit(f.feature_enabled)? {
                            seg.feature_enabled[id][feature] = true;
                            seg.feature_data[id][feature] = match feature {
                                0 => b.su(f.feature_value, 9)?.clamp(-255, 255) as i16,
                                1..=4 => b.su(f.feature_value, 7)?.clamp(-63, 63) as i16,
                                5 => b.u8_bits(f.feature_value, 3)?.into(),
                                _ => 0,
                            };
                            seg.last_active_seg_id = id as u8;
                            seg.seg_id_pre_skip |= feature >= 5;
                        }
                        Ok(())
                    })?;
                }
                Ok(())
            })?;
        }
        Ok(seg)
    }
}

#[derive(WireSchema)]
#[wire(name = "loop_filter_params", spec = media_standards::AV1, syntax = "5.9.11")]
#[wire_scope(
    plane,
    doc = "Deblocking filter strength slot indexed 0..=3 (luma vertical, luma horizontal, Cb, Cr). Chroma slots are omitted when monochrome or luma levels are zero."
)]
#[wire_transient(
    loop_filter_level,
    domain = Numeric,
    doc = "6-bit deblocking filter strength (0..=63) for the enclosing direction or chroma plane."
)]
#[wire_transient(
    loop_filter_sharpness,
    domain = Numeric,
    doc = "3-bit deblocking filter sharpness level (0..=7) controlling edge-threshold flatness."
)]
#[wire_transient(
    loop_filter_delta_enabled,
    domain = Flag,
    doc = "Enables reference-frame and mode deltas for deblocking strength and gates loop_filter_delta_update."
)]
#[wire_transient(
    loop_filter_delta_update,
    domain = Flag,
    doc = "Signals updates to loop-filter reference and mode deltas. When zero, retains inherited or default deltas."
)]
#[wire_scope(
    reference,
    doc = "Loop-filter delta update slot indexed 0..=7 by reference frame type (INTRA through ALTREF)."
)]
#[wire_transient(
    update_ref_delta,
    domain = Flag,
    doc = "Indicates whether a new signed 7-bit loop_filter_ref_deltas value follows for this reference type."
)]
#[wire_transient(
    loop_filter_ref_deltas,
    domain = Numeric,
    doc = "Signed 7-bit deblocking strength delta (-64..=63) for the enclosing reference frame type."
)]
#[wire_scope(
    mode,
    doc = "Loop-filter delta update slot indexed 0..=1 by prediction mode group."
)]
#[wire_transient(
    update_mode_delta,
    domain = Flag,
    doc = "Indicates whether a new signed 7-bit loop_filter_mode_deltas value follows for this mode group."
)]
#[wire_transient(
    loop_filter_mode_deltas,
    domain = Numeric,
    doc = "Signed 7-bit deblocking strength delta (-64..=63) for the enclosing prediction mode group."
)]
struct Filter;

impl LoopFilter {
    pub(super) fn read<C: BitCursor>(
        b: &mut C,
        mono: bool,
        primary: Option<&FrameHeader>,
    ) -> Av1CodecResult<Self> {
        let f = &Filter::F;
        let mut lf = Self::default();
        if let Some(previous) = primary {
            lf.ref_deltas = previous.loop_filter.ref_deltas;
            lf.mode_deltas = previous.loop_filter.mode_deltas;
        }
        for index in 0..4 {
            if index == 2 && (mono || (lf.level[0] == 0 && lf.level[1] == 0)) {
                break;
            }
            lf.level[index] =
                b.scope_indexed(f.plane, index as u32, |b| b.u8_bits(f.loop_filter_level, 6))?;
        }
        lf.sharpness = b.u8_bits(f.loop_filter_sharpness, 3)?;
        lf.delta_enabled = b.bit(f.loop_filter_delta_enabled)?;
        if lf.delta_enabled && b.bit(f.loop_filter_delta_update)? {
            for (i, value) in lf.ref_deltas.iter_mut().enumerate() {
                b.scope_indexed(f.reference, i as u32, |b| -> Av1CodecResult<()> {
                    if b.bit(f.update_ref_delta)? {
                        *value = b.su(f.loop_filter_ref_deltas, 7)? as i8;
                    }
                    Ok(())
                })?;
            }
            for (i, value) in lf.mode_deltas.iter_mut().enumerate() {
                b.scope_indexed(f.mode, i as u32, |b| -> Av1CodecResult<()> {
                    if b.bit(f.update_mode_delta)? {
                        *value = b.su(f.loop_filter_mode_deltas, 7)? as i8;
                    }
                    Ok(())
                })?;
            }
        }
        Ok(lf)
    }
}

wire_codec::value_table! {
    SecondaryStrength, "av1.cdef_secondary_strength", media_standards::AV1, "5.9.19",
    [
        (Exact(0), Assigned, "0", "Disable secondary CDEF filtering."),
        (Exact(1), Assigned, "1", "Use secondary strength 1."),
        (Exact(2), Assigned, "2", "Use secondary strength 2."),
        (Exact(3), Assigned, "4", "The largest code selects secondary strength 4."),
    ]
}

#[derive(WireSchema)]
#[wire(name = "cdef_params", spec = media_standards::AV1, syntax = "5.9.19")]
#[wire_transient(
    cdef_damping_minus_3,
    domain = Numeric,
    doc = "Raw 2-bit value biased by -3 giving the CDEF filter damping parameter (3..=6)."
)]
#[wire_transient(
    cdef_bits,
    domain = Numeric,
    doc = "2-bit width (0..=3) of per-block CDEF preset indices, defining 1 << cdef_bits (1..=8) strength entries."
)]
#[wire_scope(
    strength,
    doc = "CDEF filter strength preset indexed from 0 to (1 << cdef_bits) - 1."
)]
#[wire_transient(
    cdef_y_pri_strength,
    domain = Numeric,
    doc = "4-bit luma primary directional CDEF strength (0..=15) for this preset."
)]
#[wire_transient(
    cdef_y_sec_strength,
    values = SecondaryStrength,
    doc = "Luma secondary CDEF strength code. Codes 0 through 2 give the strength directly and code 3 means 4."
)]
#[wire_transient(
    cdef_uv_pri_strength,
    domain = Numeric,
    doc = "4-bit chroma primary directional CDEF strength (0..=15) on non-monochrome frames."
)]
#[wire_transient(
    cdef_uv_sec_strength,
    values = SecondaryStrength,
    doc = "Chroma secondary CDEF strength code. Codes 0 through 2 give the strength directly and code 3 means 4."
)]
struct Directional;

impl Cdef {
    pub(super) fn read<C: BitCursor>(b: &mut C, mono: bool) -> Av1CodecResult<Self> {
        let f = &Directional::F;
        let mut cdef = Self {
            damping: 3 + b.u8_bits(f.cdef_damping_minus_3, 2)?,
            bits: b.u8_bits(f.cdef_bits, 2)?,
            ..Self::default()
        };
        let secondary = |raw| if raw == 3 { 4 } else { raw };
        for i in 0..(1 << cdef.bits) {
            b.scope_indexed(f.strength, i as u32, |b| -> Av1CodecResult<()> {
                cdef.y_pri_strength[i] = b.u8_bits(f.cdef_y_pri_strength, 4)?;
                cdef.y_sec_strength[i] = secondary(b.u8_bits(f.cdef_y_sec_strength, 2)?);
                if !mono {
                    cdef.uv_pri_strength[i] = b.u8_bits(f.cdef_uv_pri_strength, 4)?;
                    cdef.uv_sec_strength[i] = secondary(b.u8_bits(f.cdef_uv_sec_strength, 2)?);
                }
                Ok(())
            })?;
        }
        Ok(cdef)
    }
}

// Plane codes precede the remapping to FrameRestorationType. A switchable
// plane later signals a different alphabet for each restoration unit.
wire_codec::value_table! {
    PlaneRestoration, "av1.lr_type", media_standards::AV1, "6.10.15",
    [
        (Exact(0), Assigned, "RESTORE_NONE", "No restoration for this plane."),
        (Exact(1), Assigned, "RESTORE_SWITCHABLE", "Select a filter separately for each restoration unit."),
        (Exact(2), Assigned, "RESTORE_WIENER", "Allow Wiener restoration units on this plane."),
        (Exact(3), Assigned, "RESTORE_SGRPROJ", "Allow self-guided restoration units on this plane."),
    ]
}

#[derive(WireSchema)]
#[wire(name = "lr_params", spec = media_standards::AV1, syntax = "5.9.20")]
#[wire_scope(
    plane,
    doc = "Loop restoration type entry indexed by plane (0 for Y, plus 1 for U and 2 for V when non-monochrome)."
)]
#[wire_transient(
    lr_type,
    values = PlaneRestoration,
    doc = "Raw 2-bit loop restoration mode code for the plane (0 none, 1 switchable, 2 Wiener, 3 self-guided projection)."
)]
#[wire_transient(
    lr_unit_shift,
    domain = Flag,
    doc = "Doubles the base restoration unit size and allows an extra shift for 64 by 64 superblocks."
)]
#[wire_transient(
    lr_unit_extra_shift,
    domain = Flag,
    doc = "Further doubles the luma loop restoration unit size to 256 samples on 64x64 superblocks when lr_unit_shift is set."
)]
#[wire_transient(
    lr_uv_shift,
    domain = Flag,
    doc = "Halves the chroma loop restoration unit size relative to luma on 4:2:0 frames when chroma restoration is enabled."
)]
struct Lr;

impl Restoration {
    pub(super) fn read<C: BitCursor>(b: &mut C, seq: &Av1SequenceHeader) -> Av1CodecResult<Self> {
        let f = &Lr::F;
        let color = &seq.color_config;
        let planes = color.plane_count();
        let mut lr = Self::default();
        for (i, restoration_type) in lr.frame_restoration_type[..planes].iter_mut().enumerate() {
            let raw = b.scope_indexed(f.plane, i as u32, |b| b.u8_bits(f.lr_type, 2))?;
            *restoration_type = [0, 3, 1, 2][raw as usize];
        }
        if lr.frame_restoration_type != [0; 3] {
            let mut shift = u8::from(b.bit(f.lr_unit_shift)?);
            if seq.tools.use_128x128_superblock {
                shift += 1;
            } else if shift != 0 {
                shift += u8::from(b.bit(f.lr_unit_extra_shift)?);
            }
            let chroma = lr.frame_restoration_type[1..].iter().any(|&kind| kind != 0);
            let half_uv =
                color.subsampling_x && color.subsampling_y && chroma && b.bit(f.lr_uv_shift)?;
            let y = 64 << shift;
            let uv = y >> u8::from(half_uv);
            lr.unit_size = [y, uv, uv];
        }
        Ok(lr)
    }
}

#[test]
fn filter_headers_describe_the_signalled_codes_before_remapping() {
    use wire_codec::{MsbBitReader, ValueDomain};

    // Plane codes 01, 10, 11, with both unit-size flags clear.
    let seq = super::tests::sequence();
    let lr = Restoration::read(&mut MsbBitReader::new(&[0x6c]), &seq).unwrap();
    assert_eq!(lr.frame_restoration_type, [3, 1, 2]);
    let plane = Lr::F.lr_type.descriptor().semantics.values.unwrap();
    assert_eq!(plane.lookup(1).unwrap().label, "RESTORE_SWITCHABLE");
    assert_eq!(plane.lookup(2).unwrap().label, "RESTORE_WIENER");
    assert_eq!(plane.lookup(3).unwrap().label, "RESTORE_SGRPROJ");
    assert!(plane.lookup(4).is_none());

    // One CDEF strength pair with both secondary codes set to 3.
    let cdef = Cdef::read(&mut MsbBitReader::new(&[0, 0xc3]), false).unwrap();
    assert_eq!((cdef.y_sec_strength[0], cdef.uv_sec_strength[0]), (4, 4));
    for field in [
        Directional::F.cdef_y_sec_strength,
        Directional::F.cdef_uv_sec_strength,
    ] {
        let table = field.descriptor().semantics.values.unwrap();
        assert_eq!(table.lookup(3).unwrap().label, "4");
        assert!(table.lookup(4).is_none());
    }
    let feature = Seg::F.feature_value.descriptor().semantics;
    assert_eq!(feature.domain, Some(ValueDomain::Contextual));
    assert!(feature.values.is_none());
}
