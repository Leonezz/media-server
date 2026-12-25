//! VP9 §8.5. Normal reconstruction and single-sample inspection run the
//! same predictors. The latter also records the coordinates, edge extension,
//! defaults and actual nonzero FIR weights used by a selected sample.
use super::{
    BLOCK_8X8, Block, Frame, FramePlane, Inspection, Mv, picture::Surface, tables::SUBPEL_FILTERS,
};

#[derive(Clone, Copy, Debug)]
pub enum Tap {
    Top,
    Left,
    Corner,
    Center,
    Fir([i16; 2]),
}

#[derive(Clone, Copy, Debug)]
pub struct Read {
    pub at: Option<(u32, u32)>,
    pub extended_from: Option<(i32, i32)>,
    pub tap: Tap,
    pub value: u16,
}

pub struct Prediction {
    pub value: u16,
    pub reads: Vec<Read>,
    pub source: Option<Source>,
}

pub struct Source {
    pub slot: u8,
    /// Motion after subsampling and border clamping, in sixteenths.
    pub motion: Mv,
    pub patch: Vec<u16>,
}

#[derive(Clone, Copy)]
pub(super) struct Transform {
    pub plane: usize,
    pub x: usize,
    pub y: usize,
    pub tx: u8,
}

impl Transform {
    pub fn side(self) -> usize {
        4 << self.tx
    }

    pub fn contains(self, plane: usize, x: usize, y: usize) -> bool {
        self.plane == plane
            && (self.x..self.x + self.side()).contains(&x)
            && (self.y..self.y + self.side()).contains(&y)
    }

    pub fn mode(self, block: &Block) -> u8 {
        if self.plane == 0 {
            block.mode_at(self.x, self.y)
        } else {
            block.mode.uv_mode
        }
    }
}

impl Surface {
    pub fn predict(&mut self, block: &Block, tx: Transform) {
        let n = tx.side();
        let mut values = [0; 32 * 32];
        let dst = &mut values[..n * n];
        let stride = self.frame.planes[tx.plane].stride;
        let offset = tx.y * stride + tx.x;
        if block.mode.is_inter() {
            let mut cells = self.recording.transform(tx, stride);
            for (list, &r) in block
                .mode
                .ref_frame
                .iter()
                .enumerate()
                .take_while(|(_, r)| **r != 0)
            {
                let reference = self.refs[usize::from(r - 1)]
                    .as_ref()
                    .expect("resolved reference");
                let inter = Inter::new(&self.frame, reference, block, tx, list);
                inter.render(tx, |i, sample| {
                    if let Some(record) = &mut cells {
                        record.at(i).inter[list] = sample;
                    }
                    dst[i] = if list == 0 {
                        sample
                    } else {
                        (dst[i] + sample).div_ceil(2)
                    };
                });
            }
        } else {
            let intra = Intra::new(&self.frame, block, tx);
            if intra.mode == 0 {
                dst.fill(intra.predict(0, 0, |_| {}));
            } else {
                for (i, sample) in dst.iter_mut().enumerate() {
                    *sample = intra.predict((i % n) as i32, (i / n) as i32, |_| {});
                }
            }
        }
        let plane = &mut self.frame.planes[tx.plane];
        for (y, row) in dst.chunks_exact(n).enumerate() {
            let first = offset + y * stride;
            plane.data[first..first + n].copy_from_slice(row);
        }
    }
}

