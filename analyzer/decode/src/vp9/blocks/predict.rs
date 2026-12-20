//! Explain one sample using the decoded intra mode or the exact scaled
//! reference positions. Both the per-list value and the blend must agree
//! with the observer. Do not estimate inputs from the displayed image.
use analyzer_playback::{
    dependencies::{Point, ReadRole, SampleRead},
    model::BlockRect,
    reconstruction::Component,
    regions::{EvidenceError, PredictorInputs},
};
use codec_vp9::decode::inspect::{
    BLOCK_8X8, Cell, D45_PRED, D63_PRED, D117_PRED, D135_PRED, D153_PRED, D207_PRED, FramePlane,
    H_PRED, Leaf, Prediction, SUBPEL_FILTERS, TM_PRED, V_PRED,
};

use super::{Map, mode, motion};

impl Map {
    pub(super) fn inputs(
        &self,
        leaf: &Leaf,
        point: Point,
        component: Component,
        rect: BlockRect,
        cell: &Cell,
    ) -> Result<Vec<PredictorInputs>, EvidenceError> {
        let samples = self
            .inspection
            .samples
            .as_ref()
            .ok_or(EvidenceError::Budget)?;
        let plane = component as usize;
        let (x, y) = component.point(point);
        let depth = self.frame.color.bit_depth;
        let mi = &leaf.mode;
        if !mi.is_inter() {
            let mode = if plane == 0 {
                mode(mi, point)
            } else {
                mi.uv_mode
            };
            let mut input = PredictorInputs {
                component,
                note: None,
                picture: None,
                prediction: None,
                motion: None,
                reads: Vec::new(),
                defaults: Vec::new(),
                source_patch: None,
            };
            let edges = Edges::new(leaf, &samples.before.planes[plane], plane, rect, depth);
            let predicted =
                edges.predict(mode, ((x - rect.x) as i32, (y - rect.y) as i32), &mut input);
            if predicted != cell.prediction {
                return Err(EvidenceError::Unverified);
            }
            return Ok(vec![input]);
        }
        let mut inputs = Vec::new();
        let mut sum = 0u32;
        for (list, &reference) in mi.ref_frame.iter().enumerate().filter(|(_, r)| **r > 0) {
            let r = reference as usize - 1;
            let slot = self.header.ref_frame_idx[r] as usize;
            let picture = self.before[slot].ok_or(EvidenceError::MissingReference)?;
            let frame = samples.references[r]
                .as_ref()
                .ok_or(EvidenceError::MissingReference)?;
            let pred = leaf
                .predictions
                .iter()
                .find(|p| {
                    p.plane as usize == plane
                        && p.list as usize == list
                        && (mi.size >= BLOCK_8X8
                            || (p.x == rect.x as usize && p.y == rect.y as usize))
                })
                .ok_or(EvidenceError::Unverified)?;
            let mut input = PredictorInputs {
                component,
                note: None,
                picture: Some(picture),
                prediction: Some(cell.inter[list]),
                motion: Some(motion(pred.mv, 16)),
                reads: Vec::new(),
                defaults: Vec::new(),
                source_patch: None,
            };
            let source = &frame.planes[plane];
            let pos = position(pred, x, y);
            let value = interpolate(source, pos, mi.interp_filter, depth, &mut input);
            if value != cell.inter[list] {
                return Err(EvidenceError::Unverified);
            }
            sum += u32::from(value);
            let mut patch = Vec::with_capacity((rect.width * rect.height) as usize);
            for row in rect.y..rect.y + rect.height {
                for col in rect.x..rect.x + rect.width {
                    let (px, py) = position(pred, col, row);
                    patch.push(get(source, px >> 4, py >> 4).1)
                }
            }
            input.source_patch = Some(patch);
            inputs.push(input);
        }
        let combined = if inputs.len() == 2 {
            (sum + 1) >> 1
        } else {
            sum
        };
        if inputs.is_empty() || combined != u32::from(cell.prediction) {
            return Err(EvidenceError::Unverified);
        }
        Ok(inputs)
    }
}

fn position(p: &Prediction, x: u32, y: u32) -> (i64, i64) {
    (
        p.pos.start_x + (i64::from(x) - p.x as i64) * p.pos.step_x,
        p.pos.start_y + (i64::from(y) - p.y as i64) * p.pos.step_y,
    )
}

fn get(src: &FramePlane, x: i64, y: i64) -> (Point, u16) {
    let x = x.clamp(0, src.width as i64 - 1) as usize;
    let y = y.clamp(0, src.height as i64 - 1) as usize;
    ((x as u32, y as u32), src.data[y * src.stride + x])
}

fn interpolate(
    src: &FramePlane,
    (x, y): (i64, i64),
    filter: u8,
    depth: u8,
    input: &mut PredictorInputs,
) -> u16 {
    let bank = &SUBPEL_FILTERS[filter as usize];
    let horizontal = &bank[(x & 15) as usize];
    let vertical = &bank[(y & 15) as usize];
    let round = |s: i32| ((s + 64) >> 7).clamp(0, (1 << depth) - 1);
    let mut sum = 0;
    for (j, &v) in vertical.iter().enumerate().filter(|(_, v)| **v != 0) {
        let mut line = 0;
        for (i, &h) in horizontal.iter().enumerate().filter(|(_, h)| **h != 0) {
            let (col, row) = ((x >> 4) + i as i64 - 3, (y >> 4) + j as i64 - 3);
            let (at, value) = get(src, col, row);
            let mut read = SampleRead::new(at, value, ReadRole::Fir([h as i16, v as i16]));
            if at != (col as u32, row as u32) {
                read.extended_from = Some((col as i32, row as i32));
            }
            input.reads.push(read);
            line += h * i32::from(value);
        }
        sum += v * round(line)
    }
    round(sum) as u16
}

