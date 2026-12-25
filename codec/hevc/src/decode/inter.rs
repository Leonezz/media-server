//! Inter partition syntax and motion-vector prediction (§8.5.3.2).

use super::{
    Cabac, DecodeError, Frame, Mode, Motion, Rect, Result, Syntax,
    trace::{Candidate, CandidateSource, Decision, Prediction, Predictor, Temporal},
};
use crate::slice::SliceType;

// §8.5.3.2. Round the chosen predictor down before adding a whole-sample
// difference. Candidate ordering and duplicate removal use full precision.
// Motion fields always retain quarter-sample units and wrap to 16 bits.
fn derive_mv(predictor: [i16; 2], difference: [i32; 2], integer: bool) -> [i16; 2] {
    let shift = if integer { 2 } else { 0 };
    std::array::from_fn(|i| {
        (predictor[i] >> shift)
            .wrapping_add(difference[i] as i16)
            .wrapping_shl(shift)
    })
}

// §8.5.3.2.1, (8-104)–(8-106). A fractional chroma tap
// extends a copy by two luma samples on each affected side.
fn check_copy(
    cu: Rect,
    area: Rect,
    sub_block: (usize, usize),
    mv: [i16; 2],
    chroma: Option<super::frame::Grid>,
    log: u8,
    available: impl Fn(isize, isize) -> bool,
) -> Result<()> {
    let [dx, dy] = mv.map(|v| isize::from(v >> 2));
    let (ox, oy) = chroma.map_or((0, 0), |grid| {
        let pad = |v: isize, shift: usize| if shift != 0 && v & 1 != 0 { 2isize } else { 0 };
        (pad(dx, grid.x), pad(dy, grid.y))
    });
    let x = area.x as isize + dx;
    let y = area.y as isize + dy;
    let right = x + area.width as isize - 1 + ox;
    let bottom = y + area.height as isize - 1 + oy;
    // Both corners must belong to completed coding units in this
    // tile and independent slice. Never read from the current CU.
    if !available(x - ox, y - oy)
        || !available(right, bottom)
        || (right >= cu.x as isize && bottom >= cu.y as isize)
    {
        return Err(DecodeError::Invalid(
            "unavailable HEVC block-copy reference",
        ));
    }
    let col = (x + sub_block.0 as isize - 1 + ox) >> log;
    let row = (y + sub_block.1 as isize - 1 + oy) >> log;
    if col + row > ((cu.x >> log) + (cu.y >> log)) as isize {
        return Err(DecodeError::Invalid(
            "HEVC block copy crosses wavefront boundary",
        ));
    }
    Ok(())
}