impl Inspection {
    /// Inspect a position in the selected plane's own sample coordinates.
    pub fn prediction(&self, plane: usize, x: usize, y: usize) -> Option<Vec<Prediction>> {
        let samples = self.samples.as_ref().ok()?;
        let frame = &samples.before;
        let source = frame.planes.get(plane)?;
        if x >= source.width || y >= source.height {
            return None;
        }
        let (sx, sy) = frame.color.subsampling(plane);
        let (_, block) = self.block(x << sx, y << sy)?;
        let size = block.mode.plane_tx_size(plane, frame.color);
        let n = 4 << size;
        let tx = Transform {
            plane,
            x: x / n * n,
            y: y / n * n,
            tx: size,
        };
        let observed = samples.cell(plane, x, y)?;
        let mut inputs = Vec::new();
        if !block.mode.is_inter() {
            let mut reads = Vec::new();
            let value = Intra::new(frame, block, tx).predict(
                (x - tx.x) as i32,
                (y - tx.y) as i32,
                |read| reads.push(read),
            );
            if value != observed.prediction {
                return None;
            }
            inputs.push(Prediction {
                value,
                reads,
                source: None,
            });
            return Some(inputs);
        }
        let mut sum = 0;
        for (list, &r) in block
            .mode
            .ref_frame
            .iter()
            .enumerate()
            .take_while(|(_, r)| **r != 0)
        {
            let reference = usize::from(r - 1);
            let frame_ref = samples.references[reference].as_ref()?;
            let inter = Inter::new(frame, frame_ref, block, tx, list);
            let mut reads = Vec::new();
            let value = inter.sample(x, y, |read| reads.push(read));
            if value != observed.inter[list] {
                return None;
            }
            sum += value;
            let mut patch = Vec::with_capacity(n * n);
            for row in tx.y..tx.y + n {
                for col in tx.x..tx.x + n {
                    let (px, py) = inter.position(col, row);
                    patch.push(inter.get(px >> 4, py >> 4).value);
                }
            }
            inputs.push(Prediction {
                value,
                reads,
                source: Some(Source {
                    slot: self.ref_frame_idx[reference],
                    motion: inter.motion,
                    patch,
                }),
            });
        }
        let blended = if inputs.len() == 2 {
            sum.div_ceil(2)
        } else {
            sum
        };
        (blended == observed.prediction).then_some(inputs)
    }
}

struct Intra<'a> {
    src: &'a FramePlane,
    x: i32,
    y: i32,
    n: i32,
    base: i32,
    mode: u8,
    left: bool,
    above: bool,
    last_x: i32,
    last_y: i32,
}

impl<'a> Intra<'a> {
    fn new(frame: &'a Frame, block: &Block, tx: Transform) -> Self {
        let (sx, sy) = frame.color.subsampling(tx.plane);
        let src = &frame.planes[tx.plane];
        let n = tx.side() as i32;
        let (x, y) = (tx.x as i32, tx.y as i32);
        let left = block.have_left || tx.x > block.x >> sx;
        let end = (block.x + block.size().0.max(8)) >> sx;
        let length = if n == 4 && tx.x + 4 < end { 8 } else { n };
        let last_x = (src.width.next_multiple_of(8 >> sx) as i32).min(x + length) - 1;
        let last_y = src.height.next_multiple_of(8 >> sy) as i32 - 1;
        Self {
            src,
            x,
            y,
            n,
            base: 1 << (frame.color.bit_depth.as_u8() - 1),
            mode: tx.mode(block),
            left,
            above: y > 0,
            last_x,
            last_y,
        }
    }

    // The left column runs along negative indices, the top row along
    // positive ones. Zero is the top-left corner shared by both edges.
    fn edge(&self, k: i32, emit: &mut impl FnMut(Read)) -> i32 {
        let (x, y, tap, default) = match k.cmp(&0) {
            std::cmp::Ordering::Less => (
                self.x - 1,
                self.y - 1 - k,
                Tap::Left,
                (!self.left).then_some(self.base + 1),
            ),
            std::cmp::Ordering::Equal => {
                let default = if !self.above {
                    Some(self.base - 1)
                } else if !self.left {
                    Some(self.base + 1)
                } else {
                    None
                };
                (self.x - 1, self.y - 1, Tap::Corner, default)
            }
            std::cmp::Ordering::Greater => (
                self.x - 1 + k,
                self.y - 1,
                Tap::Top,
                (!self.above).then_some(self.base - 1),
            ),
        };
        if let Some(value) = default {
            emit(Read {
                at: None,
                extended_from: None,
                tap,
                value: value as u16,
            });
            return value;
        }
        let at = (x.min(self.last_x), y.min(self.last_y));
        let value = self.src.data[at.1 as usize * self.src.stride + at.0 as usize];
        emit(Read {
            at: Some((at.0 as u32, at.1 as u32)),
            extended_from: (at != (x, y)).then_some((x, y)),
            tap,
            value,
        });
        i32::from(value)
    }

