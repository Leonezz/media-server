//! Motion candidate construction (AV1 §7.10.2). Immediate and more distant
//! neighbors form two stable, independently ranked lists. Matching vectors
//! accumulate weight even if the stack is already full.
use std::cmp::Reverse;

use super::{Leaf, Mv, state::Reader};

const NEAR_WEIGHT: u16 = 640;

#[derive(Default, Clone, Copy)]
struct Candidate {
    pair: [Mv; 2],
    weight: u16,
}

#[derive(Default)]
pub(super) struct Stack {
    candidates: [Candidate; 8],
    pub len: usize,
    pub global: [Mv; 2],
    pub new_ctx: usize,
    pub zero_ctx: usize,
    pub ref_ctx: usize,
    has_new: bool,
}

impl Stack {
    pub fn get(&self, index: usize, list: usize) -> Mv {
        self.candidates[index].pair[list]
    }

    pub fn drl_ctx(&self, index: usize) -> usize {
        if self.candidates[index].weight < NEAR_WEIGHT {
            2
        } else {
            usize::from(self.candidates[index + 1].weight < NEAR_WEIGHT)
        }
    }

    fn add(&mut self, pair: [Mv; 2], weight: u16) {
        if let Some(entry) = self.candidates[..self.len]
            .iter_mut()
            .find(|c| c.pair == pair)
        {
            entry.weight += weight;
        } else if self.len < self.candidates.len() {
            self.candidates[self.len] = Candidate { pair, weight };
            self.len += 1;
        }
    }

    fn spatial(&mut self, reader: &Reader<'_>, b: &Leaf, n: &Leaf, weight: usize) -> bool {
        if !n.inter {
            return false;
        }
        let affine = |r: i8| r > 0 && reader.h.global_motion[r as usize - 1].kind > 1;
        if b.ref_frame[1] > 0 {
            if b.ref_frame != n.ref_frame {
                return false;
            }
            let pair = std::array::from_fn(|i| {
                if n.modes[0] == 24 && affine(b.ref_frame[i]) {
                    self.global[i]
                } else {
                    reader.lower_precision(n.mv[i])
                }
            });
            self.add(pair, weight as u16);
        } else {
            let Some(index) = n.ref_frame.iter().position(|&r| r == b.ref_frame[0]) else {
                return false;
            };
            let mv = if matches!(n.modes[0], 16 | 24)
                && n.width.min(n.height) >= 8
                && affine(b.ref_frame[0])
            {
                self.global[0]
            } else {
                reader.lower_precision(n.mv[index])
            };
            self.add([mv, [0; 2]], weight as u16);
        }
        self.has_new |= matches!(n.modes[0], 17 | 20..=23 | 25);
        true
    }

    /// Scan a row above or a column to the left. More distant scans are
    /// aligned to the odd MI in each 8x8 so that subsampled fields suffice.
    fn line(&mut self, reader: &Reader<'_>, b: &Leaf, row: bool, distance: usize) -> bool {
        let (along, across, extent) = if row {
            (b.col(), b.row(), b.w4())
        } else {
            (b.row(), b.col(), b.h4())
        };
        let far = distance > 1;
        let Some(axis) = across.checked_sub(distance - usize::from(far) * (across & 1)) else {
            return false;
        };
        let start = along | usize::from(far);
        let mut matched = false;
        let mut i = 0;
        while i < extent.min(16) {
            let candidate = if row {
                reader.at(start + i, axis)
            } else {
                reader.at(axis, start + i)
            };
            let Some(n) = candidate else { break };
            let size = if row { n.w4() } else { n.h4() };
            let step = size.min(extent).max(if extent >= 16 {
                4
            } else if far {
                2
            } else {
                1
            });
            matched |= self.spatial(reader, b, n, 2 * step);
            i += step;
        }
        matched
    }

