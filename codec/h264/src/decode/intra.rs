//! H.264 §8.3. Intra prediction uses reconstructed, unfiltered neighbours.
//! A small block is committed before gathering samples for the next block.

use wire_codec::BitCursor;

use super::{
    DecodeError::Invalid,
    Grid, Input, Macroblock, Method, Mode, Pixels, Plane, PlaneSample, Read, Rect, Result, Role,
    Rows, Source, Unit,
    entropy::Entropy,
    neighbours::{Location, RASTER},
    probe::Probe,
    residual::Residual,
};

fn available(constrained: bool, mb: &Macroblock) -> bool {
    !constrained || mb.mode.intra()
}

pub(super) fn modes(
    c: &mut impl BitCursor,
    entropy: &mut Entropy,
    at: Location<'_>,
    mb: &mut Macroblock,
    constrained: bool,
    chroma_pattern: bool,
    mut probe: Option<&mut Probe>,
) -> Result<()> {
    if let Mode::Intra16(mode) = mb.mode {
        if let Some(p) = &mut probe {
            p.unit = Some(Unit::new(
                Rect::square(at.x, at.y, 16),
                0,
                Method::Intra {
                    mode,
                    predicted: None,
                    remaining: None,
                },
            ));
        }
    } else {
        let step = if mb.transform_8x8 == Some(true) { 4 } else { 1 };
        let external = |x, y| {
            at.block(x, y, 16, 16)
                .filter(|(b, _)| available(constrained, b))
                .map(|(b, n)| b.intra_modes[n])
        };
        for (i, &raster) in RASTER.iter().step_by(step).enumerate() {
            let x = raster % 4;
            let y = raster / 4;
            let left = if x == 0 {
                external(-1, y as isize)
            } else {
                Some(mb.intra_modes[raster - 1])
            };
            let top = if y == 0 {
                external(x as isize, -1)
            } else {
                Some(mb.intra_modes[raster - 4])
            };
            let predicted = left.zip(top).map_or(2, |(a, b)| a.min(b));
            let remaining = entropy.intra_mode(c, i as u32)?;
            let mode = remaining.map_or(predicted, |v| v + u8::from(v >= predicted));
            for &cell in &RASTER[i * step..(i + 1) * step] {
                mb.intra_modes[cell] = mode;
            }
            if let Some(p) = &mut probe {
                let rect = Rect::square(at.x + 4 * x, at.y + 4 * y, if step == 4 { 8 } else { 4 });
                if rect.contains(p.point) {
                    p.unit = Some(Unit::new(
                        rect,
                        i as u8,
                        Method::Intra {
                            mode,
                            predicted: Some(predicted),
                            remaining,
                        },
                    ));
                }
            }
        }
    }
    if chroma_pattern {
        let inc = at.count(|m| m.chroma_mode.is_some_and(|v| v > 0));
        mb.chroma_mode = Some(entropy.chroma_mode(c, inc)?);
    }
    Ok(())
}

/// Commit the actual sample addition. Inter prediction has already filled
/// the plane, while intra calls this once per prediction unit.
pub(super) fn add(
    plane: &mut Plane,
    rect: Rect,
    grid: Grid,
    rows: Rows,
    residual: &[i32],
    capture: Option<&mut PlaneSample>,
) {
    let stride = grid.width();
    let capture = capture.filter(|p| rect.contains(p.point));
    if let Some(p) = capture.as_deref() {
        debug_assert!(rect.contains((p.rect.x, p.rect.y)));
    }
    if let Some(p) = capture {
        p.prediction = plane.region(p.rect, rows);
        let ox = p.rect.x as usize % stride;
        let oy = p.rect.y as usize % grid.height();
        for y in oy..oy + p.rect.height as usize {
            let start = y * stride + ox;
            p.residual
                .extend_from_slice(&residual[start..start + p.rect.width as usize]);
        }
        add_samples(plane, rect, grid, rows, residual);
        p.pre_filter = plane.region(p.rect, rows);
    } else {
        add_samples(plane, rect, grid, rows, residual);
    }
}