    fn predict(&self, x: i32, y: i32, mut emit: impl FnMut(Read)) -> u16 {
        let n = self.n;
        let mut p = |k| self.edge(k, &mut emit);
        let avg2 = |a, b| (a + b + 1) >> 1;
        let avg3 = |a, b, c| (a + 2 * b + c + 2) >> 2;
        let value = match self.mode {
            0 => {
                let count = n * (i32::from(self.left) + i32::from(self.above));
                if count == 0 {
                    emit(Read {
                        at: None,
                        extended_from: None,
                        tap: Tap::Center,
                        value: self.base as u16,
                    });
                    self.base
                } else {
                    let mut sum = 0;
                    for i in 1..=n {
                        if self.above {
                            sum += p(i);
                        }
                        if self.left {
                            sum += p(-i);
                        }
                    }
                    (sum + count / 2) / count
                }
            }
            1 => p(x + 1),
            2 => p(-1 - y),
            3 => {
                let k = 1 + x + y;
                if k + 2 <= 2 * n {
                    avg3(p(k), p(k + 1), p(k + 2))
                } else {
                    p(2 * n)
                }
            }
            4 => avg3(p(x - y - 1), p(x - y), p(x - y + 1)),
            5 | 6 => {
                let (d, sign) = if self.mode == 5 {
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
            7 => {
                let k = 1 + y + x / 2;
                if k >= n {
                    p(-n)
                } else if x & 1 == 0 {
                    avg2(p(-k), p(-k - 1))
                } else {
                    avg3(p(-k), p(-k - 1), p(-(k + 2).min(n)))
                }
            }
            8 => {
                let k = 1 + x + y / 2;
                if y & 1 == 0 {
                    avg2(p(k), p(k + 1))
                } else {
                    avg3(p(k), p(k + 1), p(k + 2))
                }
            }
            _ => (p(x + 1) + p(-1 - y) - p(0)).clamp(0, self.base * 2 - 1),
        };
        value as u16
    }
}

struct Inter<'a> {
    src: &'a FramePlane,
    filter: usize,
    max: i32,
    motion: Mv,
    x: Axis,
    y: Axis,
}

struct Axis {
    origin: usize,
    start: i32,
    step: i32,
}

impl Axis {
    fn new(current: usize, reference: usize, origin: usize, sub: usize, clamped: i32) -> Self {
        let scale = ((reference as i64) << 14) / current as i64;
        let scaled = |p: i64| ((p * scale) >> 14) as i32;
        let base = scaled(origin as i64);
        let frac = scaled((origin << (4 + sub)) as i64) & 15;
        let start = 16 * base + scaled(i64::from(clamped)) + frac;
        Self {
            origin,
            start,
            step: scaled(16),
        }
    }