type Pair = [Option<Motion>; 2];
type SpatialPrediction = (CandidateSource, [i16; 2]);
type Neighbors = [Option<Pair>; 5];
const NAMES: [&str; 5] = ["A0", "A1", "B0", "B1", "B2"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Partition {
    Full,
    Quarters,
    Horizontal(usize),
    Vertical(usize),
}

impl Partition {
    fn read(c: &mut Cabac<'_>, n: usize, min: bool, amp: bool) -> Result<Self> {
        if c.part_mode(0)? {
            return Ok(Self::Full);
        }
        let horizontal = c.part_mode(1)?;
        if min && !horizontal && n != 8 && !c.part_mode(2)? {
            return Ok(Self::Quarters);
        }
        let quarters = if !min && amp && !c.part_mode(3)? {
            if c.bypass(Syntax::F.part_mode_suffix)? {
                3
            } else {
                1
            }
        } else {
            2
        };
        Ok(if horizontal {
            Self::Horizontal(quarters)
        } else {
            Self::Vertical(quarters)
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::Full => "2N×2N",
            Self::Quarters => "N×N",
            Self::Horizontal(1) => "2N×nU",
            Self::Horizontal(3) => "2N×nD",
            Self::Horizontal(_) => "2N×N",
            Self::Vertical(1) => "nL×2N",
            Self::Vertical(3) => "nR×2N",
            Self::Vertical(_) => "N×2N",
        }
    }

    fn count(self) -> usize {
        match self {
            Self::Full => 1,
            Self::Quarters => 4,
            _ => 2,
        }
    }

    /// (8-86), (8-87). Parallel decoding limits use the nominal
    /// sub-block size, even for asymmetric motion partitions.
    fn sub_block(self, n: usize) -> (usize, usize) {
        let w = if matches!(self, Self::Full | Self::Horizontal(2)) {
            n
        } else {
            n / 2
        };
        let h = if matches!(self, Self::Full | Self::Vertical(2)) {
            n
        } else {
            n / 2
        };
        (w, h)
    }

    fn area(self, cu: Rect, index: usize) -> Rect {
        let n = cu.width;
        match self {
            Self::Full => cu,
            Self::Quarters => Rect::square(
                cu.x + (index & 1) * n / 2,
                cu.y + (index >> 1) * n / 2,
                n / 2,
            ),
            Self::Horizontal(k) => {
                let first = n * k / 4;
                Rect {
                    y: cu.y + first * index,
                    height: if index == 0 { first } else { n - first },
                    ..cu
                }
            }
            Self::Vertical(k) => {
                let first = n * k / 4;
                Rect {
                    x: cu.x + first * index,
                    width: if index == 0 { first } else { n - first },
                    ..cu
                }
            }
        }
    }
}

fn ref_idx(c: &mut Cabac<'_>, list: usize, count: usize) -> Result<usize> {
    let mut index = 0;
    while index + 1 < count {
        let next = if index >= 2 {
            c.bypass(Syntax::F.ref_idx_suffix)?
        } else if list == 0 {
            c.ref_idx_l0(index)?
        } else {
            c.ref_idx_l1(index)?
        };
        if !next {
            break;
        }
        index += 1;
    }
    Ok(index)
}

fn difference(c: &mut Cabac<'_>) -> Result<[i32; 2]> {
    let mut diff = [
        i32::from(c.abs_mvd_greater0_flag(0)?),
        i32::from(c.abs_mvd_greater0_flag(0)?),
    ];
    for v in &mut diff {
        if *v != 0 && c.abs_mvd_greater1_flag()? {
            *v = 2;
        }
    }
    for v in &mut diff {
        if *v == 2 {
            *v += c.exp_golomb(Syntax::F.abs_mvd_minus2, 1)? as i32;
        }
        if *v != 0 && c.bypass(Syntax::F.mvd_sign_flag)? {
            *v = -*v;
        }
        if i16::try_from(*v).is_err() {
            return Err(DecodeError::Invalid("motion vector difference"));
        }
    }
    Ok(diff)
}

fn scale(
    mv: [i16; 2],
    source: i64,
    target: i64,
    long: bool,
) -> Result<([i16; 2], Option<[i32; 3]>)> {
    if long || source == target {
        return Ok((mv, None));
    }
    let td = source.clamp(-128, 127) as i32;
    let tb = target.clamp(-128, 127) as i32;
    if td == 0 {
        return Err(DecodeError::Invalid("zero motion reference distance"));
    }
    let reciprocal = (16384 + (td.abs() >> 1)) / td;
    let factor = ((tb * reciprocal + 32) >> 6).clamp(-4096, 4095);
    let scaled = mv.map(|v| {
        let product = factor * i32::from(v);
        let value = product.signum() * ((product.abs() + 127) >> 8);
        value.clamp(-32768, 32767) as i16
    });
    Ok((scaled, Some([td, tb, factor])))
}

impl Frame<'_, '_> {
    pub(super) fn inter(
        &mut self,
        c: &mut Cabac<'_>,
        cu: Rect,
        skip: bool,
    ) -> Result<(bool, bool)> {
        let min = cu.width == 1 << self.sps.min_cb_log2;
        let part = if skip {
            Partition::Full
        } else {
            Partition::read(c, cu.width, min, self.sps.amp_enabled_flag)?
        };
        let mut full_merge = false;
        for index in 0..part.count() {
            let area = part.area(cu, index);
            let observe = self.watch.as_ref().is_some_and(|w| area.contains(w.point));
            let (motion, decision, temporal) = c.group(Syntax::F.prediction_unit, index, |c| {
                let mut temporal = Vec::new();
                let traces = observe.then_some(&mut temporal);
                let (motion, decision) = if skip || c.merge_flag(0)? {
                    full_merge = part == Partition::Full;
                    let max = usize::from(self.coding.max_merge);
                    let selected = if max > 1 && c.merge_idx(0)? {
                        1 + c.unary(Syntax::F.merge_idx_suffix, max - 2)?
                    } else {
                        0
                    };
                    self.merge(cu, part, index, selected, traces)?
                } else {
                    self.amvp(c, cu, area, part.sub_block(cu.width), traces)?
                };
                Ok((motion, decision, temporal))
            })?;
            for (list, m) in motion.iter().enumerate() {
                if let Some(m) = m
                    && self.current(list, usize::from(m.index))
                {
                    check_copy(
                        cu,
                        area,
                        part.sub_block(cu.width),
                        m.mv,
                        self.image.has_chroma().then(|| self.image.grid(1)),
                        self.sps.ctb_log2,
                        |x, y| self.available(x, y).is_some_and(|cell| cell.ready != 0),
                    )?;
                }
            }
            let weights = self.coding.weights.as_ref().map(|table| {
                std::array::from_fn(|i| motion[i].map(|m| table[i][usize::from(m.index)]))
            });
            if let Some(w) = &mut self.watch
                && observe
            {
                w.observer.prediction(Prediction {
                    rect: area,
                    partition: part.name(),
                    index,
                    decision,
                    motion,
                    weights,
                    temporal,
                });
            }
            self.compensate(area, motion, weights)?;
            self.map
                .prediction(area, if skip { Mode::Skip } else { Mode::Inter }, motion);
        }
        Ok((part != Partition::Full, full_merge))
    }

    // §8.5.3.2.1. The 8×8 bi-prediction restriction applies equally
    // to merge and explicit prediction. A single integer vector suffices.
    fn suppress_bi(&self, motion: Pair, sub_block: (usize, usize)) -> bool {
        let [Some(a), Some(b)] = motion else {
            return false;
        };
        sub_block == (8, 8)
            && self.pps.two_versions(self.sps)
            && [a, b].iter().all(|m| m.mv.iter().any(|v| v & 3 != 0))
            && (a.mv != b.mv
                || self.slice().lists[0][usize::from(a.index)]
                    != self.slice().lists[1][usize::from(b.index)])
    }

    fn neighbors(&self, area: Rect, merge: bool) -> Neighbors {
        let (x, y) = (area.x as isize, area.y as isize);
        let (right, bottom) = (x + area.width as isize, y + area.height as isize);
        let log = self.pps.log2_parallel_merge_level_minus2 + 2;
        [
            (x - 1, bottom),
            (x - 1, bottom - 1),
            (right, y - 1),
            (right - 1, y - 1),
            (x - 1, y - 1),
        ]
        .map(|(u, v)| {
            if merge && x >> log == u >> log && y >> log == v >> log {
                return None;
            }
            let motion = self.available(u, v)?.motion;
            // Only completed PUs have vectors, including earlier partitions
            // in this same CU. The not-yet-written bottom-left quarter is
            // unavailable to the second quarter per §6.4.2.
            (motion != [None; 2]).then_some(motion)
        })
    }

    fn merge(
        &self,
        cu: Rect,
        part: Partition,
        index: usize,
        selected: usize,
        mut traces: Option<&mut Vec<Temporal>>,
    ) -> Result<(Pair, Decision)> {
        let original = part.area(cu, index);
        let shared = self.pps.log2_parallel_merge_level_minus2 > 0 && cu.width == 8;
        let area = if shared { cu } else { original };
        let mut spatial = self.neighbors(area, true);
        if !shared && index == 1 {
            match part {
                Partition::Horizontal(_) => spatial[3] = None,
                Partition::Vertical(_) => spatial[1] = None,
                _ => {}
            }
        }
        let max = usize::from(self.coding.max_merge);
        let mut items = [Candidate {
            source: CandidateSource::Zero,
            motion: [None; 2],
        }; 5];
        let mut count = 0;
        for i in [1, 3, 2, 0, 4] {
            if count == max || count == 4 {
                break;
            }
            let Some(pair) = spatial[i] else {
                continue;
            };
            let duplicate = match i {
                3 | 0 => spatial[1] == Some(pair),
                2 => spatial[3] == Some(pair),
                4 => spatial[1] == Some(pair) || spatial[3] == Some(pair),
                _ => false,
            };
            if !duplicate {
                items[count] = Candidate {
                    source: CandidateSource::Neighbor(NAMES[i]),
                    motion: pair,
                };
                count += 1;
            }
        }
        let bi = self.slice().slice_type == SliceType::B;
        if count < max {
            let mut pair = [None; 2];
            for (list, m) in pair.iter_mut().enumerate().take(if bi { 2 } else { 1 }) {
                *m = self
                    .temporal(area, list, 0, traces.as_deref_mut())?
                    .map(|mv| Motion { index: 0, mv });
            }
            if pair != [None; 2] {
                items[count] = Candidate {
                    source: CandidateSource::Temporal,
                    motion: pair,
                };
                count += 1;
            }
        }
        let lists = &self.slice().lists;
        if bi && count < max {
            let originals = count;
            // Table 8-7 pairs each new candidate with its predecessors.
            'pairs: for high in 1..originals {
                for low in 0..high {
                    for (i, j) in [(low, high), (high, low)] {
                        let (Some(a), Some(b)) = (items[i].motion[0], items[j].motion[1]) else {
                            continue;
                        };
                        if lists[0][usize::from(a.index)] == lists[1][usize::from(b.index)]
                            && a.mv == b.mv
                        {
                            continue;
                        }
                        items[count] = Candidate {
                            source: CandidateSource::Pair(i, j),
                            motion: [Some(a), Some(b)],
                        };
                        count += 1;
                        if count == max {
                            break 'pairs;
                        }
                    }
                }
            }
        }
        let slots = if bi {
            lists[0].len().min(lists[1].len())
        } else {
            lists[0].len()
        };
        for (i, item) in items[count..max].iter_mut().enumerate() {
            let zero = Motion {
                index: if i < slots { i as u8 } else { 0 },
                mv: [0; 2],
            };
            item.motion = [Some(zero), bi.then_some(zero)];
        }
        let mut motion = items[selected].motion;
        let integer_mv = std::array::from_fn(|i| {
            self.coding.integer_mv
                || motion[i].is_some_and(|m| self.current(i, usize::from(m.index)))
        });
        for (component, integer) in motion.iter_mut().zip(integer_mv) {
            if let Some(m) = component
                && integer
            {
                m.mv = derive_mv(m.mv, [0; 2], true);
            }
        }
        let suppressed_l1 = (original.width + original.height == 12
            && motion.iter().all(Option::is_some))
            || self.suppress_bi(motion, part.sub_block(cu.width));
        if suppressed_l1 {
            motion[1] = None;
        }
        let candidates = if traces.is_some() {
            items[..max].to_vec()
        } else {
            Vec::new()
        };
        Ok((
            motion,
            Decision::Merge {
                selected,
                candidates,
                suppressed_l1,
                integer_mv,
            },
        ))
    }

    fn amvp(
        &self,
        c: &mut Cabac<'_>,
        cu: Rect,
        area: Rect,
        sub_block: (usize, usize),
        mut traces: Option<&mut Vec<Temporal>>,
    ) -> Result<(Pair, Decision)> {
        let ty = self.slice().slice_type;
        let depth = usize::from(self.sps.ctb_log2) - cu.width.ilog2() as usize;
        let use_lists = if ty == SliceType::P {
            [true, false]
        } else if area.width + area.height != 12 && c.inter_pred_idc(depth)? {
            [true, true]
        } else if c.inter_pred_idc(4)? {
            [false, true]
        } else {
            [true, false]
        };
        let neighbors = self.neighbors(area, false);
        let mut pair = [None; 2];
        let mut predictors = [None; 2];
        for list in 0..2 {
            if !use_lists[list] {
                continue;
            }
            let idx = ref_idx(c, list, self.slice().lists[list].len())?;
            let inferred_zero = list == 1 && self.coding.mvd_l1_zero && use_lists[0];
            let mvd = if inferred_zero {
                [0; 2]
            } else {
                difference(c)?
            };
            let selected = usize::from(if list == 0 {
                c.mvp_l0_flag(0)?
            } else {
                c.mvp_l1_flag()?
            });
            let mut candidates = [(CandidateSource::Zero, [0; 2]); 2];
            let mut count = 0;
            for pred in self
                .spatial_predictors(&neighbors, list, idx)?
                .into_iter()
                .flatten()
            {
                if count == 0 || candidates[0].1 != pred.1 {
                    candidates[count] = pred;
                    count += 1;
                }
            }
            if count < 2
                && let Some(mv) = self.temporal(area, list, idx, traces.as_deref_mut())?
            {
                candidates[count] = (CandidateSource::Temporal, mv);
            }
            let integer_mv = self.coding.integer_mv || self.current(list, idx);
            let mv = derive_mv(candidates[selected].1, mvd, integer_mv);
            pair[list] = Some(Motion {
                index: idx as u8,
                mv,
            });
            predictors[list] = Some(Predictor {
                candidates,
                selected,
                mvd,
                integer_mv,
                inferred_zero,
            });
        }
        let suppressed_l1 = self.suppress_bi(pair, sub_block);
        if suppressed_l1 {
            pair[1] = None;
        }
        Ok((
            pair,
            Decision::Amvp {
                lists: predictors,
                suppressed_l1,
            },
        ))
    }

    fn spatial_predictors(
        &self,
        neighbors: &Neighbors,
        list: usize,
        index: usize,
    ) -> Result<[Option<SpatialPrediction>; 2]> {
        let target = self.reference(self.segment, list, index)?;
        let long = target.long_term();
        let candidate = |positions: &[usize], scaled: bool| -> Result<Option<SpatialPrediction>> {
            for &i in positions {
                let Some(pair) = neighbors[i] else {
                    continue;
                };
                for which in [list, 1 - list] {
                    let Some(m) = pair[which] else {
                        continue;
                    };
                    let r = self.reference(self.segment, which, usize::from(m.index))?;
                    if (!scaled && r.poc() != target.poc()) || (scaled && r.long_term() != long) {
                        continue;
                    }
                    let (mv, _) = scale(
                        m.mv,
                        self.picture.poc - r.poc(),
                        self.picture.poc - target.poc(),
                        long,
                    )?;
                    return Ok(Some((CandidateSource::Neighbor(NAMES[i]), mv)));
                }
            }
            Ok(None)
        };
        let left = &[0, 1];
        let above = &[2, 3, 4];
        let b = candidate(above, false)?;
        if neighbors[0].is_none() && neighbors[1].is_none() {
            Ok([b, candidate(above, true)?])
        } else {
            let a = match candidate(left, false)? {
                Some(m) => Some(m),
                None => candidate(left, true)?,
            };
            Ok([a, b])
        }
    }

    fn temporal(
        &self,
        area: Rect,
        destination: usize,
        index: usize,
        mut traces: Option<&mut Vec<Temporal>>,
    ) -> Result<Option<[i16; 2]>> {
        let Some((list, col_index)) = self.coding.collocated else {
            return Ok(None);
        };
        let super::PredictionRef::Stored { picture: col, .. } =
            self.reference(self.segment, list, col_index)?
        else {
            return Err(DecodeError::Invalid(
                "current picture cannot supply temporal motion",
            ));
        };
        let target = self.reference(self.segment, destination, index)?;
        let long = target.long_term();
        let low_delay = self.slice().lists.iter().flatten().flatten().all(|id| {
            *id == self.id
                || self
                    .references
                    .iter()
                    .any(|r| r.id == *id && r.poc <= self.picture.poc)
        });
        let center = (area.x + area.width / 2, area.y + area.height / 2);
        let br = (area.x + area.width, area.y + area.height);
        let use_br = area.y >> self.sps.ctb_log2 == br.1 >> self.sps.ctb_log2
            && br.0 < self.image.width
            && br.1 < self.image.height;
        for (x, y) in use_br.then_some(br).into_iter().chain([center]) {
            let position = (x & !15, y & !15);
            let pair = col.motion[(y / 16) * col.image.width.div_ceil(16) + x / 16];
            let source = match pair {
                [None, None] => continue,
                [None, Some(_)] => 1,
                [Some(_), None] => 0,
                _ if low_delay => destination,
                _ => 1 - list,
            };
            let Some(v) = pair[source] else {
                continue;
            };
            if v.long_term != long {
                continue;
            }
            let (predictor, terms) = scale(
                v.motion.mv,
                col.poc - v.poc,
                self.picture.poc - target.poc(),
                long,
            )?;
            if let Some(records) = traces.as_mut() {
                records.push(Temporal {
                    list,
                    index: col_index,
                    position,
                    vector: (source, v.motion),
                    reference_poc: v.poc,
                    scale: terms,
                    destination,
                    predictor,
                });
            }
            return Ok(Some(predictor));
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::super::frame::Grid;
    use super::{Partition, Rect, check_copy, derive_mv};

    #[test]
    fn copy_requires_both_completed_corners_including_fractional_chroma() {
        let cu = Rect::square(16, 16, 8);
        let copy = |x: i16, y: i16, grid| {
            check_copy(cu, cu, (8, 8), [x * 4, y * 4], grid, 6, |x, y| {
                (0..64).contains(&x) && (0..64).contains(&y)
            })
        };
        let y420 = Some(Grid { x: 1, y: 1 });
        let y422 = Some(Grid { x: 1, y: 0 });
        let y444 = Some(Grid { x: 0, y: 0 });
        assert!(copy(-8, 0, y420).is_ok());
        assert!(copy(-7, 0, None).is_err());
        assert!(copy(-9, 0, y444).is_ok());
        assert!(copy(-9, 0, y422).is_err());
        assert!(copy(-15, 0, y422).is_err());
        assert!(copy(0, -9, y422).is_ok());
        assert!(copy(0, -9, y420).is_err());
        assert!(copy(0, -11, y420).is_ok());
        for unavailable in [(8, 16), (15, 23)] {
            assert!(
                check_copy(cu, cu, (8, 8), [-32, 0], None, 6, |x, y| (x, y)
                    != unavailable)
                .is_err()
            );
        }
    }

    #[test]
    fn parallel_limit_uses_the_nominal_size_even_for_asymmetric_partitions() {
        let cu = Rect::square(0, 64, 16);
        for part in [Partition::Horizontal(1), Partition::Vertical(3)] {
            let area = part.area(cu, 0);
            let nominal = part.sub_block(cu.width);
            assert_eq!(nominal, (8, 8));
            let copy = |x: i16| check_copy(cu, area, nominal, [x * 4, -64], None, 6, |_, _| true);
            assert!(copy(120).is_ok());
            assert!(copy(121).is_err());
        }
    }

    #[test]
    fn integer_motion_rounds_after_selection_and_wraps_in_quarter_samples() {
        assert_eq!(derive_mv([-1, 7], [0, 0], true), [-4, 4]);
        assert_eq!(derive_mv([-1, 7], [1, -2], true), [0, -4]);
        assert_eq!(derive_mv([-1, 7], [1, -2], false), [0, 5]);
        assert_eq!(derive_mv([32767, -32768], [1, -1], true), [-32768, 32764]);
    }
}