fn add_samples(plane: &mut Plane, rect: Rect, grid: Grid, rows: Rows, residual: &[i32]) {
    let stride = grid.width();
    for y in rect.y as usize..(rect.y + rect.height) as usize {
        let x = rect.x as usize;
        let start = rows.physical(y) * plane.width + x;
        let src = y % grid.height() * stride + x % stride;
        for (i, sample) in plane.samples[start..start + rect.width as usize]
            .iter_mut()
            .enumerate()
        {
            *sample =
                (i32::from(*sample) + residual[src + i]).clamp(0, plane.precision.max()) as u16;
        }
    }
}

pub(super) fn reconstruct(
    at: Location<'_>,
    mb: &Macroblock,
    constrained: bool,
    pixels: &mut Pixels,
    residual: &Residual,
    mut probe: Option<&mut Probe>,
) -> Result<()> {
    for (component, plane) in pixels.planes.iter_mut().enumerate() {
        let grid = pixels.geometry.grid(component);
        let chroma = grid.subsampled();
        let size = if chroma {
            grid.width()
        } else if matches!(mb.mode, Mode::Intra16(_)) {
            16
        } else if mb.transform_8x8 == Some(true) {
            8
        } else {
            4
        };
        let height = if chroma { grid.height() } else { size };
        // Subsampled chroma is predicted as one rectangular block.
        let step = if chroma { 16 } else { (size / 4) * (size / 4) };
        let origin_x = at.x >> grid.x;
        let origin_y = at.y >> grid.y;
        let mut done = [false; 16];
        for (n, &raster) in RASTER.iter().step_by(step).enumerate() {
            let x = 4 * (raster % 4);
            let y = 4 * (raster / 4);
            let mode = if chroma {
                mb.chroma_mode.ok_or(Invalid("intra chroma mode"))?
            } else if let Mode::Intra16(mode) = mb.mode {
                mode
            } else {
                mb.intra_modes[raster]
            };
            let rect = Rect {
                x: (origin_x + x) as u32,
                y: (origin_y + y) as u32,
                width: size as u32,
                height: height as u32,
            };
            let mut capture = probe
                .as_mut()
                .map(|p| &mut p.planes[component])
                .filter(|p| rect.contains(p.point));
            let mut reads = Vec::new();
            let mut take = |dx: isize, dy: isize, role| -> Option<i32> {
                let sx = x as isize + dx;
                let sy = y as isize + dy;
                if (0..grid.width() as isize).contains(&sx)
                    && (0..grid.height() as isize).contains(&sy)
                {
                    if !done[(sy as usize / 4) * 4 + (sx as usize / 4)] {
                        return None;
                    }
                } else if !at
                    .external(sx, sy, grid.width(), grid.height())
                    .is_some_and(|m| available(constrained, m))
                {
                    return None;
                }
                let px = origin_x.checked_add_signed(sx)?;
                let py = at.rows.physical(origin_y.checked_add_signed(sy)?);
                let sample = plane.at(px, py);
                if capture.is_some() {
                    reads.push(Read {
                        at: (px as u32, py as u32),
                        value: sample,
                        extended_from: None,
                        role,
                    });
                }
                Some(i32::from(sample))
            };
            let mut boundary =
                Boundary::gather(size, height, chroma, plane.precision.midpoint(), &mut take);
            if size == 8 && !chroma {
                boundary.smooth();
            }
            boundary.predict(plane, rect, mode, chroma, at.rows)?;
            if let Some(p) = &mut capture {
                let has_left = if chroma {
                    boundary.available_left((p.point.1 as usize % height) / 4 * 4, 4)
                } else {
                    boundary.available_left(0, height)
                };
                let default = (!boundary.has_top && !has_left).then_some(boundary.midpoint as u16);
                p.inputs.push(Input {
                    source: Source::Intra {
                        block: rect,
                        mode,
                        default,
                    },
                    reads,
                });
            }
            add(plane, rect, grid, at.rows, &residual[component], capture);
            for &cell in &RASTER[n * step..(n + 1) * step] {
                done[cell] = true;
            }
        }
    }
    Ok(())
}

struct Boundary {
    midpoint: i32,
    top: [i32; 16],
    left: [i32; 16],
    corner: Option<i32>,
    has_top: bool,
    left_mask: u16,
}