    fn position(&self, pos: usize) -> i32 {
        self.start + self.step * (pos - self.origin) as i32
    }
}

// §8.5.2.1. Ties are rounded away from zero before clamping.
fn subblock_motion(mv: [Mv; 4], index: usize, sx: usize, sy: usize) -> Mv {
    let average = |v: [i32; 4]| {
        let (sum, count) = match (sx, sy) {
            (0, 0) => return v[index],
            (1, 0) => (v[index] + v[index + 1], 2),
            (0, 1) => (v[index] + v[index + 2], 2),
            _ => (v.into_iter().sum(), 4),
        };
        (sum + (count / 2) * sum.signum()) / count
    };
    Mv {
        row: average(mv.map(|v| v.row)),
        col: average(mv.map(|v| v.col)),
    }
}

impl<'a> Inter<'a> {
    fn new(
        current: &Frame,
        reference: &'a Frame,
        block: &Block,
        tx: Transform,
        list: usize,
    ) -> Self {
        let (sx, sy) = current.color.subsampling(tx.plane);
        let small = block.mode.size < BLOCK_8X8;
        let mv = block.mode.mv[list];
        let (bx, by) = (block.x >> sx, block.y >> sy);
        let selected = if small {
            // §6.4.21 enumerates the 4×4 subblocks in this plane's
            // raster order. In 4:2:2 the second index is 1, not 2.
            let index = ((tx.y - by) / 4) * (2 >> sx) + (tx.x - bx) / 4;
            subblock_motion(mv, index, sx, sy)
        } else {
            mv[0]
        };
        let clamp = |v: i32, origin: usize, extent: usize, limit: usize, sub: usize| {
            let low = -16 * (((origin + extent.max(8)) >> sub) as i32 + 4);
            let high = 16 * (((limit.next_multiple_of(8) - origin) >> sub) as i32 + 3);
            ((2 * v) >> sub).clamp(low, high)
        };
        let (w, h) = block.size();
        let motion = Mv {
            col: clamp(selected.col, block.x, w, current.width, sx),
            row: clamp(selected.row, block.y, h, current.height, sy),
        };
        let x = if small { tx.x } else { bx };
        let y = if small { tx.y } else { by };
        Self {
            src: &reference.planes[tx.plane],
            filter: usize::from(block.mode.interp_filter),
            max: (1 << current.color.bit_depth.as_u8()) - 1,
            motion,
            x: Axis::new(current.width, reference.width, x, sx, motion.col),
            y: Axis::new(current.height, reference.height, y, sy, motion.row),
        }
    }

    fn position(&self, x: usize, y: usize) -> (i32, i32) {
        (self.x.position(x), self.y.position(y))
    }

    fn get(&self, x: i32, y: i32) -> Read {
        let (col, row) = (
            x.clamp(0, self.src.width as i32 - 1),
            y.clamp(0, self.src.height as i32 - 1),
        );
        Read {
            at: Some((col as u32, row as u32)),
            extended_from: ((x, y) != (col, row)).then_some((x, y)),
            value: self.src.data[row as usize * self.src.stride + col as usize],
            tap: Tap::Fir([128, 128]),
        }
    }

    #[inline]
    fn filter_axis(&self, pos: i32, mut sample: impl FnMut(i32, i16) -> u16) -> u16 {
        let frac = (pos & 15) as usize;
        if frac == 0 {
            return sample(pos >> 4, 128);
        }
        let mut sum = 0;
        for (i, &weight) in SUBPEL_FILTERS[self.filter][frac].iter().enumerate() {
            if weight != 0 {
                sum += i32::from(weight) * i32::from(sample((pos >> 4) + i as i32 - 3, weight));
            }
        }
        ((sum + 64) >> 7).clamp(0, self.max) as u16
    }

    fn sample(&self, x: usize, y: usize, mut emit: impl FnMut(Read)) -> u16 {
        let (px, py) = self.position(x, y);
        self.filter_axis(py, |row, v| {
            self.filter_axis(px, |col, h| {
                let mut read = self.get(col, row);
                read.tap = Tap::Fir([h, v]);
                emit(read);
                read.value
            })
        })
    }

    fn render(&self, tx: Transform, mut emit: impl FnMut(usize, u16)) {
        let side = tx.side();
        let first = self.y.position(tx.y);
        if first & 15 == 0 && self.y.step == 16 {
            for row in 0..side {
                for col in 0..side {
                    let value = self.sample(tx.x + col, tx.y + row, |_| {});
                    emit(row * side + col, value);
                }
            }
            return;
        }
        // The maximum reference/current scale is 2. Retain the horizontal
        // result once for each row touched by the vertical filter.
        let top = (first >> 4) - 3;
        let last = (self.y.position(tx.y + side - 1) >> 4) + 4;
        let mut lines = [0; 32 * (64 + 8)];
        for row in top..=last {
            for col in 0..side {
                let px = self.x.position(tx.x + col);
                lines[(row - top) as usize * side + col] =
                    self.filter_axis(px, |x, _| self.get(x, row).value);
            }
        }
        for row in 0..side {
            for col in 0..side {
                let value = self.filter_axis(self.y.position(tx.y + row), |y, _| {
                    lines[(y - top) as usize * side + col]
                });
                emit(row * side + col, value);
            }
        }
    }
}
