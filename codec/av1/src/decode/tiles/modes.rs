//! Shared block prefix, segmentation and intra prediction syntax.
use wire_codec::WireSchema;

use super::{Leaf, Result, cdf::Model, state::Reader};

wire_codec::value_table! {
    DeltaMagnitude, "av1.delta_magnitude", media_standards::AV1, "5.11",
    [
        (Exact(0), Assigned, "Zero", "Keep the current value and omit the sign."),
        (Exact(1), Assigned, "One step", "Adjust by one step at the configured resolution."),
        (Exact(2), Assigned, "Two steps", "Adjust by two steps at the configured resolution."),
        (Exact(3), Assigned, "Escape", "Read the suffix width and extra magnitude bits."),
    ]
}

wire_codec::value_table! {
    CflSigns, "av1.cfl_alpha_signs", media_standards::AV1, "6.10.36",
    [
        (Exact(0), Assigned, "U0 V-", "Zero U scale and negative V scale."),
        (Exact(1), Assigned, "U0 V+", "Zero U scale and positive V scale."),
        (Exact(2), Assigned, "U- V0", "Negative U scale and zero V scale."),
        (Exact(3), Assigned, "U- V-", "Negative U and V scales."),
        (Exact(4), Assigned, "U- V+", "Negative U scale and positive V scale."),
        (Exact(5), Assigned, "U+ V0", "Positive U scale and zero V scale."),
        (Exact(6), Assigned, "U+ V-", "Positive U scale and negative V scale."),
        (Exact(7), Assigned, "U+ V+", "Positive U and V scales."),
    ]
}

