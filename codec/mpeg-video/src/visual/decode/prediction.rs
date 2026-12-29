//! Intra DC/AC prediction (ISO/IEC 14496-2 §7.4.3). Neighbours are
//! located in block order even when the output uses field DCT.
use super::{
    ComponentPlane,
    quant::{Quantiser, dc_scale},
};
use crate::{
    VideoError, VideoResult,
    raster::MacroblockMut,
    transform::{self, ALTERNATE_VERTICAL},
    visual::{
        block::Block,
        picture::{BLOCKS, Macroblock, SAMPLE_BITS},
    },
};
use codec_dct::{AREA, SIDE, ZIG_ZAG};
use std::num::NonZeroU8;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

// Scan position to raster index. The shared vertical scan is also used
// when the picture's alternate_vertical_scan_flag overrides AC prediction.
#[rustfmt::skip]
const ALTERNATE_HORIZONTAL: [usize; AREA] = [
     0,  1,  2,  3,  8,  9, 16, 17,
    10, 11,  4,  5,  6,  7, 15, 14,
    13, 12, 19, 18, 24, 25, 32, 33,
    26, 27, 20, 21, 22, 23, 28, 29,
    30, 31, 34, 35, 40, 41, 48, 49,
    42, 43, 36, 37, 38, 39, 44, 45,
    46, 47, 50, 51, 56, 57, 58, 59,
    52, 53, 54, 55, 60, 61, 62, 63,
];

#[derive(Clone, Copy)]
struct Edge {
    // DC is reconstructed. AC stays in the quantised domain until the
    // receiving block's quantiser is known.
    dc: i16,
    quant: NonZeroU8,
    row: [i16; SIDE - 1],
    column: [i16; SIDE - 1],
}

impl Edge {
    const UNAVAILABLE: Self = Self {
        dc: 1 << (SAMPLE_BITS + 2),
        quant: NonZeroU8::MIN,
        row: [0; SIDE - 1],
        column: [0; SIDE - 1],
    };

    fn new(dc: i16, quant: NonZeroU8, levels: &[i16; AREA]) -> Self {
        Self {
            dc,
            quant,
            row: std::array::from_fn(|i| levels[i + 1]),
            column: std::array::from_fn(|i| levels[(i + 1) * SIDE]),
        }
    }
}

#[derive(Clone, Copy)]
enum Prediction {
    Left(Edge),
    Top(Edge),
}

impl Prediction {
    fn select(left: Edge, diagonal: Edge, top: Edge) -> Self {
        if left.dc.abs_diff(diagonal.dc) < diagonal.dc.abs_diff(top.dc) {
            Self::Top(top)
        } else {
            Self::Left(left)
        }
    }

    fn scan(self, ac: bool, vertical: bool) -> &'static [usize; AREA] {
        if vertical {
            &ALTERNATE_VERTICAL
        } else if !ac {
            &ZIG_ZAG
        } else {
            match self {
                Self::Left(_) => &ALTERNATE_VERTICAL,
                Self::Top(_) => &ALTERNATE_HORIZONTAL,
            }
        }
    }

    fn recover(
        self,
        levels: &mut [i16; AREA],
        plane: ComponentPlane,
        quant: NonZeroU8,
        ac: bool,
    ) -> i16 {
        let (source, values, step) = match self {
            Self::Left(e) => (e, e.column, SIDE),
            Self::Top(e) => (e, e.row, 1),
        };
        let scale = dc_scale(plane, quant);
        // §7.4.3.4 saturates the predicted levels *before* storing
        // the edges for later neighbours. §7.4.4.4 independently
        // saturates reconstructed coefficients after inverse quantisation.
        let dc = i32::from(levels[0]) + rounded(i32::from(source.dc), scale);
        levels[0] = transform::saturate(i64::from(dc));
        if ac {
            for (i, v) in values.into_iter().enumerate() {
                let old = i32::from(v) * i32::from(source.quant.get());
                let delta = &mut levels[(i + 1) * step];
                let predicted = i32::from(*delta) + rounded(old, i32::from(quant.get()));
                *delta = transform::saturate(i64::from(predicted));
            }
        }
        transform::saturate(i64::from(levels[0]) * i64::from(scale))
    }
}

fn rounded(n: i32, d: i32) -> i32 {
    (n + n.signum() * (d / 2)) / d
}

fn unpack(block: Option<&Block>, scan: &[usize; AREA]) -> [i16; AREA] {
    let mut levels = [0; AREA];
    if let Some(block) = block {
        let mut pos = 0;
        if let Some(dc) = block.dc() {
            levels[0] = dc.delta();
            pos = 1;
        }
        // Block construction has already checked each run against AREA.
        for event in block.coefficients() {
            pos += usize::from(event.run());
            levels[scan[pos]] = event.level().get();
            pos += 1;
        }
    }
    levels
}

type Edges = [Edge; BLOCKS];

pub(super) struct Predictors {
    columns: usize,
    // One complete row plus the diagonal macroblock. Do not overwrite
    // that slot until all six blocks of the new macroblock are ready.
    previous: Vec<Edges>,
}

impl Predictors {
    pub(super) fn new(columns: u16) -> Self {
        let columns = usize::from(columns);
        Self {
            columns,
            previous: vec![[Edge::UNAVAILABLE; BLOCKS]; columns + 1],
        }
    }

    fn neighbour(&self, index: usize, start: usize, distance: usize) -> &Edges {
        if distance > index - start {
            &[Edge::UNAVAILABLE; BLOCKS]
        } else {
            &self.previous[(index - distance) % self.previous.len()]
        }
    }

