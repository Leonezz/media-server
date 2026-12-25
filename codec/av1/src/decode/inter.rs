//! AV1 §7.11.3. A prediction describes one actual source region. Its kernel
//! is shared by reconstruction and sample inspection, including the phase,
//! effective filter for a short edge, reference scaling and clipping domain.

mod mask;
mod tables;
mod warp;

use super::{
    Frame, Plane, Read, Tap,
    frame::Area,
    intra::{self, round2},
    reconstruct::{Context, Neighbors},
    tiles::{
        COMPOUND_AVERAGE, COMPOUND_DIFFWTD, COMPOUND_DISTANCE, COMPOUND_WEDGE, Leaf, Mv, TileError,
    },
};
use warp::Warp;

#[derive(Debug, Clone, Copy)]
pub struct Prediction {
    pub slot: Option<u8>,
    pub mv: Mv,
    pub last: [i64; 2],
    pub shifts: [u32; 3],
    pub warp: Option<Warp>,
    pub overlap: Option<Overlap>,
    pub(super) area: Area,
    start: [i64; 2],
    step: [i64; 2],
    filters: [usize; 2],
}

#[derive(Debug, Clone, Copy)]
pub enum Overlap {
    Above,
    Left,
}

#[derive(Debug)]
pub struct Kernel {
    pub center: [i64; 2],
    pub horizontal: [[i32; 8]; 8],
    pub vertical: [i32; 8],
}

fn scale(
    origin: usize,
    mv: i16,
    sub: usize,
    coded: usize,
    reference: usize,
) -> Result<(i64, i64), TileError> {
    if 2 * coded < reference || coded > 16 * reference {
        return Err(TileError::Invalid("reference frame scaling ratio"));
    }
    let factor = super::tiles::scale_factor(coded, reference);
    let p = origin as i64 * 16 + ((2 * i64::from(mv)) >> sub) + 8;
    let raw = p * factor - (8 << 14);
    let base = raw.signum() * ((raw.abs() + 128) >> 8);
    Ok((base + 32, (factor + 8) >> 4))
}

fn filter(index: u8, extent: usize) -> usize {
    match (index, extent) {
        (0 | 2, 0..=4) => 4,
        (1, 0..=4) => 5,
        _ => usize::from(index),
    }
}

impl Prediction {
    fn new(
        ctx: &Context<'_>,
        b: &Leaf,
        area: Area,
        list: usize,
        overlap: Option<Overlap>,
    ) -> Result<Self, TileError> {
        let h = ctx.header;
        let slot = if b.intrabc {
            None
        } else {
            let logical = b.ref_frame[list];
            if !(1..=7).contains(&logical) {
                return Err(TileError::Invalid("invalid prediction reference"));
            }
            Some(h.ref_frame_idx[logical as usize - 1])
        };
        let f = match slot {
            Some(id) => ctx.references[usize::from(id)]
                .as_deref()
                .ok_or(TileError::Invalid("missing prediction reference"))?,
            None => &ctx.result.frame,
        };
        let mv = b.mv[list];
        let (x, dx) = scale(area.x, mv[1], area.sx, h.width, f.width)?;
        let (y, dy) = scale(area.y, mv[0], area.sy, h.height, f.height)?;
        let last = if b.intrabc {
            [
                ((h.mi_cols * 4) >> area.sx) as i64 - 1,
                ((h.mi_rows * 4) >> area.sy) as i64 - 1,
            ]
        } else {
            [
                f.planes[area.plane].width as i64 - 1,
                f.planes[area.plane].height as i64 - 1,
            ]
        };
        let warp =
            if area.w < 8 || area.h < 8 || h.force_integer_mv || overlap.is_some() || b.intrabc {
                None
            } else if b.motion_mode == 2 {
                Warp::local(b)
            } else if matches!(b.modes[0], 16 | 24)
                && super::tiles::scale_factor(h.width, f.width) == 1 << 14
                && super::tiles::scale_factor(h.height, f.height) == 1 << 14
            {
                let global = h.global_motion[b.ref_frame[list] as usize - 1];
                if global.kind > 1 {
                    Warp::global(global.params)
                } else {
                    None
                }
            } else {
                None
            };
        let compound = b.compound.is_some() && overlap.is_none();
        let r0 = if f.bit_depth == 12 { 5 } else { 3 };
        let r1 = if compound { 7 } else { 14 - r0 };
        let shifts = [r0, r1, 14 - r0 - r1];
        let [vertical, horizontal] = b.interp_filter;
        if horizontal > 3 || vertical > 3 {
            return Err(TileError::Invalid("interpolation filter index"));
        }
        Ok(Self {
            slot,
            mv,
            last,
            shifts,
            warp,
            overlap,
            area,
            start: [x, y],
            step: [dx, dy],
            filters: [filter(horizontal, area.w), filter(vertical, area.h)],
        })
    }