wire_codec::value_table! {
    FilterIntraMode, "av1.filter_intra_mode", media_standards::AV1, "6.10.23",
    [
        (Exact(0), Assigned, "FILTER_DC_PRED", "Use the DC filter taps."),
        (Exact(1), Assigned, "FILTER_V_PRED", "Use the vertical filter taps."),
        (Exact(2), Assigned, "FILTER_H_PRED", "Use the horizontal filter taps."),
        (Exact(3), Assigned, "FILTER_D157_PRED", "Use the 157-degree filter taps."),
        (Exact(4), Assigned, "FILTER_PAETH_PRED", "Use the Paeth filter taps."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_transient(
    segment_id,
    domain = Contextual,
    doc = "Interleaved rank relative to the spatially predicted segment ID within the range bounded by last_active_seg_id."
)]
#[wire_transient(
    seg_id_predicted,
    domain = Flag,
    doc = "Reuses the colocated segment ID during a temporal map update. With seg_id_pre_skip the decoder reads this flag before deciding whether to skip."
)]
#[wire_transient(
    skip_mode,
    domain = Flag,
    doc = "Adaptive flag for eligible inter blocks (>= 8x8) enabling compound skip mode, which infers skip_mode_frame references, NEAREST_NEARESTMV, and no residual."
)]
#[wire_transient(
    skip,
    domain = Flag,
    doc = "Adaptive flag indicating that the coding block has no coded residual transform coefficients."
)]
#[wire_transient(
    delta_q_abs,
    values = DeltaMagnitude,
    syntax = "5.11.12",
    doc = "Adaptive symbol (0-3) for the superblock quantizer delta magnitude. 0-2 are direct step counts and 3 escapes to delta_q_rem_bits and delta_q_abs_bits."
)]
#[wire_transient(
    delta_q_rem_bits,
    domain = Numeric,
    doc = "3-bit equiprobable bypass literal decoded when delta_q_abs is 3, giving one less than the bit width (1-8) of delta_q_abs_bits."
)]
#[wire_transient(
    delta_q_abs_bits,
    domain = Numeric,
    doc = "Equiprobable bypass literal of (delta_q_rem_bits + 1) bits forming the escaped quantizer delta magnitude as value + (1 << width) + 1."
)]
#[wire_transient(
    delta_q_sign_bit,
    domain = Flag,
    doc = "Equiprobable bypass sign bit for a nonzero quantizer delta (false = positive, true = negative), applied after shifting by delta_q_res."
)]
#[wire_transient(
    delta_lf_abs,
    values = DeltaMagnitude,
    syntax = "5.11.13",
    doc = "Adaptive symbol (0-3) for a superblock loop-filter delta magnitude (once if shared, or per plane/direction with delta_lf_multi). 3 escapes to delta_lf_rem_bits."
)]
#[wire_transient(
    delta_lf_rem_bits,
    domain = Numeric,
    doc = "3-bit equiprobable bypass literal decoded when delta_lf_abs is 3, giving one less than the bit width (1-8) of delta_lf_abs_bits."
)]
#[wire_transient(
    delta_lf_abs_bits,
    domain = Numeric,
    doc = "Equiprobable bypass literal of (delta_lf_rem_bits + 1) bits forming the escaped loop-filter delta magnitude as value + (1 << width) + 1."
)]
#[wire_transient(
    delta_lf_sign_bit,
    domain = Flag,
    doc = "Equiprobable bypass sign bit for a nonzero loop-filter delta (false = positive, true = negative), applied after shifting by delta_lf_res."
)]
#[wire_transient(
    use_intrabc,
    domain = Flag,
    doc = "Enables prediction by copying a previously decoded block in the same frame when intra block copy is allowed."
)]
#[wire_transient(
    is_inter,
    domain = Flag,
    doc = "Adaptive flag in inter frames selecting inter prediction (true) or intra prediction (false) for the coding block."
)]
#[wire_transient(
    intra_frame_y_mode,
    values = crate::decode::intra::LumaPrediction,
    doc = "Adaptive symbol (0-12) selecting the luma intra prediction mode in intra frames, using above and left neighbor mode context."
)]
#[wire_transient(
    y_mode,
    values = crate::decode::intra::LumaPrediction,
    doc = "Adaptive symbol (0-12) selecting the luma intra prediction mode for an intra-coded block in an inter frame, keyed by block size group."
)]
#[wire_transient(
    uv_mode,
    values = crate::decode::intra::ChromaPrediction,
    doc = "Adaptive symbol selecting the chroma intra prediction mode (0-12, plus 13 for Chroma from Luma when block dimensions allow CfL)."
)]
#[wire_transient(
    angle_delta_y,
    domain = Numeric,
    doc = "Luma angle adjustment in three-degree steps after subtracting 3. Directional modes omit it for 4x4, 4x8 and 8x4 blocks."
)]
#[wire_transient(
    angle_delta_uv,
    domain = Numeric,
    doc = "Chroma angle adjustment in three-degree steps after subtracting 3. Directional modes omit it for 4x4, 4x8 and 8x4 blocks."
)]
#[wire_transient(
    cfl_alpha_signs,
    values = CflSigns,
    doc = "Adaptive symbol (0-7) jointly encoding nonzero-pair CfL signs for U and V via (symbol + 1) in base 3 (0 = zero, 1 = negative, 2 = positive). Nonzero signs trigger cfl_alpha_u/v."
)]
#[wire_transient(
    cfl_alpha_u,
    domain = Numeric,
    doc = "Adaptive symbol (0-15, representing magnitude 1-16 in eighths) for the U-plane CfL alpha scaling factor when U sign is nonzero."
)]
#[wire_transient(
    cfl_alpha_v,
    domain = Numeric,
    doc = "Adaptive symbol (0-15, representing magnitude 1-16 in eighths) for the V-plane CfL alpha scaling factor when V sign is nonzero."
)]
#[wire_transient(
    use_filter_intra,
    domain = Flag,
    doc = "Adaptive flag for DC luma intra blocks (<= 32x32 without luma palette) enabling filter-intra prediction and signaling filter_intra_mode."
)]
#[wire_transient(
    filter_intra_mode,
    values = FilterIntraMode,
    doc = "Adaptive symbol (0-4) selecting the filter-intra tap preset when use_filter_intra is true."
)]
struct Mode;

