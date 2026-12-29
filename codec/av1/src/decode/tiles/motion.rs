//! Motion-vector syntax (§§5.11.26–27, 5.11.31–32) and the spatial
//! samples shared with local warp estimation (§7.10.4).
use wire_codec::WireSchema;

use super::{Leaf, Mv, Result, TileError, WarpSample, cdf::Model, stack::Stack, state::Reader};

wire_codec::value_table! {
    MvJoint, "av1.mv_joint", media_standards::AV1, "6.10.29",
    [
        (Exact(0), Assigned, "MV_JOINT_ZERO", "Both motion-vector differences are zero."),
        (Exact(1), Assigned, "MV_JOINT_HNZVZ", "Only the column difference is nonzero."),
        (Exact(2), Assigned, "MV_JOINT_HZVNZ", "Only the row difference is nonzero."),
        (Exact(3), Assigned, "MV_JOINT_HNZVNZ", "Both motion-vector differences are nonzero."),
    ]
}

wire_codec::value_table! {
    MvClass, "av1.mv_class", media_standards::AV1, "6.10.30",
    [
        (Exact(0), Assigned, "MV_CLASS_0", "Difference magnitude of 1 to 16 eighths of a luma sample."),
        (Exact(1), Assigned, "MV_CLASS_1", "Difference magnitude of 17 to 32 eighths of a luma sample."),
        (Exact(2), Assigned, "MV_CLASS_2", "Difference magnitude of 33 to 64 eighths of a luma sample."),
        (Exact(3), Assigned, "MV_CLASS_3", "Difference magnitude of 65 to 128 eighths of a luma sample."),
        (Exact(4), Assigned, "MV_CLASS_4", "Difference magnitude of 129 to 256 eighths of a luma sample."),
        (Exact(5), Assigned, "MV_CLASS_5", "Difference magnitude of 257 to 512 eighths of a luma sample."),
        (Exact(6), Assigned, "MV_CLASS_6", "Difference magnitude of 513 to 1024 eighths of a luma sample."),
        (Exact(7), Assigned, "MV_CLASS_7", "Difference magnitude of 1025 to 2048 eighths of a luma sample."),
        (Exact(8), Assigned, "MV_CLASS_8", "Difference magnitude of 2049 to 4096 eighths of a luma sample."),
        (Exact(9), Assigned, "MV_CLASS_9", "Difference magnitude of 4097 to 8192 eighths of a luma sample."),
        (Exact(10), Assigned, "MV_CLASS_10", "Difference magnitude of 8193 to 16384 eighths of a luma sample."),
    ]
}