    pub(super) fn reconstruct(
        &mut self,
        target: &mut MacroblockMut<'_>,
        mb: &Macroblock,
        packet_start: u32,
        vertical: bool,
        quantiser: &Quantiser,
    ) -> VideoResult<()> {
        let at = target.address();
        let index = at.row * self.columns + at.column;
        let start = packet_start as usize;
        let above = self.neighbour(index, start, self.columns);
        let (left, diagonal) = if at.column == 0 {
            (&[Edge::UNAVAILABLE; BLOCKS], &[Edge::UNAVAILABLE; BLOCKS])
        } else {
            (
                self.neighbour(index, start, 1),
                self.neighbour(index, start, self.columns + 1),
            )
        };
        let ac = mb.ac_pred_flag();
        let mut current = [Edge::UNAVAILABLE; BLOCKS];
        for (i, block) in mb.blocks().iter().enumerate() {
            let prediction = match i {
                0 => Prediction::select(left[1], diagonal[3], above[2]),
                1 => Prediction::select(current[0], above[2], above[3]),
                2 => Prediction::select(left[3], left[1], current[0]),
                3 => Prediction::select(current[2], current[0], current[1]),
                _ => Prediction::select(left[i], diagonal[i], above[i]),
            };
            // An absent block carries zero *differences*. It can still
            // reconstruct nonzero DC and AC from its selected neighbour.
            let mut levels = unpack(block.as_ref(), prediction.scan(ac, vertical));
            let dc = prediction.recover(
                &mut levels,
                ComponentPlane::for_block(i as u8),
                mb.quant(),
                ac,
            );
            current[i] = Edge::new(dc, mb.quant(), &levels);
            let input = quantiser.intra(dc, &levels, mb.quant());
            target
                .add_block(
                    mb.dct_type().unwrap_or(false),
                    i as u8,
                    transform::inverse(&input),
                )
                .ctx(VideoError::Block, |e| {
                    frame!(
                        "mpeg_video.block",
                        row = at.row,
                        column = at.column,
                        index = i
                    )
                    .with_reason(e.diagnostic())
                })?;
        }
        let slot = index % self.previous.len();
        self.previous[slot] = current;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(dc: i16, q: u8) -> Edge {
        Edge {
            dc,
            quant: NonZeroU8::new(q).unwrap(),
            ..Edge::UNAVAILABLE
        }
    }

    #[test]
    fn ties_use_left_and_the_vop_can_override_the_ac_scan() {
        let left = edge(1200, 4);
        let diagonal = edge(1000, 4);
        let top = edge(800, 4);
        let tied = Prediction::select(left, diagonal, top);
        assert!(matches!(tied, Prediction::Left(_)));
        assert_eq!(tied.scan(false, false), &ZIG_ZAG);
        assert_eq!(tied.scan(true, false), &ALTERNATE_VERTICAL);
        let above = Prediction::select(left, edge(1100, 4), top);
        assert!(matches!(above, Prediction::Top(_)));
        assert_eq!(above.scan(true, false), &ALTERNATE_HORIZONTAL);
        assert_eq!(above.scan(true, true), &ALTERNATE_VERTICAL);
        assert_eq!(above.scan(false, true), &ALTERNATE_VERTICAL);
        let mut scan = ALTERNATE_HORIZONTAL;
        scan.sort_unstable();
        assert_eq!(scan, std::array::from_fn(|i| i));
    }

    #[test]
    fn both_axes_rescale_ac_with_signed_half_steps_and_preserve_the_other_axis() {
        let mut source = edge(1204, 3);
        source.row[..2].copy_from_slice(&[1, -3]);
        source.column[..2].copy_from_slice(&[-1, 3]);
        let mut levels = [0; AREA];
        levels[1] = 7;
        levels[SIDE] = 10;
        let q = NonZeroU8::new(2).unwrap();
        let dc = Prediction::Top(source).recover(&mut levels, ComponentPlane::Luma, q, true);
        assert_eq!(dc, 1208);
        assert_eq!((levels[1], levels[2], levels[SIDE]), (9, -5, 10));
        levels[0] = 0;
        Prediction::Left(source).recover(&mut levels, ComponentPlane::Luma, q, true);
        assert_eq!((levels[SIDE], levels[2 * SIDE], levels[1]), (8, 5, 9));
    }

    #[test]
    fn saturated_prediction_is_the_next_neighbours_input() {
        let mut source = edge(2047, 31);
        source.row[..2].copy_from_slice(&[2047, -2048]);
        let mut levels = [0; AREA];
        levels[0] = 2047;
        let q = NonZeroU8::MIN;
        let dc = Prediction::Top(source).recover(&mut levels, ComponentPlane::Luma, q, true);
        assert_eq!(&levels[..3], &[2047, 2047, -2048]);
        let stored = Edge::new(dc, q, &levels);
        let mut next = [0; AREA];
        Prediction::Top(stored).recover(&mut next, ComponentPlane::Luma, source.quant, true);
        // 2047 / 46 is exactly 44.5, rounded away from zero.
        assert_eq!(&next[..3], &[45, 66, -66]);
    }

    #[test]
    fn a_new_packet_in_mid_row_excludes_the_previous_diagonal() {
        let mut history = Predictors::new(3);
        for i in 1..=4 {
            history.previous[i % 4][0] = edge(i as i16, 2);
        }
        // 5 is directly below the first macroblock (2) of this packet.
        assert_eq!(history.neighbour(5, 2, 1)[0].dc, 4);
        assert_eq!(history.neighbour(5, 2, 3)[0].dc, 2);
        assert_eq!(history.neighbour(5, 2, 4)[0].dc, 1024);
        assert_eq!(history.neighbour(5, 1, 4)[0].dc, 1);
    }
}
