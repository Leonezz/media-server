//! AV2 §§7.16, 7.17.3 and 7.17.7. Apply both deblocking passes to an
//! unfiltered TIP output. Only immediate pictures with no refresh qualify.

use std::sync::Arc;

use super::{
    Av2ChromaFormat, Av2CodedFrame, DecodeError, Reconstruction, Subsampling,
    bridge::{Pixels, Planar},
    quantization::{tip_levels, tip_thresholds},
};

pub(super) fn filter(
    frame: &Av2CodedFrame,
    raw: rav2d::Picture,
) -> Result<Reconstruction, DecodeError> {
    let size = (raw.p.w as u32, raw.p.h as u32);
    let pixels = match raw.p.bpc {
        8 => Pixels::Eight(planes(frame, size, |c, y| raw.plane_row_u8(c, y))?),
        10 => Pixels::Ten(planes(frame, size, |c, y| raw.plane_row_u16(c, y))?),
        _ => return Err(DecodeError::InconsistentPicture),
    };
    Ok(Reconstruction::Planar(Arc::new(Planar {
        size,
        chroma: frame.config().syntax().prefix.chroma_format_idc,
        pixels,
    })))
}

fn planes<'a, T: Copy + Into<i32> + TryFrom<i32> + 'a>(
    frame: &Av2CodedFrame,
    size: (u32, u32),
    row: impl Fn(usize, usize) -> Option<&'a [T]>,
) -> Result<[Vec<T>; 3], DecodeError> {
    let seq = frame.config().syntax();
    let info = frame.info();
    let motion = info
        .prediction
        .and_then(|p| p.tip_motion)
        .ok_or(DecodeError::InconsistentPicture)?;
    let sharp = seq.sequence_inter_config.enable_tip_refinemv && motion.tip_sharp;
    let tiles = info
        .tile_info
        .as_ref()
        .ok_or(DecodeError::InconsistentPicture)?;
    let chroma = seq.prefix.chroma_format_idc;
    let depth = seq.prefix.bit_depth_idc;
    let levels = tip_levels(frame).ok_or(DecodeError::InconsistentPicture)?;
    let mut result = [Vec::new(), Vec::new(), Vec::new()];
    for (c, pixels) in result.iter_mut().enumerate() {
        if c != 0 && chroma == Av2ChromaFormat::Monochrome {
            break;
        }
        let sub = Subsampling::plane(chroma, c);
        let (w, h) = sub.size(size);
        let (w, h) = (w as usize, h as usize);
        pixels
            .try_reserve_exact(w * h)
            .map_err(|_| DecodeError::Limit)?;
        for y in 0..h {
            let source = row(c, y)
                .filter(|r| r.len() == w)
                .ok_or(DecodeError::InconsistentPicture)?;
            pixels.extend_from_slice(source);
        }
        let Some((quant, side)) = tip_thresholds(depth, levels[c]) else {
            continue;
        };
        let filter = Filter {
            quant: quant as i32,
            side: i32::from(side),
            max: (1 << depth.bits()) - 1,
            chroma: c != 0,
            block: if sharp { 8 } else { 16 },
            isolated: seq.sequence_filter_config.disable_loopfilters_across_tiles,
        };
        let (cols, rows) = tiles.tile_starts(seq, size, frame.header().obu_type, false);
        filter.pass(pixels, w, sub.x, cols, false)?;
        filter.pass(pixels, w, sub.y, rows, true)?;
    }
    Ok(result)
}

struct Filter {
    quant: i32,
    side: i32,
    max: i32,
    chroma: bool,
    block: usize,
    isolated: bool,
}