fn smooth(a: i32, b: i32, c: i32) -> i32 {
    (a + 2 * b + c + 2) >> 2
}
fn avg(a: i32, b: i32) -> i32 {
    (a + b + 1) >> 1
}

impl Boundary {
    fn gather(
        size: usize,
        height: usize,
        chroma: bool,
        midpoint: i32,
        take: &mut impl FnMut(isize, isize, Role) -> Option<i32>,
    ) -> Self {
        let mut top = [midpoint; 16];
        let mut left = [midpoint; 16];
        let corner = take(-1, -1, Role::Corner);
        let mut top_count = 0;
        let mut left_mask = 0;
        for i in 0..height {
            if i < size
                && let Some(sample) = take(i as isize, -1, Role::Top)
            {
                top_count += 1;
                top[i] = sample;
            }
            if let Some(sample) = take(-1, i as isize, Role::Left) {
                left_mask |= 1 << i;
                left[i] = sample;
            }
        }
        let has_top = top_count == size;
        if has_top && !chroma && size < 16 {
            for i in size..size * 2 {
                top[i] = take(i as isize, -1, Role::Top).unwrap_or(top[size - 1]);
            }
        }
        Self {
            midpoint,
            top,
            left,
            corner,
            has_top,
            left_mask,
        }
    }

    // §8.3. An edge is usable for DC only when all of its samples
    // are available. Chroma tests this separately per 4×4 region.
    fn available_left(&self, y: usize, n: usize) -> bool {
        let mask = ((1u32 << n) - 1) << y;
        u32::from(self.left_mask) & mask == mask
    }

    fn smooth(&mut self) {
        // §8.3.2.2.1: all three filters see the unmodified corner.
        let corner = self.corner;
        self.corner = corner.map(|v| {
            smooth(
                if self.available_left(0, 1) {
                    self.left[0]
                } else {
                    v
                },
                v,
                if self.has_top { self.top[0] } else { v },
            )
        });
        let filter = |line: &mut [i32]| {
            let mut previous = corner.unwrap_or(line[0]);
            for i in 0..line.len() {
                let current = line[i];
                line[i] = smooth(previous, current, line[(i + 1).min(line.len() - 1)]);
                previous = current;
            }
        };
        if self.has_top {
            filter(&mut self.top);
        }
        if self.available_left(0, 8) {
            filter(&mut self.left[..8]);
        }
    }

    fn dc(&self, x: usize, y: usize, n: usize) -> i32 {
        // Chroma off-diagonal 4×4 regions prefer a single adjacent side.
        let left = self.available_left(y, n);
        let use_top = self.has_top && (y == 0 || x != 0 || !left);
        let use_left = left && (x == 0 || y != 0 || !self.has_top);
        let count = (i32::from(use_top) + i32::from(use_left)) * n as i32;
        if count == 0 {
            return self.midpoint;
        }
        let mut sum = count / 2;
        if use_top {
            sum += self.top[x..x + n].iter().sum::<i32>();
        }
        if use_left {
            sum += self.left[y..y + n].iter().sum::<i32>();
        }
        sum / count
    }

    fn gradients(&self, width: usize, height: usize) -> [i32; 3] {
        let slope = |line: &[i32; 16], n: usize| {
            let mut total = 0;
            let centre = n / 2 - 1;
            for d in 1..=n / 2 {
                let a = centre
                    .checked_sub(d)
                    .map_or(self.corner.unwrap_or(self.midpoint), |i| line[i]);
                total += d as i32 * (line[centre + d] - a);
            }
            ((if n == 16 { 5 } else { 34 }) * total + 32) >> 6
        };
        [
            16 * (self.top[width - 1] + self.left[height - 1]),
            slope(&self.top, width),
            slope(&self.left, height),
        ]
    }

