//! AV1 §7.14. A compact per-plane 4x4 map carries only the information
//! needed by the two filtering passes. All vertical edges precede horizontal
//! edges, including those that cross a tile boundary.

use super::{Frame, FrameHeader, Plane, Tile, TileError, check_cancelled};
use crate::decode::tiles::Leaf;

#[derive(Clone, Copy, Default)]
struct Cell {
    tx: [u8; 2],
    prediction: [u8; 2],
    level: [u8; 2],
    skipped_inter: bool,
}

fn strength(header: &FrameHeader, leaf: &Leaf, channel: usize) -> u8 {
    let lf = &header.loop_filter;
    let delta = if header.delta_lf_multi { channel } else { 0 };
    let mut level = (i32::from(lf.level[channel]) + i32::from(leaf.delta_lf[delta])).clamp(0, 63);
    let seg = &header.segmentation;
    let id = usize::from(leaf.segment);
    if seg.enabled && seg.feature_enabled[id][channel + 1] {
        level = (level + i32::from(seg.feature_data[id][channel + 1])).clamp(0, 63);
    }
    if lf.delta_enabled {
        let reference = leaf.ref_frame[0].max(0) as usize;
        let mut offset = i32::from(lf.ref_deltas[reference]);
        if reference > 0 {
            // GLOBALMV and GLOBAL_GLOBALMV share mode type zero with intra.
            let mode = leaf.modes[0];
            let moving = mode >= 14 && !matches!(mode, 16 | 24);
            offset += i32::from(lf.mode_deltas[usize::from(moving)]);
        }
        level = (level + (offset << (level >> 5))).clamp(0, 63);
    }
    level as u8
}

struct Grid {
    cells: Vec<Cell>,
    cols: usize,
    rows: usize,
}