    pub fn contains(&self, plane: usize, x: usize, y: usize) -> bool {
        self.area.contains(plane, x, y)
    }

    pub fn overlap_weight(&self, x: usize, y: usize) -> Option<i32> {
        let (i, n) = match self.overlap? {
            Overlap::Above => (y.checked_sub(self.area.y)?, self.area.h),
            Overlap::Left => (x.checked_sub(self.area.x)?, self.area.w),
        };
        let mask: &[i32] = match n {
            2 => &tables::OBMC_2,
            4 => &tables::OBMC_4,
            8 => &tables::OBMC_8,
            16 => &tables::OBMC_16,
            32 => &tables::OBMC_32,
            _ => return None,
        };
        mask.get(i).copied()
    }

    fn position(&self, x: usize, y: usize) -> [i64; 2] {
        [
            self.start[0] + (x as i64 - self.area.x as i64) * self.step[0],
            self.start[1] + (y as i64 - self.area.y as i64) * self.step[1],
        ]
    }

    pub fn center(&self, x: usize, y: usize) -> [i64; 2] {
        if self.warp.is_some() {
            return self.kernel(x, y).center;
        }
        self.position(x, y).map(|v| v >> 10)
    }

    fn kernel(&self, x: usize, y: usize) -> Kernel {
        if let Some(warp) = self.warp {
            return warp.kernel(
                [self.area.x, self.area.y],
                [x, y],
                (self.area.sx, self.area.sy),
            );
        }
        let pos = self.position(x, y);
        let [px, py] = pos.map(|v| ((v >> 6) & 15) as usize);
        Kernel {
            center: pos.map(|v| v >> 10),
            horizontal: [tables::SUBPEL[self.filters[0]][px]; 8],
            vertical: tables::SUBPEL[self.filters[1]][py],
        }
    }

    #[inline]
    fn sample(&self, src: &Plane, x: usize, y: usize) -> i32 {
        self.sample_with(src, x, y, |_| {})
    }

    #[inline]
    pub(super) fn sample_with(
        &self,
        src: &Plane,
        x: usize,
        y: usize,
        mut emit: impl FnMut(Read),
    ) -> i32 {
        let [r0, r1, post] = self.shifts;
        let [mx, my] = self.last;
        let mut tap = |u: i64, v: i64, h: i32, w: i32| {
            let at = (u.clamp(0, mx) as usize, v.clamp(0, my) as usize);
            let value = src.at(at.0, at.1);
            emit(Read::sample(
                at,
                (u as i32, v as i32),
                Tap::Fir([h as i16, w as i16]),
                value,
            ));
            i32::from(value)
        };
        // At integer phase a regular filter is a single tap of 128 in
        // each direction. Compound prediction retains the fractional bits.
        if self.warp.is_none() {
            let [u, v] = self.position(x, y);
            if ((u | v) >> 6) & 15 == 0 {
                return tap(u >> 10, v >> 10, 128, 128) << post;
            }
        }
        let k = self.kernel(x, y);
        let [cx, cy] = k.center;
        let mut sum = 0;
        for (j, &vertical) in k.vertical.iter().enumerate() {
            if vertical == 0 {
                continue;
            }
            let y = cy + j as i64 - 3;
            let mut line = 0;
            for (i, &horizontal) in k.horizontal[j].iter().enumerate() {
                if horizontal != 0 {
                    line += horizontal * tap(cx + i as i64 - 3, y, horizontal, vertical);
                }
            }
            sum += vertical * round2(line, r0);
        }
        round2(sum, r1)
    }
}

pub(super) fn compound_bits(kind: u8) -> Option<u32> {
    match kind {
        COMPOUND_AVERAGE => Some(1),
        COMPOUND_DISTANCE => Some(4),
        COMPOUND_DIFFWTD | COMPOUND_WEDGE => Some(6),
        _ => None,
    }
}

#[inline]
pub(super) fn blend(a: i32, b: i32, weight: i32, bits: u32, post: u32) -> i32 {
    round2(weight * a + ((1 << bits) - weight) * b, post + bits)
}

fn record(ctx: &mut Context<'_>, prediction: Prediction) {
    if let Some(slot) = prediction.slot {
        ctx.result.used |= 1 << slot;
    }
    if let Ok(rec) = &mut ctx.result.recording
        && let Err(error) = rec.observe(prediction)
    {
        // Discard partial observations while preserving the picture and the reason.
        ctx.result.recording = Err(error);
    }
}