    fn predict(
        &self,
        plane: &mut Plane,
        rect: Rect,
        mode: u8,
        chroma: bool,
        rows: Rows,
    ) -> Result<()> {
        let n = rect.width as usize;
        let height = rect.height as usize;
        let mode = if chroma {
            [2, 1, 0, 3][usize::from(mode)]
        } else {
            mode
        };
        let plane_mode = mode == 3 && (n == 16 || chroma);
        let both = plane_mode || matches!(mode, 4..=6);
        let has_left = self.available_left(0, height);
        if both && (!self.has_top || !has_left || self.corner.is_none())
            || !self.has_top && matches!(mode, 0 | 3 | 7)
            || !has_left && matches!(mode, 1 | 8)
        {
            return Err(Invalid("unavailable intra prediction neighbour"));
        }
        let [a, b, c] = if plane_mode {
            self.gradients(n, height)
        } else {
            [0; 3]
        };
        let center_x = n as i32 / 2 - 1;
        let center_y = height as i32 / 2 - 1;
        let mut dc = [0; 8];
        if mode == 2 {
            if chroma {
                for (i, v) in dc[..height / 2].iter_mut().enumerate() {
                    *v = self.dc((i % 2) * 4, (i / 2) * 4, 4);
                }
            } else {
                dc[0] = self.dc(0, 0, n);
            }
        }
        for y in 0..height {
            let start = rows.physical(rect.y as usize + y) * plane.width + rect.x as usize;
            for (x, out) in plane.samples[start..start + n].iter_mut().enumerate() {
                *out = match mode {
                    0 => self.top[x],
                    1 => self.left[y],
                    2 => dc[if chroma { y / 4 * 2 + x / 4 } else { 0 }],
                    3 if plane_mode => {
                        ((a + b * (x as i32 - center_x) + c * (y as i32 - center_y) + 16) >> 5)
                            .clamp(0, plane.precision.max())
                    }
                    3 => {
                        let i = x + y;
                        smooth(
                            self.top[i],
                            self.top[i + 1],
                            self.top[(i + 2).min(n * 2 - 1)],
                        )
                    }
                    4 => {
                        let k = x as i32 - y as i32;
                        smooth(
                            self.edge(k - 1, false),
                            self.edge(k, false),
                            self.edge(k + 1, false),
                        )
                    }
                    5 => self.angular(2 * x as i32 - y as i32, false),
                    6 => self.angular(2 * y as i32 - x as i32, true),
                    7 => forward(&self.top[..2 * n], x, y),
                    8 => forward(&self.left[..n], y, x),
                    _ => return Err(Invalid("intra prediction mode")),
                } as u16;
            }
        }
        Ok(())
    }

    // The corner is coordinate zero. Positive positions run along the top
    // reference row and negative positions down the left reference column.
    fn edge(&self, offset: i32, transpose: bool) -> i32 {
        let k = if transpose { -offset } else { offset };
        match k.cmp(&0) {
            std::cmp::Ordering::Equal => self.corner.unwrap_or(self.midpoint),
            std::cmp::Ordering::Greater => self.top[k as usize - 1],
            std::cmp::Ordering::Less => self.left[(-k) as usize - 1],
        }
    }

    fn angular(&self, z: i32, transpose: bool) -> i32 {
        let k = if z < 0 { z } else { z / 2 };
        let p = |i| self.edge(k + i, transpose);
        if z >= 0 && z % 2 == 0 {
            avg(p(0), p(1))
        } else {
            smooth(p(0), p(1), p(2))
        }
    }
}

fn forward(line: &[i32], x: usize, y: usize) -> i32 {
    let p = |i: usize| line[(x + y / 2 + i).min(line.len() - 1)];
    if y % 2 == 0 {
        avg(p(0), p(1))
    } else {
        smooth(p(0), p(1), p(2))
    }
}

// With constrained intra prediction the macroblocks to the left can
// differ in availability, including on successive lines of a frame block.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dc_requires_all_samples_of_the_selected_edge() {
        let partial = Boundary::gather(4, 4, false, 128, &mut |_, y, role| match role {
            Role::Left if y % 2 == 1 => Some(64),
            _ => None,
        });
        assert_eq!(partial.dc(0, 0, 4), 128);
        let chroma = Boundary::gather(8, 8, true, 128, &mut |_, y, role| match role {
            Role::Left if y < 4 => Some(64),
            Role::Top => Some(32),
            _ => None,
        });
        assert_eq!(chroma.dc(0, 0, 4), 48);
        assert_eq!(chroma.dc(4, 0, 4), 32);
        assert_eq!(chroma.dc(0, 4, 4), 32);
        assert_eq!(chroma.dc(4, 4, 4), 32);
    }
}
