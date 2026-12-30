//! Logical reference selection and neighbor contexts (§§5.11.25, 8.3.2).
use wire_codec::WireSchema;

use super::{Leaf, Result, cdf::Model, state::Reader};

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.11")]
#[wire_transient(
    comp_mode,
    domain = Flag,
    doc = "Adaptive flag for inter blocks (>= 8x8) when reference_select is enabled. False selects single-reference coding and true selects compound reference coding."
)]
#[wire_transient(
    comp_ref_type,
    domain = Flag,
    doc = "Adaptive flag for compound inter blocks. False selects unidirectional compound references (uni_comp_ref*) and true selects bidirectional compound references (comp_ref* and comp_bwdref*)."
)]
#[wire_transient(
    uni_comp_ref,
    domain = Flag,
    doc = "Adaptive flag for unidirectional compound blocks. True selects [BWDREF, ALTREF] and false pairs LAST with a forward reference chosen by uni_comp_ref_p1."
)]
#[wire_transient(
    uni_comp_ref_p1,
    domain = Flag,
    doc = "Adaptive flag when uni_comp_ref is false. False selects LAST2 as the second reference ([LAST, LAST2]) and true proceeds to uni_comp_ref_p2."
)]
#[wire_transient(
    uni_comp_ref_p2,
    domain = Flag,
    doc = "Adaptive flag when uni_comp_ref_p1 is true. False selects LAST3 ([LAST, LAST3]) and true selects GOLDEN ([LAST, GOLDEN])."
)]
#[wire_transient(
    comp_ref,
    domain = Flag,
    doc = "Adaptive flag for the forward reference of a bidirectional compound block. False chooses {LAST, LAST2} via comp_ref_p1 and true chooses {LAST3, GOLDEN} via comp_ref_p2."
)]
#[wire_transient(
    comp_ref_p1,
    domain = Flag,
    doc = "Adaptive flag when comp_ref is false selecting LAST (false) or LAST2 (true) as the bidirectional forward reference."
)]
#[wire_transient(
    comp_ref_p2,
    domain = Flag,
    doc = "Adaptive flag when comp_ref is true selecting LAST3 (false) or GOLDEN (true) as the bidirectional forward reference."
)]
#[wire_transient(
    comp_bwdref,
    domain = Flag,
    doc = "Adaptive flag for the backward reference of a bidirectional compound block. True selects ALTREF and false chooses {BWDREF, ALTREF2} via comp_bwdref_p1."
)]
#[wire_transient(
    comp_bwdref_p1,
    domain = Flag,
    doc = "Adaptive flag when comp_bwdref is false selecting BWDREF (false) or ALTREF2 (true) as the bidirectional backward reference."
)]
#[wire_transient(
    single_ref_p1,
    domain = Flag,
    doc = "Adaptive root flag for single-reference selection. False selects the forward group via single_ref_p3 and true selects the backward group via single_ref_p2."
)]
#[wire_transient(
    single_ref_p2,
    domain = Flag,
    doc = "Adaptive flag when single_ref_p1 is true. True selects ALTREF and false chooses {BWDREF, ALTREF2} via single_ref_p6."
)]
#[wire_transient(
    single_ref_p3,
    domain = Flag,
    doc = "Adaptive flag when single_ref_p1 is false. False chooses {LAST, LAST2} via single_ref_p4 and true chooses {LAST3, GOLDEN} via single_ref_p5."
)]
#[wire_transient(
    single_ref_p4,
    domain = Flag,
    doc = "Adaptive flag when single_ref_p3 is false selecting LAST (false) or LAST2 (true) as the single reference."
)]
#[wire_transient(
    single_ref_p5,
    domain = Flag,
    doc = "Adaptive flag when single_ref_p3 is true selecting LAST3 (false) or GOLDEN (true) as the single reference."
)]
#[wire_transient(
    single_ref_p6,
    domain = Flag,
    doc = "Adaptive flag when single_ref_p2 is false selecting BWDREF (false) or ALTREF2 (true) as the single reference."
)]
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
