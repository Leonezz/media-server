//! AV2 v1.0.0 §§5.20.2.1, 5.20.5.2. Every superblock is inactive.
//! Its blocks use one reference, zero motion, sharp interpolation and
//! no residual. The rounded start is recomputed at each block origin.

use super::{Av2ChromaFormat, Av2SequenceHeader, DecodeError};
use codec_aom::InterpolationFilter;

const SCALE_BITS: usize = 14;
const STEP_BITS: usize = 10;
const PHASE_BITS: usize = 4;
const PHASES: usize = 1 << PHASE_BITS;
const TAPS: usize = 8;
const CENTER: usize = TAPS / 2 - 1;
const INTER_ROUND_0: usize = 3;
const INTER_ROUND_1: usize = 11;

#[derive(Clone, Copy)]
struct Block {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

impl Block {
    // §5.20.3.2. Implied boundary partitions take precedence over
    // BRU_INACTIVE. Only squares and their 2:1 halves are reachable.
    fn visit(
        self,
        width: usize,
        height: usize,
        leaf: &mut impl FnMut(Self) -> Result<(), DecodeError>,
    ) -> Result<(), DecodeError> {
        let Self { x, y, w, h } = self;
        if x >= width || y >= height {
            return Ok(());
        }
        let rows = y + h / 2 < height;
        let cols = x + w / 2 < width;
        if rows && cols {
            return leaf(self);
        }
        // §9.2 leaves exactly one allowed split at a 64x128 or
        // 128x256 boundary (and their transposes). This also precedes
        // the inactive block's default PARTITION_NONE.
        if (w == h && !rows) || (w < h && (h >= 128 || !rows || (w >= 16 && x + w / 4 >= width))) {
            let half = Self { h: h / 2, ..self };
            half.visit(width, height, leaf)?;
            Self {
                y: y + h / 2,
                ..half
            }
            .visit(width, height, leaf)
        } else if (w == h && !cols)
            || (w > h && (w >= 128 || !cols || (h >= 16 && y + h / 4 >= height)))
        {
            let half = Self { w: w / 2, ..self };
            half.visit(width, height, leaf)?;
            Self {
                x: x + w / 2,
                ..half
            }
            .visit(width, height, leaf)
        } else {
            leaf(self)
        }
    }
}

// §7.13.3.17. Scale uses luma dimensions on all planes. The 1/16-pel
// half-sample offset is included before both rounding operations.
#[derive(Clone, Copy)]
struct Scale(usize);
impl Scale {
    fn new(source: u32, target: u32) -> Self {
        Self((((source << SCALE_BITS) + target / 2) / target) as usize)
    }
    fn axis(self, origin: usize, span: usize) -> Axis {
        const HALF: u64 = 1 << (PHASE_BITS - 1);
        const SHIFT: usize = SCALE_BITS + PHASE_BITS - STEP_BITS;
        let orig = ((origin as u64) << PHASE_BITS) + HALF;
        let base = orig * self.0 as u64 - (HALF << SCALE_BITS);
        let start =
            ((base + (1 << (SHIFT - 1))) >> SHIFT) as usize + (1 << (STEP_BITS - PHASE_BITS - 1));
        let step = (self.0 + (1 << (SCALE_BITS - STEP_BITS - 1))) >> (SCALE_BITS - STEP_BITS);
        let filter = InterpolationFilter::EightTapSharp.kernels(span);
        Axis {
            start,
            step,
            filter,
        }
    }
}

struct Axis {
    start: usize,
    step: usize,
    filter: &'static [[i32; TAPS]; PHASES],
}

impl Axis {
    fn point(&self, i: usize) -> (usize, &[i32; TAPS]) {
        let p = self.start + i * self.step;
        let phase = (p >> (STEP_BITS - PHASE_BITS)) & (PHASES - 1);
        (p >> STEP_BITS, &self.filter[phase])
    }
}

// §§7.13.3.16–18. Intermediate values are signed. Only the second
// convolution is clipped to the sample range. The scratch rows are
// shared by all blocks and never exceed one scaled superblock.
pub(super) fn predict<'a, T: Copy + Default + Into<i32> + TryFrom<i32> + 'a>(
    seq: &Av2SequenceHeader,
    input: (u32, u32),
    size: (u32, u32),
    row: impl Fn(usize, usize) -> Option<&'a [T]>,
) -> Result<[Vec<T>; 3], DecodeError> {
    let sb = seq.frame_superblock_size(false) as usize;
    let width = size.0.next_multiple_of(8) as usize;
    let height = size.1.next_multiple_of(8) as usize;
    let sx = Scale::new(input.0, size.0);
    let sy = Scale::new(input.1, size.1);
    let max = (1 << seq.prefix.bit_depth()) - 1;
    let mut planes = [Vec::new(), Vec::new(), Vec::new()];
    let mut tmp = Vec::new();
    for (c, dst) in planes.iter_mut().enumerate() {
        if c != 0 && seq.prefix.chroma_format_idc == Av2ChromaFormat::Monochrome {
            break;
        }
        let sub = usize::from(c != 0);
        let stride = width >> sub;
        let src_width = input.0.next_multiple_of(8) as usize >> sub;
        let src_height = input.1.next_multiple_of(8) as usize >> sub;
        dst.resize(stride * (height >> sub), T::default());
        let mut filter = |block: Block| -> Result<(), DecodeError> {
            let x0 = block.x >> sub;
            let y0 = block.y >> sub;
            let w = block.w.min(width - block.x) >> sub;
            let h = block.h.min(height - block.y) >> sub;
            let x = sx.axis(x0, block.w >> sub);
            let y = sy.axis(y0, block.h >> sub);
            let first = y.point(0).0;
            let last = y.point(h - 1).0;
            tmp.resize(w * (last - first + TAPS), 0i32);
            for (j, dest) in tmp.chunks_exact_mut(w).enumerate() {
                let r = (first + j).saturating_sub(CENTER).min(src_height - 1);
                let samples = row(c, r)
                    .filter(|s| s.len() == src_width)
                    .ok_or(DecodeError::InconsistentPicture)?;
                for (i, sample) in dest.iter_mut().enumerate() {
                    let (p, taps) = x.point(i);
                    let sum: i32 = taps
                        .iter()
                        .enumerate()
                        .map(|(t, f)| {
                            let col = (p + t).saturating_sub(CENTER).min(src_width - 1);
                            f * samples[col].into()
                        })
                        .sum();
                    *sample = (sum + (1 << (INTER_ROUND_0 - 1))) >> INTER_ROUND_0;
                }
            }
            for j in 0..h {
                let (p, taps) = y.point(j);
                let start = (y0 + j) * stride + x0;
                for (i, sample) in dst[start..start + w].iter_mut().enumerate() {
                    let sum: i32 = taps
                        .iter()
                        .enumerate()
                        .map(|(t, f)| f * tmp[(p - first + t) * w + i])
                        .sum();
                    let rounded = (sum + (1 << (INTER_ROUND_1 - 1))) >> INTER_ROUND_1;
                    *sample = T::try_from(rounded.clamp(0, max))
                        .map_err(|_| DecodeError::InconsistentPicture)?;
                }
            }
            Ok(())
        };
        for y in (0..height).step_by(sb) {
            for x in (0..width).step_by(sb) {
                Block { x, y, w: sb, h: sb }.visit(width, height, &mut filter)?;
            }
        }
    }
    Ok(planes)
}