fn source<'a>(
    current: &'a Frame,
    refs: &'a [Option<std::sync::Arc<Frame>>; 8],
    p: &Prediction,
) -> &'a Plane {
    let frame = match p.slot {
        Some(i) => refs[i as usize]
            .as_deref()
            .expect("prediction has a validated reference"),
        None => current,
    };
    &frame.planes[p.area.plane]
}

pub(super) fn predict(
    ctx: &mut Context<'_>,
    neighbors: &Neighbors<'_>,
    block: &Leaf,
) -> Result<(), TileError> {
    let mut weights = if let Some(index) = block.wedge_index {
        mask::wedge(
            block.width.into(),
            block.height.into(),
            index,
            block.wedge_sign,
        )
    } else if block.compound == Some(COMPOUND_DIFFWTD) {
        vec![0; usize::from(block.width) * usize::from(block.height)]
    } else {
        Vec::new()
    };
    for plane in 0..=2 * usize::from(block.chroma) {
        let area = Area::block(block, plane, ctx.seq.color_config);
        let w = usize::from(block.width) >> area.sx;
        let h = usize::from(block.height) >> area.sy;
        if !block.intrabc && (w < 4 || h < 4) {
            // A single chroma transform may cover several independently
            // predicted luma blocks (§5.11.33). Intra neighbours force the
            // current motion to cover the entire chroma block.
            let (x4, y4) = ((area.x << area.sx) / 4, (area.y << area.sy) / 4);
            let mut split = true;
            for y in 0..(area.h << area.sy) / 4 {
                for x in 0..(area.w << area.sx) / 4 {
                    if neighbors
                        .get(x4 + x, y4 + y)
                        .is_some_and(|b| !b.inter || b.intrabc)
                    {
                        split = false;
                    }
                }
            }
            if split {
                for (row, y) in (0..area.h).step_by(h).enumerate() {
                    for (col, x) in (0..area.w).step_by(w).enumerate() {
                        let sub = Area {
                            x: area.x + x,
                            y: area.y + y,
                            w,
                            h,
                            ..area
                        };
                        let b = neighbors.get(x4 + col, y4 + row).unwrap_or(block);
                        region(ctx, b, sub, &mut weights)?;
                    }
                }
                continue;
            }
        }
        region(ctx, block, area, &mut weights)?;
        if block.motion_mode == 1 {
            overlap(ctx, neighbors, block, area)?;
        }
    }
    Ok(())
}

fn region(
    ctx: &mut Context<'_>,
    b: &Leaf,
    area: Area,
    weights: &mut [u8],
) -> Result<(), TileError> {
    let first = Prediction::new(ctx, b, area, 0, None)?;
    let other = if let Some(kind) = b.compound {
        let bits = compound_bits(kind).ok_or(TileError::Invalid("unknown compound type"))?;
        Some((Prediction::new(ctx, b, area, 1, None)?, bits))
    } else {
        None
    };
    let post = first.shifts[2];
    let bits = ctx.result.frame.bit_depth;
    let max = (1 << bits) - 1;
    record(ctx, first);
    if let Some((second, _)) = other {
        record(ctx, second);
    }
    let constant_weight = match b.compound {
        Some(COMPOUND_DISTANCE) => Some(mask::distance(ctx, b)),
        Some(COMPOUND_AVERAGE) => Some(1),
        _ => None,
    };
    let mut intra = Vec::new();
    if let Some(mode) = b.interintra {
        intra.resize(area.w * area.h, 0);
        intra::inter_intra(&ctx.result.frame, b, area, mode, &mut intra);
    }
    let frame = &mut ctx.result.frame;
    let stride = frame.planes[area.plane].stride;
    let mut recording = ctx
        .result
        .recording
        .as_mut()
        .ok()
        .filter(|rec| rec.observes(area));
    for y in 0..area.h {
        for x in 0..area.w {
            let (u, v) = (area.x + x, area.y + y);
            let a = first.sample(source(frame, ctx.references, &first), u, v);
            let mut second = 0;
            let mut weight = 0;
            let sample = if let Some((p, denominator)) = other {
                second = p.sample(source(frame, ctx.references, &p), u, v);
                weight = constant_weight.unwrap_or_else(|| {
                    if area.plane == 0 && b.compound == Some(COMPOUND_DIFFWTD) {
                        weights[y * area.w + x] = mask::difference(
                            a,
                            second,
                            u32::from(bits - 8) + post,
                            b.mask_type != 0,
                        ) as u8;
                    }
                    mask::at(weights, area, x, y)
                });
                blend(a, second, weight, denominator, post)
            } else if let Some(mode) = b.interintra {
                second = intra[y * area.w + x];
                weight = if b.wedge_index.is_some() {
                    mask::at(weights, area, x, y)
                } else {
                    mask::intra(area, mode, x, y)
                };
                blend(second, round2(a, post).clamp(0, max), weight, 6, 0)
            } else {
                round2(a, post)
            };
            frame.planes[area.plane].set(u, v, sample.clamp(0, max) as u16);
            if let Some(rec) = &mut recording
                && let Some(cell) = rec.cell_mut(area.plane, stride, u, v)
            {
                cell.inter = [a, second];
                cell.weight = weight as u8;
            }
        }
    }
    Ok(())
}