struct Edges<'a> {
    src: &'a FramePlane,
    x: i32,
    y: i32,
    n: i32,
    base: i32,
    left: bool,
    above: bool,
    last_x: i32,
    last_y: i32,
}

impl<'a> Edges<'a> {
    fn new(leaf: &Leaf, src: &'a FramePlane, plane: usize, rect: BlockRect, depth: u8) -> Self {
        let shift = usize::from(plane != 0);
        let (x, y, n) = (rect.x as i32, rect.y as i32, rect.width as i32);
        let (ox, oy) = ((leaf.x >> shift) as i32, (leaf.y >> shift) as i32);
        let width = (leaf.size().0.max(8) >> shift) as i32;
        let above_right = n == 4 && x + n < ox + width;
        let last_x = (src.width.next_multiple_of(8 >> shift) as i32 - 1).min(if above_right {
            x + 2 * n - 1
        } else {
            x + n - 1
        });
        Self {
            src,
            x,
            y,
            n,
            base: 1 << (depth - 1),
            left: leaf.have_left || x > ox,
            above: leaf.have_above || y > oy,
            last_x,
            last_y: src.height.next_multiple_of(8 >> shift) as i32 - 1,
        }
    }

    /// One signed coordinate along the left edge (negative), corner (0)
    /// and row above (positive), with VP9's 4x4 above-right extension.
    fn edge(&self, k: i32, out: &mut PredictorInputs) -> i32 {
        let (x, y, role, default) = match k.cmp(&0) {
            std::cmp::Ordering::Less => (
                self.x - 1,
                self.y - 1 - k,
                ReadRole::Left,
                (!self.left).then_some(self.base + 1),
            ),
            std::cmp::Ordering::Equal => (
                self.x - 1,
                self.y - 1,
                ReadRole::Corner,
                if !self.above {
                    Some(self.base - 1)
                } else if !self.left {
                    Some(self.base + 1)
                } else {
                    None
                },
            ),
            std::cmp::Ordering::Greater => (
                self.x - 1 + k,
                self.y - 1,
                ReadRole::Top,
                (!self.above).then_some(self.base - 1),
            ),
        };
        if let Some(v) = default {
            out.defaults.push((role, v as u16));
            return v;
        }
        let at = (x.min(self.last_x) as u32, y.min(self.last_y) as u32);
        let value = self.src.data[at.1 as usize * self.src.stride + at.0 as usize];
        let mut read = SampleRead::new(at, value, role);
        if at != (x as u32, y as u32) {
            read.extended_from = Some((x, y))
        }
        out.reads.push(read);
        i32::from(value)
    }

    fn predict(&self, mode: u8, (x, y): (i32, i32), out: &mut PredictorInputs) -> u16 {
        let n = self.n;
        let mut p = |k| self.edge(k, out);
        let avg2 = |a, b| (a + b + 1) >> 1;
        let avg3 = |a, b, c| (a + 2 * b + c + 2) >> 2;
        let predicted = match mode {
            V_PRED => p(x + 1),
            H_PRED => p(-1 - y),
            TM_PRED => (p(x + 1) + p(-1 - y) - p(0)).clamp(0, self.base * 2 - 1),
            D45_PRED => {
                let start = 1 + x + y;
                if start + 2 <= 2 * n {
                    avg3(p(start), p(start + 1), p(start + 2))
                } else {
                    p(2 * n)
                }
            }
            D63_PRED => {
                let start = 1 + x + y / 2;
                if y & 1 == 0 {
                    avg2(p(start), p(start + 1))
                } else {
                    avg3(p(start), p(start + 1), p(start + 2))
                }
            }
            D207_PRED => {
                let k = 1 + y + x / 2;
                if k >= n {
                    p(-n)
                } else if x & 1 == 0 {
                    avg2(p(-k), p(-k - 1))
                } else {
                    avg3(p(-k), p(-k - 1), p(-(k + 2).min(n)))
                }
            }
            D135_PRED => avg3(p(x - y - 1), p(x - y), p(x - y + 1)),
            D117_PRED | D153_PRED => {
                let (d, sign) = if mode == D117_PRED {
                    (2 * x - y, 1)
                } else {
                    (2 * y - x, -1)
                };
                if d >= 0 && d & 1 == 0 {
                    avg2(p(sign * (d / 2)), p(sign * (d / 2 + 1)))
                } else {
                    let k = sign * if d < 0 { d + 1 } else { (d + 1) / 2 };
                    avg3(p(k - 1), p(k), p(k + 1))
                }
            }
            _ => {
                let count = n * (i32::from(self.left) + i32::from(self.above));
                if count == 0 {
                    out.defaults.push((ReadRole::Center, self.base as u16));
                    self.base
                } else {
                    let mut sum = 0;
                    for i in 1..=n {
                        if self.above {
                            sum += p(i)
                        }
                        if self.left {
                            sum += p(-i)
                        }
                    }
                    (sum + count / 2) / count
                }
            }
        };
        predicted as u16
    }
}
