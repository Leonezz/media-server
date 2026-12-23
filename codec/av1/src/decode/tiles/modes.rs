//! Shared block prefix, segmentation and intra prediction syntax.
use wire_codec::WireSchema;

use super::{Leaf, Result, cdf::Model, state::Reader};

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_transient(segment_id)]
#[wire_transient(seg_id_predicted)]
#[wire_transient(skip_mode)]
#[wire_transient(skip)]
#[wire_transient(delta_q_abs)]
#[wire_transient(delta_q_rem_bits)]
#[wire_transient(delta_q_abs_bits)]
#[wire_transient(delta_q_sign_bit)]
#[wire_transient(delta_lf_abs)]
#[wire_transient(delta_lf_rem_bits)]
#[wire_transient(delta_lf_abs_bits)]
#[wire_transient(delta_lf_sign_bit)]
#[wire_transient(use_intrabc)]
#[wire_transient(is_inter)]
#[wire_transient(intra_frame_y_mode)]
#[wire_transient(y_mode)]
#[wire_transient(uv_mode)]
#[wire_transient(angle_delta_y)]
#[wire_transient(angle_delta_uv)]
#[wire_transient(cfl_alpha_signs)]
#[wire_transient(cfl_alpha_u)]
#[wire_transient(cfl_alpha_v)]
#[wire_transient(use_filter_intra)]
#[wire_transient(filter_intra_mode)]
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