wire_codec::value_table! {
    MotionMode, "av1.motion_mode", media_standards::AV1, "6.10.26",
    [
        (Exact(0), Assigned, "SIMPLE", "Use simple translation."),
        (Exact(1), Assigned, "OBMC", "Use overlapped block motion compensation."),
        (Exact(2), Assigned, "LOCALWARP", "Use a locally estimated warp."),
    ]
}

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_scope(
    motion_vector,
    doc = "Coded motion-vector difference group for intra block copy (index 0) or a NEWMV reference slot (index 0 or 1), containing mv_joint and nonzero mv_component scopes."
)]
#[wire_scope(
    mv_component,
    doc = "Nonzero motion-vector delta component group, indexed by axis (0 = vertical/row, 1 = horizontal/column), containing sign, class, integer, and fractional symbols."
)]
#[wire_transient(
    drl_mode,
    domain = Flag,
    doc = "Adaptive flag repeated up to twice to select the dynamic reference-MV list index. True advances to the next candidate and false keeps the current one."
)]
#[wire_transient(
    mv_joint,
    values = MvJoint,
    doc = "Adaptive symbol (0-3) indicating which motion-vector delta axes are nonzero (0 = none, 1 = horizontal, 2 = vertical, 3 = both)."
)]
#[wire_transient(
    mv_sign,
    domain = Flag,
    doc = "Adaptive sign flag for a nonzero motion-vector delta component (false = positive, true = negative)."
)]
#[wire_transient(
    mv_class,
    values = MvClass,
    doc = "Adaptive magnitude class symbol (0-10) for a motion-vector delta component. Class 0 uses mv_class0_* symbols, and class c >= 1 encodes integer offset 2^c plus c mv_bit flags."
)]
#[wire_transient(
    mv_class0_bit,
    domain = Numeric,
    doc = "Adaptive flag for a class-0 motion-vector delta giving its integer luma-sample magnitude (0 or 1) and selecting the mv_class0_fr context."
)]
#[wire_transient(
    mv_class0_fr,
    domain = Numeric,
    doc = "Adaptive symbol (0-3) for a class-0 motion-vector delta giving its quarter-pel fractional offset when integer MVs are not forced."
)]
#[wire_transient(
    mv_class0_hp,
    domain = Numeric,
    doc = "Adaptive flag for a class-0 motion-vector delta supplying the eighth-pel precision bit when allow_high_precision_mv is enabled."
)]
#[wire_transient(
    mv_bit,
    domain = Numeric,
    doc = "Adaptive flag repeated mv_class times (LSB to MSB) for class >= 1 to form the lower integer magnitude bits added to 2^mv_class."
)]
#[wire_transient(
    mv_fr,
    domain = Numeric,
    doc = "Adaptive symbol (0-3) for a class >= 1 motion-vector delta giving its quarter-pel fractional offset when integer MVs are not forced."
)]
#[wire_transient(
    mv_hp,
    domain = Numeric,
    doc = "Adaptive flag for a class >= 1 motion-vector delta supplying the eighth-pel precision bit when allow_high_precision_mv is enabled."
)]
#[wire_transient(
    use_obmc,
    domain = Flag,
    doc = "Adaptive flag for switchable single-reference inter blocks without eligible warp samples selecting simple translation (false) or OBMC (true)."
)]
#[wire_transient(
    motion_mode,
    values = MotionMode,
    doc = "Adaptive symbol for switchable single-reference inter blocks with eligible warp samples selecting simple translation (0), OBMC (1), or local warp (2)."
)]
struct Motion;

