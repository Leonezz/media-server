//! Per-unit evidence. A caller owns the decoded unit, including a hidden
//! reconstruction. Observing must never change the probabilities or slots.
use std::sync::Arc;

pub use crate::decode::block::*;
pub use crate::decode::header::{ColorConfig, FrameHeader, LoopFilter, Segmentation};
pub use crate::decode::inter::Position;
pub use crate::decode::picture::{Frame, FramePlane};
pub use crate::decode::tables::{NUM_4X4_HIGH, NUM_4X4_WIDE, SUBPEL_FILTERS};
use crate::decode::{tables, tiles};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Capture {
    #[default]
    Off,
    Map,
    Samples,
}

pub struct Unit {
    pub header: FrameHeader,
    pub frame: Arc<Frame>,
    /// Native slot numbers that actually supplied prediction samples.
    pub used_slots: u8,
    pub inspection: Option<Inspection>,
}

impl Unit {
    pub fn shown(&self) -> bool {
        self.header.show_frame || self.header.show_existing_frame.is_some()
    }
}

pub struct Inspection {
    pub segmentation: Segmentation,
    pub filter: LoopFilter,
    pub dequant: [[[i32; 2]; 2]; 8],
    pub quantizers: [u8; 8],
    pub leaves: Vec<Leaf>,
    addresses: Vec<u32>,
    cols: usize,
    path: [u8; 4],
    pub samples: Option<Samples>,
}

pub struct Leaf {
    pub x: usize,
    pub y: usize,
    pub have_above: bool,
    pub have_left: bool,
    /// PARTITION_NONE/HORZ/VERT/SPLIT from 64 down to 8. 255 means terminal.
    pub path: [u8; 4],
    /// Includes the original skip decision, before the EOB shortcut for deblocking.
    pub mode: MiInfo,
    pub predictions: Vec<Prediction>,
}

impl Leaf {
    pub fn size(&self) -> (usize, usize) {
        let i = self.mode.size as usize;
        (
            usize::from(NUM_4X4_WIDE[i]) * 4,
            usize::from(NUM_4X4_HIGH[i]) * 4,
        )
    }
}

#[derive(Clone, Copy)]
pub struct Prediction {
    pub plane: u8,
    pub list: u8,
    pub x: usize,
    pub y: usize,
    pub mv: Mv,
    pub pos: Position,
}

#[derive(Clone, Copy, Default)]
pub struct Cell {
    pub prediction: u16,
    /// The two filtered predictions, before compound averaging.
    pub inter: [u16; 2],
    pub level: i32,
    pub dequantized: i32,
    pub residual: i32,
}

pub struct Samples {
    pub references: [Option<Arc<Frame>>; 3],
    pub before: Frame,
    pub planes: [Vec<Cell>; 3],
}

impl Inspection {
    pub(crate) fn begin(
        frame: &Frame,
        hdr: &FrameHeader,
        state: &crate::decode::header::HeaderState,
        refs: &[Option<Arc<Frame>>; 3],
        capture: Capture,
    ) -> Option<Self> {
        if capture == Capture::Off {
            return None;
        }
        let cols = frame.width.div_ceil(8);
        let rows = frame.height.div_ceil(8);
        let seg = &state.segmentation;
        // Cells, both reconstructed planes, three source frames, and at
        // most twelve distinct prediction records per 8x8 luma region.
        let sample_bytes =
            |f: &Frame| f.planes.iter().map(|p| p.data.len()).sum::<usize>() * size_of::<u16>();
        let retained = sample_bytes(frame) * (2 + size_of::<Cell>() / size_of::<u16>())
            + refs
                .iter()
                .flatten()
                .map(|f| sample_bytes(f))
                .sum::<usize>()
            + rows * cols * 12 * size_of::<Prediction>();
        let samples =
            (capture == Capture::Samples && retained <= 128 * 1024 * 1024).then(|| Samples {
                references: refs.clone(),
                before: Frame::default(),
                planes: std::array::from_fn(|p| vec![Cell::default(); frame.planes[p].data.len()]),
            });
        Some(Self {
            segmentation: seg.clone(),
            filter: state.loop_filter.clone(),
            dequant: tiles::dequant_factors(hdr, seg, frame.color.bit_depth),
            quantizers: std::array::from_fn(|s| tiles::q_index(hdr, seg, s as u8) as u8),
            leaves: Vec::new(),
            addresses: vec![u32::MAX; cols * rows],
            cols,
            path: [255; 4],
            samples,
        })
    }

    pub fn leaf(&self, x: usize, y: usize) -> Option<(usize, &Leaf)> {
        let (row, col) = (y / 8, x / 8);
        if col >= self.cols {
            return None;
        }
        let index = *self
            .addresses
            .get(row.checked_mul(self.cols)?.checked_add(col)?)? as usize;
        Some((index, self.leaves.get(index)?))
    }

    pub(crate) fn partition(&mut self, depth: usize, partition: u8) {
        self.path[depth] = partition;
        self.path[depth + 1..].fill(255);
    }

    pub(crate) fn block(&mut self, b: &tiles::Block, mode: MiInfo) {
        let leaf = Leaf {
            x: b.mi_col * 8,
            y: b.mi_row * 8,
            have_left: b.avail_l,
            have_above: b.avail_u,
            path: self.path,
            mode,
            predictions: if self.samples.is_some() && mode.is_inter() {
                Vec::with_capacity(if mode.size < BLOCK_8X8 { 12 } else { 6 })
            } else {
                Vec::new()
            },
        };
        let (w, h) = leaf.size();
        let right = (b.mi_col + w.div_ceil(8)).min(self.cols);
        for row in b.mi_row..(b.mi_row + h.div_ceil(8)).min(self.addresses.len() / self.cols) {
            self.addresses[row * self.cols + b.mi_col..row * self.cols + right]
                .fill(self.leaves.len() as u32);
        }
        self.leaves.push(leaf);
    }

    pub(crate) fn prediction(&mut self, p: Prediction) {
        if self.samples.is_some()
            && let Some(block) = self.leaves.last_mut()
        {
            block.predictions.push(p);
        }
    }
}

pub fn transform_type(plane: usize, tx: u8, lossless: bool, inter: bool, mode: u8) -> u8 {
    if plane > 0 || tx == 3 || lossless || inter {
        crate::decode::transform::DCT_DCT
    } else {
        tables::MODE_TO_TX_TYPE[usize::from(mode)]
    }
}

pub fn scan(tx: u8, kind: u8) -> &'static [u16] {
    crate::decode::tokens::scan(tx, kind).0
}