    fn temporal(&mut self, reader: &Reader<'_>, b: &Leaf) {
        let (x, y, w, h) = (b.col(), b.row(), b.w4(), b.h4());
        let mut sample = |cx: usize, cy: usize| {
            if reader.cell(cx | 1, cy | 1).is_none() {
                return;
            }
            let first = x == cx && y == cy;
            if first {
                self.zero_ctx = 1;
            }
            let mut pair = [[0; 2]; 2];
            for (slot, &logical) in pair.iter_mut().zip(&b.ref_frame) {
                if logical <= 0 {
                    continue;
                }
                let Some(mv) = reader.frame.temporal_mv(cx, cy, logical) else {
                    return;
                };
                *slot = reader.lower_precision(mv);
            }
            if first {
                self.zero_ctx = usize::from(
                    pair.iter()
                        .flatten()
                        .zip(self.global.iter().flatten())
                        .any(|(&v, &g)| v.abs_diff(g) >= 16),
                );
            }
            self.add(pair, 2);
        };
        for dy in (0..h.min(16)).step_by(if h >= 16 { 4 } else { 2 }) {
            for dx in (0..w.min(16)).step_by(if w >= 16 { 4 } else { 2 }) {
                sample(x + dx, y + dy);
            }
        }
        if (2..16).contains(&w) && (2..16).contains(&h) {
            for (cx, cy) in [
                (x.wrapping_sub(2), y + h),
                (x + w, y + h),
                (x + w, y + h - 2),
            ] {
                if cx / 16 == x / 16 && cy / 16 == y / 16 {
                    sample(cx, cy);
                }
            }
        }
    }

    fn extra(&mut self, reader: &Reader<'_>, b: &Leaf) {
        let compound = b.ref_frame[1] > 0;
        let mut by_ref = [[[None; 2]; 2]; 2];
        let bias = |r: i8| {
            r > 0
                && reader
                    .frame
                    .distance(reader.h.ref_order_hint[r as usize - 1], reader.h.order_hint)
                    > 0
        };
        let extent = b
            .w4()
            .min(b.h4())
            .min(16)
            .min(reader.h.mi_cols - b.col())
            .min(reader.h.mi_rows - b.row());
        for row in [true, false] {
            let mut i = 0;
            while i < extent && self.len < 2 {
                let n = if row {
                    reader.at(b.col() + i, b.row().wrapping_sub(1))
                } else {
                    reader.at(b.col().wrapping_sub(1), b.row() + i)
                };
                let Some(n) = n else { break };
                i += if row { n.w4() } else { n.h4() };
                for (&reference, mv) in n.ref_frame.iter().zip(n.mv) {
                    if reference <= 0 {
                        continue;
                    }
                    let adjusted = |target| {
                        if bias(reference) == bias(target) {
                            mv
                        } else {
                            mv.map(|v| -v)
                        }
                    };
                    if compound {
                        for (list, &target) in by_ref.iter_mut().zip(&b.ref_frame) {
                            let which = usize::from(reference != target || list[0][1].is_some());
                            if let Some(slot) = list[which].iter_mut().find(|slot| slot.is_none()) {
                                *slot = Some(adjusted(target));
                            }
                        }
                    } else {
                        let vector = adjusted(b.ref_frame[0]);
                        if !self.candidates[..self.len]
                            .iter()
                            .any(|c| c.pair[0] == vector)
                        {
                            self.add([vector, [0; 2]], 2);
                        }
                    }
                }
            }
        }
        if compound {
            let mut combined = [self.global; 2];
            for (i, values) in by_ref.into_iter().enumerate() {
                for (pair, mv) in combined
                    .iter_mut()
                    .zip(values.into_iter().flatten().flatten())
                {
                    pair[i] = mv;
                }
            }
            if self.len == 1 {
                let next = usize::from(combined[0] == self.candidates[0].pair);
                self.candidates[1] = Candidate {
                    pair: combined[next],
                    weight: 2,
                };
            } else {
                for (dst, pair) in self.candidates.iter_mut().zip(combined) {
                    *dst = Candidate { pair, weight: 2 };
                }
            }
            self.len = 2;
        } else {
            // Missing single-reference entries are usable fallbacks but do
            // not increase NumMvFound or introduce a DRL decision.
            for entry in &mut self.candidates[self.len.min(2)..2] {
                entry.pair = self.global;
            }
        }
    }
}