impl Filter {
    fn pass<T: Copy + Into<i32> + TryFrom<i32>>(
        &self,
        pixels: &mut [T],
        stride: usize,
        shift: usize,
        starts: impl Iterator<Item = u32>,
        horizontal: bool,
    ) -> Result<(), DecodeError> {
        let height = pixels.len() / stride;
        let (extent, length, normal, along) = if horizontal {
            (height, stride, stride, 1)
        } else {
            (stride, height, 1, stride)
        };
        let step = self.block >> shift;
        let positive = match step {
            4 => 1,
            8 => 3,
            _ if self.chroma => 4,
            _ => 6,
        };
        // In each pass the four-sample strips are disjoint. Iterate edges
        // first to consume the original tile starts in a single traversal.
        let mut starts = starts.peekable();
        for edge in (step..extent).step_by(step) {
            let luma = (edge << shift) as u32;
            let tile_edge = starts.next_if_eq(&luma).is_some();
            if tile_edge && self.isolated {
                continue;
            }
            let boundary = if horizontal {
                luma.is_multiple_of(64)
            } else {
                tile_edge
            };
            let negative = if boundary && self.chroma {
                positive.min(2)
            } else {
                positive
            };
            for pos in (0..length).step_by(4) {
                let origin = edge * normal + pos * along;
                // Admission requires complete 8x8 luma regions. Even the
                // last partial block then has 8 luma or 4 chroma samples.
                let at = |right: bool, d: usize, lane: usize| {
                    let q = origin + lane * along;
                    if right {
                        q + d * normal
                    } else {
                        q - (d + 1) * normal
                    }
                };
                let width = self.choice(negative, positive, |right, d, lane| {
                    pixels[at(right, d, lane)].into()
                });
                if width == 0 {
                    continue;
                }
                // §9.2. Widths 5 and 7 are unreachable. TIP never uses
                // a block larger than 16 and thus never selects width 8.
                const Q_MULT: [i32; 6] = [32, 25, 19, 19, 18, 18];
                const W_MULT: [i32; 6] = [85, 51, 37, 28, 23, 20];
                const DF_SHIFT: u32 = 8;
                let limit = self.quant * Q_MULT[width - 1];
                for lane in 0..4 {
                    let read = |right, d| -> i32 { pixels[at(right, d, lane)].into() };
                    let delta = (4
                        * (read(false, 1) - read(true, 1) + 3 * (read(true, 0) - read(false, 0))))
                    .clamp(-limit, limit);
                    for (right, n) in [(false, negative.min(width)), (true, width)] {
                        let factor = delta * W_MULT[n - 1];
                        for d in 0..n {
                            let change =
                                (factor * (n - d) as i32 + (1 << (2 + DF_SHIFT))) >> (3 + DF_SHIFT);
                            let p = &mut pixels[at(right, d, lane)];
                            let value = (*p).into() + if right { -change } else { change };
                            *p = T::try_from(value.clamp(0, self.max))
                                .map_err(|_| DecodeError::InconsistentPicture)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    // §7.17.7.2. The decision for all four samples uses the two ends.
    fn choice(
        &self,
        negative: usize,
        positive: usize,
        read: impl Fn(bool, usize, usize) -> i32,
    ) -> usize {
        let deviation = |right: bool, d: usize| {
            let endpoint = |lane| {
                let s = |dist| read(right, dist, lane);
                if d == 0 {
                    (s(1) - 2 * s(0) + read(!right, 0, lane)).abs()
                } else {
                    (s(0) - s(d) - d as i32 * (s(0) - s(1))).abs()
                }
            };
            (endpoint(0) + endpoint(3) + 1) >> 1
        };
        let outer = deviation(false, 2).max(deviation(true, 2));
        if outer > self.side {
            return 0;
        }
        if positive == 1 || outer > self.side >> 2 {
            return 1;
        }
        let inner = deviation(false, 0) + deviation(true, 0);
        if inner > self.quant * 4 {
            return 1;
        }
        if outer > self.side >> 3 || inner > self.quant * 3 {
            return 2;
        }
        let end = |dist| {
            let threshold = (self.side * dist as i32) >> 4;
            (negative >= dist && deviation(false, dist) > threshold)
                || deviation(true, dist) > threshold
        };
        if end(3) {
            return 2;
        }
        // Only the entries for distances 4 and 6 of §9.2 Q_First apply.
        let mut previous = 3;
        for (dist, first) in [(4, 45), (6, 40)] {
            if dist > positive {
                break;
            }
            if inner * 16 > self.quant * first || end(dist) {
                return previous;
            }
            previous = dist;
        }
        positive
    }
}
