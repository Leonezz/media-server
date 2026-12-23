//! Quantization, per-segment parameters, and in-loop filters (§5.9.11–20).

use wire_codec::{BitCursor, ScopeSpec, WireSchema};

use super::{Cdef, FrameHeader, LoopFilter, Quantization, Restoration, Segmentation};
use crate::{
    errors::Av1CodecResult,
    seq::{Av1ColorConfig, Av1SequenceHeader},
};

#[derive(WireSchema)]
#[wire(name = "quantization_params", spec = media_standards::AV1, syntax = "5.9.12")]
#[wire_transient(base_q_idx)]
#[wire_scope(delta_q_y_dc)]
#[wire_scope(delta_q_u_dc)]
#[wire_scope(delta_q_u_ac)]
#[wire_scope(delta_q_v_dc)]
#[wire_scope(delta_q_v_ac)]
#[wire_transient(delta_coded)]
#[wire_transient(delta_q)]
#[wire_transient(diff_uv_delta)]
#[wire_transient(using_qmatrix)]
#[wire_transient(qm_y)]
#[wire_transient(qm_u)]
#[wire_transient(qm_v)]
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
#[wire_transient(segmentation_enabled)]
#[wire_transient(segmentation_update_map)]
#[wire_transient(segmentation_temporal_update)]
#[wire_transient(segmentation_update_data)]
#[wire_scope(segment)]
#[wire_scope(feature)]
#[wire_transient(feature_enabled)]
#[wire_transient(feature_value)]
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
#[wire_scope(plane)]
#[wire_transient(loop_filter_level)]
#[wire_transient(loop_filter_sharpness)]
#[wire_transient(loop_filter_delta_enabled)]
#[wire_transient(loop_filter_delta_update)]
#[wire_scope(reference)]
#[wire_transient(update_ref_delta)]
#[wire_transient(loop_filter_ref_deltas)]
#[wire_scope(mode)]
#[wire_transient(update_mode_delta)]
#[wire_transient(loop_filter_mode_deltas)]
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

#[derive(WireSchema)]
#[wire(name = "cdef_params", spec = media_standards::AV1, syntax = "5.9.19")]
#[wire_transient(cdef_damping_minus_3)]
#[wire_transient(cdef_bits)]
#[wire_scope(strength)]
#[wire_transient(cdef_y_pri_strength)]
#[wire_transient(cdef_y_sec_strength)]
#[wire_transient(cdef_uv_pri_strength)]
#[wire_transient(cdef_uv_sec_strength)]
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

#[derive(WireSchema)]
#[wire(name = "lr_params", spec = media_standards::AV1, syntax = "5.9.20")]
#[wire_scope(plane)]
#[wire_transient(lr_type)]
#[wire_transient(lr_unit_shift)]
#[wire_transient(lr_unit_extra_shift)]
#[wire_transient(lr_uv_shift)]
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