impl Reader<'_> {
    pub(super) fn motion_stack(&self, b: &Leaf) -> Stack {
        let mut stack = Stack {
            global: b.ref_frame.map(|logical| self.global_mv(b, logical)),
            ..Stack::default()
        };
        let mut above = stack.line(self, b, true, 1);
        let mut left = stack.line(self, b, false, 1);
        if b.w4().max(b.h4()) <= 16
            && let Some(n) = self.at(b.col() + b.w4(), b.row().wrapping_sub(1))
        {
            above |= stack.spatial(self, b, n, 4);
        }
        let close = usize::from(above) + usize::from(left);
        let nearest = stack.len;
        let new = usize::from(stack.has_new);
        for c in &mut stack.candidates[..nearest] {
            c.weight += NEAR_WEIGHT;
        }
        if self.h.use_ref_frame_mvs {
            stack.temporal(self, b);
        }
        if let Some(n) = self.at(b.col().wrapping_sub(1), b.row().wrapping_sub(1)) {
            above |= stack.spatial(self, b, n, 4);
        }
        for distance in [3, 5] {
            if distance == 3 || b.h4() > 1 {
                above |= stack.line(self, b, true, distance);
            }
            if distance == 3 || b.w4() > 1 {
                left |= stack.line(self, b, false, distance);
            }
        }
        let total = usize::from(above) + usize::from(left);
        (stack.new_ctx, stack.ref_ctx) = match close {
            0 => (total.min(1), total),
            1 => (3 - new, 2 + total),
            _ => (5 - new, 5),
        };
        let (immediate, distant) = stack.candidates[..stack.len].split_at_mut(nearest);
        immediate.sort_by_key(|c| Reverse(c.weight));
        distant.sort_by_key(|c| Reverse(c.weight));
        if stack.len < 2 {
            stack.extra(self, b);
        }
        let clamp = |v: i16, start: usize, size: usize, extent: usize| {
            let min = -128 - 32 * (start + size) as i32;
            let max = 128 + 32 * (extent - start) as i32;
            i32::from(v).clamp(min, max) as i16
        };
        for entry in &mut stack.candidates[..stack.len] {
            for mv in &mut entry.pair {
                mv[0] = clamp(mv[0], b.row(), b.h4(), self.h.mi_rows);
                mv[1] = clamp(mv[1], b.col(), b.w4(), self.h.mi_cols);
            }
        }
        stack
    }

    fn lower_precision(&self, mv: Mv) -> Mv {
        if self.h.allow_high_precision_mv {
            return mv;
        }
        mv.map(|v| {
            let value = i32::from(v);
            if self.h.force_integer_mv {
                (value.signum() * ((value.abs() + 3) / 8) * 8) as i16
            } else {
                v / 2 * 2
            }
        })
    }

    fn global_mv(&self, b: &Leaf, reference: i8) -> Mv {
        if reference <= 0 {
            return [0; 2];
        }
        let model = self.h.global_motion[reference as usize - 1];
        let p = model.params.map(i64::from);
        let vector = match model.kind {
            0 => [0; 2],
            1 => [(p[0] >> 13) as i16, (p[1] >> 13) as i16],
            _ => {
                let x = i64::from(b.x) + i64::from(b.width) / 2 - 1;
                let y = i64::from(b.y) + i64::from(b.height) / 2 - 1;
                let dx = (p[2] - 65536) * x + p[3] * y + p[0];
                let dy = p[4] * x + (p[5] - 65536) * y + p[1];
                let step = if self.h.allow_high_precision_mv { 1 } else { 2 };
                [dy, dx].map(|value| {
                    let scale = 8192 * step;
                    let magnitude = (value.abs() + scale / 2) / scale * step;
                    (value.signum() * magnitude.min(32767)) as i16
                })
            }
        };
        self.lower_precision(vector)
    }
}