impl Reader<'_> {
    pub(super) fn intrabc(&mut self, b: &mut Leaf) -> Result<()> {
        let stack = self.motion_stack(b);
        let mut predictor = stack.get(0, 0);
        if predictor == [0, 0] {
            predictor = stack.get(1, 0);
        }
        if predictor == [0, 0] {
            let size = 4 * self.sb as i16;
            predictor = if b.row() < self.out.bounds.mi_row_start + self.sb {
                [0, -(size + 256) * 8]
            } else {
                [-size * 8, 0]
            };
        }
        self.scope(Motion::F.motion_vector, 0, |reader| {
            b.mv[0] = reader.mv(predictor, true)?;
            if !reader.valid_copy(b) {
                return Err(reader
                    .r
                    .invalid(Motion::F.mv_joint, "intra block copy source is unavailable"));
            }
            Ok(())
        })
    }

    fn valid_copy(&self, b: &Leaf) -> bool {
        let [dy, dx] = b.mv[0].map(i32::from);
        if (dy | dx) & 7 != 0 {
            return false;
        }
        let t = &self.out.bounds;
        let left = i32::from(b.x) + dx / 8;
        let top = i32::from(b.y) + dy / 8;
        let right = left + i32::from(b.width);
        let bottom = top + i32::from(b.height);
        let chroma_x = i32::from(b.chroma && b.width < 8 && self.sx != 0) * 4;
        let chroma_y = i32::from(b.chroma && b.height < 8 && self.sy != 0) * 4;
        if left - chroma_x < 4 * t.mi_col_start as i32
            || top - chroma_y < 4 * t.mi_row_start as i32
            || right > 4 * t.mi_col_end as i32
            || bottom > 4 * t.mi_row_end as i32
        {
            return false;
        }
        let row = (b.row() / self.sb) as i32;
        let col = (b.col() / 16) as i32;
        let source_row = (bottom - 1) / (self.sb as i32 * 4);
        let source_col = (right - 1) / 64;
        let per_row = (t.mi_col_end - t.mi_col_start).div_ceil(16) as i32;
        let distance = row - source_row;
        let gradient = 5 + i32::from(self.seq.tools.use_128x128_superblock);
        distance >= 0
            && source_col < col - 4 + per_row * distance
            && source_col < col - 4 + gradient * distance
    }

    pub(super) fn assign_motion(&mut self, b: &mut Leaf, stack: &Stack) -> Result<()> {
        let mode = b.modes[0];
        let near = matches!(mode, 15 | 19 | 22 | 23);
        let mut index = usize::from(near);
        if near || matches!(mode, 17 | 25) {
            for _ in 0..2 {
                if stack.len <= index + 1
                    || !self
                        .r
                        .flag(Motion::F.drl_mode, Model::DrlMode, stack.drl_ctx(index))?
                {
                    break;
                }
                index += 1;
            }
        }
        let modes = match mode {
            18 => [14, 14],
            19 => [15, 15],
            20 => [14, 17],
            21 => [17, 14],
            22 => [15, 17],
            23 => [17, 15],
            24 => [16, 16],
            25 => [17, 17],
            _ => [mode, 0],
        };
        for (i, syntax) in modes.into_iter().enumerate() {
            if syntax == 0 {
                continue;
            }
            b.mv[i] = match syntax {
                14 => stack.get(0, i),
                15 => stack.get(index, i),
                16 => stack.global[i],
                _ => {
                    let pred = stack.get(if stack.len <= 1 { 0 } else { index }, i);
                    self.scope(Motion::F.motion_vector, i, |r| r.mv(pred, false))?
                }
            };
            if b.mv[i].iter().any(|v| v.unsigned_abs() >= 16384) {
                return Err(TileError::Invalid("motion vector exceeds AV1 range"));
            }
        }
        Ok(())
    }

    fn mv(&mut self, predictor: Mv, intrabc: bool) -> Result<Mv> {
        let f = &Motion::F;
        let context = usize::from(intrabc);
        let joint = self.r.symbol(f.mv_joint, Model::MvJoint, context)?;
        let mut vector = predictor;
        for (i, value) in vector.iter_mut().enumerate() {
            if joint & (2 >> i) == 0 {
                continue;
            }
            *value = self.scope(f.mv_component, i, |reader| {
                let delta = reader.component(2 * context + i)?;
                let position = i32::from(*value) + delta;
                if position.abs() >= 16384 {
                    return Err(reader
                        .r
                        .invalid(f.mv_class, "motion vector exceeds AV1 range"));
                }
                Ok(position as i16)
            })?;
        }
        Ok(vector)
    }

    fn component(&mut self, index: usize) -> Result<i32> {
        let f = &Motion::F;
        let negative = self.r.flag(f.mv_sign, Model::MvSign, index)?;
        let class = self.r.symbol(f.mv_class, Model::MvClass, index)? as usize;
        let integer = if class == 0 {
            usize::from(self.r.flag(f.mv_class0_bit, Model::MvClass0Bit, index)?)
        } else {
            let mut value = 1 << class;
            for bit in 0..class {
                value |= usize::from(self.r.flag(f.mv_bit, Model::MvBit, 10 * index + bit)?) << bit;
            }
            value
        };
        let subpel = if self.h.force_integer_mv {
            3
        } else if class == 0 {
            self.r
                .symbol(f.mv_class0_fr, Model::MvClass0Fr, 2 * index + integer)?
        } else {
            self.r.symbol(f.mv_fr, Model::MvFr, index)?
        };
        let high = if !self.h.allow_high_precision_mv {
            true
        } else if class == 0 {
            self.r.flag(f.mv_class0_hp, Model::MvClass0Hp, index)?
        } else {
            self.r.flag(f.mv_hp, Model::MvHp, index)?
        };
        let value = 8 * integer as i32 + i32::from(subpel) * 2 + i32::from(high) + 1;
        Ok(if negative { -value } else { value })
    }

    pub(super) fn motion_mode(&mut self, b: &mut Leaf) -> Result<()> {
        if b.skip_mode
            || !self.h.is_motion_mode_switchable
            || b.width.min(b.height) < 8
            || b.ref_frame[1] >= 0
        {
            return Ok(());
        }
        let reference = b.ref_frame[0] as usize - 1;
        if !self.h.force_integer_mv && b.modes[0] == 16 && self.h.global_motion[reference].kind > 1
        {
            return Ok(());
        }
        let (x, y, w, h) = (b.col(), b.row(), b.w4(), b.h4());
        let overlap = (x..x + w).step_by(2).any(|cx| {
            self.at(cx | 1, y.wrapping_sub(1))
                .is_some_and(|n| n.ref_frame[0] > 0)
        }) || (y..y + h).step_by(2).any(|cy| {
            self.at(x.wrapping_sub(1), cy | 1)
                .is_some_and(|n| n.ref_frame[0] > 0)
        });
        if !overlap {
            return Ok(());
        }
        let mut samples = [WarpSample::default(); 8];
        let count = if self.h.force_integer_mv
            || !self.h.allow_warped_motion
            || self.frame.scaled[reference]
        {
            0
        } else {
            self.warp_samples(b, &mut samples)
        };
        if count == 0 {
            b.motion_mode = u8::from(self.r.flag(Motion::F.use_obmc, Model::UseObmc, b.size())?);
        } else {
            b.motion_mode = self
                .r
                .symbol(Motion::F.motion_mode, Model::MotionMode, b.size())?;
            if b.motion_mode == 2 {
                self.charge::<WarpSample>(count)?;
                b.warp_samples = Some(samples[..count].into());
            }
        }
        Ok(())
    }

    fn warp_samples(&self, b: &Leaf, out: &mut [WarpSample; 8]) -> usize {
        let (x, y, w, h) = (b.col(), b.row(), b.w4(), b.h4());
        let mut seen = 0;
        let mut accepted = 0;
        let mut add = |n: &Leaf| {
            if seen == 8 || n.ref_frame != [b.ref_frame[0], -1] {
                return;
            }
            seen += 1;
            let diff: u32 = n.mv[0]
                .iter()
                .zip(b.mv[0])
                .map(|(&a, c)| u32::from(a.abs_diff(c)))
                .sum();
            let valid = diff <= u32::from(b.width.max(b.height).clamp(16, 112));
            if !valid && seen > 1 {
                return;
            }
            let x = 8 * (i32::from(n.x) + i32::from(n.width) / 2 - 1);
            let y = 8 * (i32::from(n.y) + i32::from(n.height) / 2 - 1);
            out[accepted] = WarpSample {
                source: [x, y],
                reference: [x + i32::from(n.mv[0][1]), y + i32::from(n.mv[0][0])],
            };
            accepted += usize::from(valid);
        };
        let mut corner = true;
        let mut extension = true;
        for row in [true, false] {
            let extent = if row { w } else { h };
            let mut i = 0;
            while i < extent {
                let neighbor = if row {
                    self.at(x + i, y.wrapping_sub(1))
                } else {
                    self.at(x.wrapping_sub(1), y + i)
                };
                let Some(n) = neighbor else { break };
                let side = if row { n.w4() } else { n.h4() };
                if i == 0 && side >= extent {
                    let offset = (if row { x } else { y }) % side;
                    corner &= offset == 0;
                    if row {
                        extension = side <= offset + w;
                    }
                }
                add(n);
                i += side.min(extent);
            }
        }
        if corner && let Some(n) = self.at(x.wrapping_sub(1), y.wrapping_sub(1)) {
            add(n);
        }
        if extension
            && w.max(h) <= 16
            && let Some(n) = self.at(x + w, y.wrapping_sub(1))
        {
            add(n);
        }
        accepted.max(usize::from(seen > 0))
    }
}
