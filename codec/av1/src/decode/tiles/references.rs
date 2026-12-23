//! Logical reference selection and neighbor contexts (§§5.11.25, 8.3.2).
use wire_codec::WireSchema;

use super::{Leaf, Result, cdf::Model, state::Reader};

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_transient(comp_mode)]
#[wire_transient(comp_ref_type)]
#[wire_transient(uni_comp_ref)]
#[wire_transient(uni_comp_ref_p1)]
#[wire_transient(uni_comp_ref_p2)]
#[wire_transient(comp_ref)]
#[wire_transient(comp_ref_p1)]
#[wire_transient(comp_ref_p2)]
#[wire_transient(comp_bwdref)]
#[wire_transient(comp_bwdref_p1)]
#[wire_transient(single_ref_p1)]
#[wire_transient(single_ref_p2)]
#[wire_transient(single_ref_p3)]
#[wire_transient(single_ref_p4)]
#[wire_transient(single_ref_p5)]
#[wire_transient(single_ref_p6)]
struct Refs;

type Pair = [i8; 2];
type Neighbors = [Option<Pair>; 2];

impl Reader<'_> {
    pub(super) fn references(&mut self, b: &Leaf) -> Result<Pair> {
        if b.skip_mode {
            return Ok(self.h.skip_mode_frame.map(|v| v as i8));
        }
        let seg = &self.h.segmentation;
        if seg.enabled {
            let id = b.segment as usize;
            let active = seg.feature_enabled[id];
            if active[5] {
                return Ok([seg.feature_data[id][5] as i8, -1]);
            }
            if active[6] || active[7] {
                return Ok([1, -1]);
            }
        }
        let f = &Refs::F;
        let neighbors = self
            .neighbors(b.col(), b.row())
            .map(|n| n.map(|leaf| leaf.ref_frame));
        let compound = self.h.reference_select
            && b.width.min(b.height) >= 8
            && self
                .r
                .flag(f.comp_mode, Model::CompMode, mode_ctx(neighbors))?;
        let mut counts = [0; 8];
        for logical in neighbors.into_iter().flatten().flatten() {
            if logical > 0 {
                counts[logical as usize] += 1;
            }
        }
        let [_, last, last2, last3, golden, bwd, alt2, alt] = counts;
        let compare = |a: i32, b: i32| ((a - b).signum() + 1) as usize;
        let direction = compare(last + last2 + last3 + golden, bwd + alt2 + alt);
        let first = compare(last + last2, last3 + golden);
        let recent = compare(last, last2);
        let older = compare(last3, golden);
        let back = compare(bwd + alt2, alt);
        let future = compare(bwd, alt2);
        if !compound {
            let reference = if self
                .r
                .flag(f.single_ref_p1, Model::SingleRef, 6 * direction)?
            {
                if self
                    .r
                    .flag(f.single_ref_p2, Model::SingleRef, 6 * back + 1)?
                {
                    7
                } else {
                    5 + i8::from(
                        self.r
                            .flag(f.single_ref_p6, Model::SingleRef, 6 * future + 5)?,
                    )
                }
            } else if self
                .r
                .flag(f.single_ref_p3, Model::SingleRef, 6 * first + 2)?
            {
                3 + i8::from(
                    self.r
                        .flag(f.single_ref_p5, Model::SingleRef, 6 * older + 4)?,
                )
            } else {
                1 + i8::from(
                    self.r
                        .flag(f.single_ref_p4, Model::SingleRef, 6 * recent + 3)?,
                )
            };
            Ok([reference, -1])
        } else if self
            .r
            .flag(f.comp_ref_type, Model::CompRefType, type_ctx(neighbors))?
        {
            let a = if self.r.flag(f.comp_ref, Model::CompRef, 3 * first)? {
                3 + i8::from(self.r.flag(f.comp_ref_p2, Model::CompRef, 3 * older + 2)?)
            } else {
                1 + i8::from(self.r.flag(f.comp_ref_p1, Model::CompRef, 3 * recent + 1)?)
            };
            let b = if self.r.flag(f.comp_bwdref, Model::CompBwdRef, 2 * back)? {
                7
            } else {
                5 + i8::from(
                    self.r
                        .flag(f.comp_bwdref_p1, Model::CompBwdRef, 2 * future + 1)?,
                )
            };
            Ok([a, b])
        } else if self
            .r
            .flag(f.uni_comp_ref, Model::UniCompRef, 3 * direction)?
        {
            Ok([5, 7])
        } else {
            let ctx = compare(last2, last3 + golden);
            let second = if self
                .r
                .flag(f.uni_comp_ref_p1, Model::UniCompRef, 3 * ctx + 1)?
            {
                3 + i8::from(
                    self.r
                        .flag(f.uni_comp_ref_p2, Model::UniCompRef, 3 * older + 2)?,
                )
            } else {
                2
            };
            Ok([1, second])
        }
    }
}

fn mode_ctx(neighbors: Neighbors) -> usize {
    match neighbors {
        [Some(a), Some(b)] => match (a[1] > 0, b[1] > 0) {
            (false, false) => usize::from((a[0] >= 5) != (b[0] >= 5)),
            (false, true) => 2 + usize::from(a[0] == 0 || a[0] >= 5),
            (true, false) => 2 + usize::from(b[0] == 0 || b[0] >= 5),
            (true, true) => 4,
        },
        [Some(a), None] | [None, Some(a)] => {
            if a[1] > 0 {
                3
            } else {
                usize::from(a[0] >= 5)
            }
        }
        [None, None] => 1,
    }
}

fn type_ctx(neighbors: Neighbors) -> usize {
    let same = |[a, b]: Pair| (a >= 5) == (b >= 5);
    match neighbors {
        [Some(a), Some(b)] if a[0] > 0 && b[0] > 0 => {
            let aligned = usize::from(same([a[0], b[0]]));
            match (a[1] > 0, b[1] > 0) {
                (false, false) => 1 + 2 * aligned,
                (false, true) => {
                    if same(b) {
                        3 + aligned
                    } else {
                        1
                    }
                }
                (true, false) => {
                    if same(a) {
                        3 + aligned
                    } else {
                        1
                    }
                }
                (true, true) => match (same(a), same(b)) {
                    (false, false) => 0,
                    (true, true) => 3 + usize::from((a[0] == 5) == (b[0] == 5)),
                    _ => 2,
                },
            }
        }
        [Some(a), Some(b)] => [a, b]
            .into_iter()
            .find(|p| p[1] > 0)
            .map_or(2, |p| 1 + 2 * usize::from(same(p))),
        [Some(p), None] | [None, Some(p)] if p[1] > 0 => 4 * usize::from(same(p)),
        _ => 2,
    }
}