fn overlap(
    ctx: &mut Context<'_>,
    neighbors: &Neighbors<'_>,
    b: &Leaf,
    area: Area,
) -> Result<(), TileError> {
    let (col, row) = (usize::from(b.x) / 4, usize::from(b.y) / 4);
    for pass in [Overlap::Above, Overlap::Left] {
        let above = matches!(pass, Overlap::Above);
        let (begin, end, count) = if above {
            // §7.11.3.9 compares block size *indices*. The only sizes before
            // BLOCK_8X8 are 4x4, 4x8 and 8x4. Both 4x16 and 16x4 use above.
            if !b.available[0][1] || area.w * area.h < 64 || row == 0 {
                continue;
            }
            (col, ctx.header.mi_cols, usize::from(b.width) / 4)
        } else {
            if !b.available[0][0] || col == 0 {
                continue;
            }
            (row, ctx.header.mi_rows, usize::from(b.height) / 4)
        };
        let mut start = begin;
        let mut remaining = count.ilog2().min(4);
        while remaining > 0 && start < (begin + count).min(end) {
            let candidate = if above {
                neighbors.get(start | 1, row - 1)
            } else {
                neighbors.get(col - 1, start | 1)
            };
            let Some(neighbor) = candidate else {
                break;
            };
            let dim = if above {
                neighbor.width
            } else {
                neighbor.height
            };
            let units = (usize::from(dim) / 4).clamp(2, 16);
            if neighbor.inter && !neighbor.intrabc {
                let span = (units * 4) >> if above { area.sx } else { area.sy };
                let region = if above {
                    Area {
                        x: (start * 4) >> area.sx,
                        w: span.min(area.w),
                        h: (area.h / 2).min(32 >> area.sy),
                        ..area
                    }
                } else {
                    Area {
                        y: (start * 4) >> area.sy,
                        h: span.min(area.h),
                        w: (area.w / 2).min(32 >> area.sx),
                        ..area
                    }
                };
                let p = Prediction::new(ctx, neighbor, region, 0, Some(pass))?;
                record(ctx, p);
                let src = ctx.references[usize::from(
                    p.slot
                        .ok_or(TileError::Invalid("overlap without reference"))?,
                )]
                .as_ref()
                .ok_or(TileError::Invalid("missing overlap reference"))?;
                let max = (1 << src.bit_depth) - 1;
                let dst = &mut ctx.result.frame.planes[area.plane];
                for y in region.y..region.y + region.h {
                    for x in region.x..region.x + region.w {
                        let value = p.sample(&src.planes[area.plane], x, y).clamp(0, max);
                        let weight = p
                            .overlap_weight(x, y)
                            .ok_or(TileError::Invalid("overlap mask extent"))?;
                        let prev = i32::from(dst.at(x, y));
                        dst.set(x, y, blend(prev, value, weight, 6, 0) as u16);
                    }
                }
                remaining -= 1;
            }
            start += units;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reference_scaling_preserves_centres_and_signed_subpixels() {
        assert_eq!(scale(3, 0, 0, 40, 40).unwrap(), (3 * 1024 + 32, 1024));
        assert_eq!(scale(0, -1, 0, 40, 40).unwrap(), (-96, 1024));
        assert_eq!(scale(0, -1, 1, 40, 40).unwrap(), (-32, 1024));
        assert_eq!(scale(0, 0, 0, 40, 80).unwrap(), (544, 2048));
        assert!(matches!(scale(0, 0, 0, 40, 81), Err(TileError::Invalid(_))));
    }

    #[test]
    fn filter_rows_are_dc_preserving() {
        for row in tables::SUBPEL.iter().flatten().chain(&tables::WARPED) {
            assert_eq!(row.iter().sum::<i32>(), 128);
        }
    }
}