impl Reader<'_> {
    pub(super) fn read_modes(&mut self, b: &mut Leaf) -> Result<bool> {
        let f = &Mode::F;
        let intra = self.h.is_intra();
        let seg = &self.h.segmentation;
        let mut predicted = false;
        if seg.enabled && (seg.seg_id_pre_skip || (!intra && !seg.update_map)) {
            predicted = self.segment(b)?;
        }
        let [left, above] = self.neighbors(b.col(), b.row());
        let skip_mode_ctx = usize::from(left.is_some_and(|n| n.skip_mode))
            + usize::from(above.is_some_and(|n| n.skip_mode));
        let skip_ctx =
            usize::from(left.is_some_and(|n| n.skip)) + usize::from(above.is_some_and(|n| n.skip));
        let enabled = seg.feature_enabled[b.segment as usize];
        if !intra
            && self.h.skip_mode_present
            && b.width >= 8
            && b.height >= 8
            && !(seg.enabled && (enabled[5] || enabled[6] || enabled[7]))
        {
            b.skip_mode = self.r.flag(f.skip_mode, Model::SkipMode, skip_mode_ctx)?;
        }
        b.skip = b.skip_mode
            || (seg.enabled && seg.seg_id_pre_skip && enabled[6])
            || self.r.flag(f.skip, Model::Skip, skip_ctx)?;
        if seg.enabled && !seg.seg_id_pre_skip && (intra || seg.update_map) {
            predicted = self.segment(b)?;
        }
        b.lossless = self.h.lossless[b.segment as usize];
        self.read_cdef(b)?;
        self.deltas(b)?;
        b.qindex = seg.qindex(b.segment as usize, self.qindex);
        b.delta_lf = self.delta_lf;
        if intra {
            b.intrabc = self.h.allow_intrabc && self.r.flag(f.use_intrabc, Model::Intrabc, 0)?;
            b.inter = b.intrabc;
        } else {
            b.inter = self.is_inter(b)?;
        }
        if b.intrabc {
            b.interp_filter = [3; 2];
            self.intrabc(b)?;
        } else if b.inter {
            b.mv_precision = if self.h.force_integer_mv {
                0
            } else {
                2 + self.h.allow_high_precision_mv as u8
            };
            self.inter(b)?;
        } else {
            self.intra(b)?;
        }
        Ok(predicted)
    }

    fn segment(&mut self, b: &mut Leaf) -> Result<bool> {
        let f = &Mode::F;
        let seg = &self.h.segmentation;
        let (x, y) = (b.col(), b.row());
        if !self.h.is_intra() {
            if !seg.update_map {
                b.segment = self.frame.previous_segment(b);
                return Ok(false);
            }
            if !b.skip && seg.temporal_update {
                let predicted = |p: Option<super::state::Cell>| {
                    usize::from(p.is_some_and(|c| c.segment_predicted))
                };
                let context = predicted(self.cell(x.wrapping_sub(1), y))
                    + predicted(self.cell(x, y.wrapping_sub(1)));
                if self
                    .r
                    .flag(f.seg_id_predicted, Model::SegmentIdPredicted, context)?
                {
                    b.segment = self.frame.previous_segment(b);
                    return Ok(true);
                }
            }
        }
        let [left, above] = self.neighbors(x, y).map(|n| n.map(|leaf| leaf.segment));
        let diagonal = self
            .at(x.wrapping_sub(1), y.wrapping_sub(1))
            .map(|leaf| leaf.segment);
        let base = if diagonal == above {
            above.or(left)
        } else {
            left.or(above)
        }
        .unwrap_or(0);
        if b.skip {
            b.segment = base;
        } else {
            let context = if diagonal.is_none() {
                0
            } else if diagonal == above && diagonal == left {
                2
            } else {
                usize::from(diagonal == above || diagonal == left || above == left)
            };
            let code = self.r.symbol(f.segment_id, Model::SegmentId, context)?;
            let count = seg.last_active_seg_id + 1;
            if code >= count || base >= count {
                return Err(self
                    .r
                    .invalid(f.segment_id, "segment id exceeds active range"));
            }
            b.segment = deinterleave(code, base, count);
        }
        Ok(false)
    }

    fn is_inter(&mut self, b: &Leaf) -> Result<bool> {
        if b.skip_mode {
            return Ok(true);
        }
        let seg = &self.h.segmentation;
        let id = b.segment as usize;
        if seg.enabled && seg.feature_enabled[id][5] {
            return Ok(seg.feature_data[id][5] != 0);
        }
        if seg.enabled && seg.feature_enabled[id][7] {
            return Ok(true);
        }
        let neighbors = self.neighbors(b.col(), b.row());
        let count = neighbors.iter().flatten().count();
        let intra = neighbors
            .iter()
            .flatten()
            .filter(|n| n.ref_frame[0] <= 0)
            .count();
        let context = match (count, intra) {
            (2, 2) => 3,
            (1, 1) => 2,
            _ => intra,
        };
        self.r.flag(Mode::F.is_inter, Model::IsInter, context)
    }

    fn deltas(&mut self, b: &Leaf) -> Result<()> {
        if !std::mem::take(&mut self.read_deltas)
            || (b.skip && b.w4() == self.sb && b.h4() == self.sb)
        {
            return Ok(());
        }
        let delta = self.delta(Model::DeltaQ, 0)?;
        if delta != 0 {
            self.qindex =
                (i32::from(self.qindex) + (delta << self.h.delta_q_res)).clamp(1, 255) as u8;
        }
        if self.h.delta_lf_present {
            let multi = self.h.delta_lf_multi;
            let count = if multi { self.planes + 1 } else { 1 };
            for i in 0..count {
                let delta = self.delta(Model::DeltaLf, i + usize::from(multi))?;
                self.delta_lf[i] = (i32::from(self.delta_lf[i]) + (delta << self.h.delta_lf_res))
                    .clamp(-63, 63) as i8;
            }
            if !multi {
                self.delta_lf = [self.delta_lf[0]; 4];
            }
        }
        Ok(())
    }

    fn delta(&mut self, model: Model, index: usize) -> Result<i32> {
        let f = &Mode::F;
        let [abs, rem, suffix, sign] = if model == Model::DeltaQ {
            [
                f.delta_q_abs,
                f.delta_q_rem_bits,
                f.delta_q_abs_bits,
                f.delta_q_sign_bit,
            ]
        } else {
            [
                f.delta_lf_abs,
                f.delta_lf_rem_bits,
                f.delta_lf_abs_bits,
                f.delta_lf_sign_bit,
            ]
        };
        let mut value = i32::from(self.r.symbol(abs, model, index)?);
        if value == 3 {
            let width = self.r.literal(rem, 3)? as usize + 1;
            value = self.r.literal(suffix, width)? as i32 + (1 << width) + 1;
        }
        if value != 0 && self.r.bit(sign)? {
            value = -value;
        }
        Ok(value)
    }

    fn intra(&mut self, b: &mut Leaf) -> Result<()> {
        let f = &Mode::F;
        b.modes[0] = if self.h.is_intra() {
            const CONTEXT: [usize; 13] = [0, 1, 2, 3, 4, 4, 4, 4, 3, 0, 1, 2, 0];
            let [left, above] = self
                .neighbors(b.col(), b.row())
                .map(|leaf| leaf.map_or(0, |n| CONTEXT[n.modes[0] as usize]));
            self.r.symbol(
                f.intra_frame_y_mode,
                Model::IntraFrameYMode,
                above * 5 + left,
            )?
        } else {
            self.r.symbol(f.y_mode, Model::YMode, b.size_group())?
        };
        b.angles[0] = self.angle(b, 0)?;
        if b.chroma {
            let allowed = if b.lossless {
                b.w4() >> self.sx <= 1 && b.h4() >> self.sy <= 1
            } else {
                b.width.max(b.height) <= 32
            };
            let table = if allowed {
                Model::UvModeCflAllowed
            } else {
                Model::UvModeCflNotAllowed
            };
            b.modes[1] = self.r.symbol(f.uv_mode, table, b.modes[0] as usize)?;
            if b.modes[1] == 13 {
                let pair = self.r.symbol(f.cfl_alpha_signs, Model::CflSign, 0)? as usize + 1;
                let signs = [pair / 3, pair % 3];
                for i in 0..2 {
                    if signs[i] == 0 {
                        continue;
                    }
                    let context = 3 * (signs[i] - 1) + signs[1 - i];
                    let field = [f.cfl_alpha_u, f.cfl_alpha_v][i];
                    let value = 1 + self.r.symbol(field, Model::CflAlpha, context)? as i8;
                    b.cfl[i] = if signs[i] == 1 { -value } else { value };
                }
            }
            b.angles[1] = self.angle(b, 1)?;
        }
        if b.size() >= 3 && b.width.max(b.height) <= 64 && self.h.allow_screen_content_tools {
            self.palette_mode(b)?;
        }
        if self.seq.tools.enable_filter_intra
            && b.modes[0] == 0
            && b.palette[0] == 0
            && b.width.max(b.height) <= 32
            && self
                .r
                .flag(f.use_filter_intra, Model::FilterIntra, b.size())?
        {
            b.filter_intra = Some(
                self.r
                    .symbol(f.filter_intra_mode, Model::FilterIntraMode, 0)?,
            );
        }
        if b.palette_data.is_some() {
            self.palette_tokens(b)?;
        }
        Ok(())
    }

    fn angle(&mut self, b: &Leaf, plane: usize) -> Result<i8> {
        let mode = b.modes[plane];
        if b.size() < 3 || !(1..=8).contains(&mode) {
            return Ok(0);
        }
        let field = [Mode::F.angle_delta_y, Mode::F.angle_delta_uv][plane];
        Ok(self
            .r
            .symbol(field, Model::AngleDelta, (mode - 1) as usize)? as i8
            - 3)
    }
}

/// De-interleave around a predicted segment, alternating above then below.
/// Once one side runs out of ids the remaining codes are contiguous.
fn deinterleave(code: u8, base: u8, count: u8) -> u8 {
    let upper = count - 1 - base;
    if code > 2 * base.min(upper) {
        if base < upper { code } else { count - 1 - code }
    } else if code % 2 == 1 {
        base + code.div_ceil(2)
    } else {
        base - code / 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_ids_permute_the_active_set() {
        for n in 1..=8 {
            for base in 0..n {
                let mut ids: Vec<_> = (0..n).map(|code| deinterleave(code, base, n)).collect();
                assert_eq!(ids[0], base);
                ids.sort_unstable();
                assert_eq!(ids, (0..n).collect::<Vec<_>>());
            }
        }
    }
}