impl Grid {
    fn build(
        header: &FrameHeader,
        tiles: &[Tile],
        plane: usize,
        (sx, sy): (usize, usize),
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<Self, TileError> {
        let cols = header.mi_cols >> sx;
        let rows = header.mi_rows >> sy;
        let mut cells = vec![Cell::default(); cols * rows];
        for tile in tiles {
            for (n, leaf) in tile.blocks.iter().enumerate() {
                if n % 256 == 0 {
                    check_cancelled(cancelled)?;
                }
                let level = if plane == 0 {
                    [strength(header, leaf, 0), strength(header, leaf, 1)]
                } else {
                    [strength(header, leaf, plane + 1); 2]
                };
                let prediction = [(leaf.width >> sx).max(4), (leaf.height >> sy).max(4)];
                let transforms = tile
                    .transforms
                    .get(leaf.transforms.clone())
                    .ok_or(TileError::Invalid("loop filter transform range"))?;
                for tx in transforms.iter().filter(|tx| tx.plane as usize == plane) {
                    let (x, y) = (usize::from(tx.x) / 4, usize::from(tx.y) / 4);
                    if x >= cols || y >= rows {
                        continue;
                    }
                    let cell = Cell {
                        tx: [tx.width, tx.height],
                        prediction,
                        level,
                        skipped_inter: leaf.skip && leaf.ref_frame[0] > 0,
                    };
                    let end_x = (x + usize::from(tx.width) / 4).min(cols);
                    let end_y = (y + usize::from(tx.height) / 4).min(rows);
                    for row in y..end_y {
                        cells[row * cols + x..row * cols + end_x].fill(cell);
                    }
                }
            }
        }
        Ok(Self { cells, cols, rows })
    }

    fn pass(
        &self,
        p: &mut Plane,
        pass: usize,
        config: Config,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<(), TileError> {
        let vertical = pass == 0;
        let prev_step = if vertical { 1 } else { self.cols };
        let step = if vertical { 1 } else { p.stride };
        let along = if vertical { p.stride } else { 1 };
        let rows = self.rows.min(p.height.div_ceil(4));
        let cols = self.cols.min(p.width.div_ceil(4));
        for row in usize::from(!vertical)..rows {
            check_cancelled(cancelled)?;
            for col in usize::from(vertical)..cols {
                let index = row * self.cols + col;
                let cell = self.cells[index];
                let prev = self.cells[index - prev_step];
                let edge = if vertical { col * 4 } else { row * 4 };
                let extent = cell.tx[pass].min(prev.tx[pass]);
                if extent < 4 {
                    return Err(TileError::Invalid("missing loop filter transform"));
                }
                if !edge.is_multiple_of(usize::from(cell.tx[pass]))
                    || cell.skipped_inter
                        && !edge.is_multiple_of(usize::from(cell.prediction[pass]))
                {
                    continue;
                }
                let level = match cell.level[pass] {
                    0 => prev.level[pass],
                    value => value,
                };
                if level == 0 {
                    continue;
                }
                let thresholds = config.thresholds(level, extent);
                let offset = row * 4 * p.stride + col * 4;
                for i in 0..4 {
                    thresholds.filter(&mut p.data, offset + i * along, step);
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Config {
    chroma: bool,
    shift: u8,
    sharpness: u8,
}

struct Thresholds {
    pairs: usize,
    limit: i32,
    boundary: i32,
    variance: i32,
    flat: i32,
}

impl Config {
    fn thresholds(self, level: u8, extent: u8) -> Thresholds {
        let level = i32::from(level);
        let sharp = i32::from(self.sharpness);
        let limit = match sharp {
            0 => level,
            1..=4 => (level >> 1).clamp(1, 9 - sharp),
            _ => (level >> 2).clamp(1, 9 - sharp),
        };
        Thresholds {
            pairs: match extent {
                4 => 2,
                _ if self.chroma => 3,
                8 => 4,
                _ => 7,
            },
            limit: limit << self.shift,
            boundary: (2 * (level + 2) + limit) << self.shift,
            variance: (level >> 4) << self.shift,
            flat: 1 << self.shift,
        }
    }
}

impl Thresholds {
    fn filter(&self, data: &mut [u16], pos: usize, step: usize) {
        let mut p = [0; 7];
        let mut q = [0; 7];
        for i in 0..self.pairs {
            p[i] = i32::from(data[pos - (i + 1) * step]);
            q[i] = i32::from(data[pos + i * step]);
        }
        if 2 * (p[0] - q[0]).abs() + (p[1] - q[1]).abs() / 2 > self.boundary {
            return;
        }
        let close = self.pairs.min(4);
        for i in 1..close {
            if (p[i] - p[i - 1]).abs().max((q[i] - q[i - 1]).abs()) > self.limit {
                return;
            }
        }
        let flat = |i: usize| (p[i] - p[0]).abs().max((q[i] - q[0]).abs()) <= self.flat;
        if self.pairs == 2 || !(1..close).all(flat) {
            let hev = (p[1] - p[0]).abs().max((q[1] - q[0]).abs()) > self.variance;
            let bias = 128 * self.flat;
            let signed = |x: i32| x.clamp(-bias, bias - 1);
            let sample = |x: i32| x.clamp(0, 2 * bias - 1) as u16;
            let outer = if hev { signed(p[1] - q[1]) } else { 0 };
            let delta = signed(outer + 3 * (q[0] - p[0]));
            let right = signed(delta + 4) >> 3;
            let left = signed(delta + 3) >> 3;
            data[pos - step] = sample(p[0] + left);
            data[pos] = sample(q[0] - right);
            if !hev {
                let half = (right + 1) >> 1;
                data[pos - 2 * step] = sample(p[1] + half);
                data[pos + step] = sample(q[1] - half);
            }
        } else {
            let (radius, shift) = if self.pairs == 7 && (4..7).all(flat) {
                (6i32, 4)
            } else if self.pairs == 3 {
                (2, 3)
            } else {
                (3, 3)
            };
            let double = i32::from(radius != 3);
            for target in -radius..radius {
                let mut sum = 1 << (shift - 1);
                for k in -radius..=radius {
                    let index = (target + k).clamp(-radius - 1, radius);
                    let value = if index < 0 {
                        p[(-index - 1) as usize]
                    } else {
                        q[index as usize]
                    };
                    sum += value * (1 + i32::from(k.abs() <= double));
                }
                let dst = if target < 0 {
                    pos - (-target) as usize * step
                } else {
                    pos + target as usize * step
                };
                data[dst] = (sum >> shift) as u16;
            }
        }
    }
}

pub(super) fn run(
    header: &FrameHeader,
    tiles: &[Tile],
    frame: &mut Frame,
    cancelled: &mut dyn FnMut() -> bool,
) -> Result<(), TileError> {
    for (plane, p) in frame.planes.iter_mut().enumerate() {
        if plane != 0 && header.loop_filter.level[plane + 1] == 0 {
            continue;
        }
        let map = Grid::build(
            header,
            tiles,
            plane,
            frame.color.subsampling(plane),
            cancelled,
        )?;
        let config = Config {
            chroma: plane != 0,
            shift: frame.bit_depth - 8,
            sharpness: header.loop_filter.sharpness,
        };
        map.pass(p, 0, config, cancelled)?;
        map.pass(p, 1, config, cancelled)?;
    }
    Ok(())
}
