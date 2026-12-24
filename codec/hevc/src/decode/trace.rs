//! Optional synchronous evidence at one coded luma position. Observations
//! are tentative until the access unit succeeds. Borrowed arrays contain the
//! samples actually seen by the kernel, at the indicated stage.

use super::{Image, Motion, Rect};
use crate::slice::Weight;
use wire_codec::BitSpan;

pub struct Watch<'a> {
    /// Coded coordinates, before the SPS conformance crop.
    pub point: (usize, usize),
    pub observer: &'a mut dyn Observer,
}

pub trait Observer {
    fn prediction(&mut self, unit: Prediction);
    fn residual(&mut self, block: Residual<'_>);
    fn inputs(&mut self, c: usize, reads: Inputs<'_>);
    fn stage(&mut self, stage: Stage, image: &Image);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    BeforeDeblocking,
    Deblocked,
    AfterSao,
}

/// Physical input consumed by CABAC for the selected CU. A bin can use
/// bits already in the arithmetic registers, so the enclosing substream
/// identifies the shared prefix needed for an independent replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Origin {
    pub segment: usize,
    pub substream: usize,
    pub ctu_address: usize,
    pub substream_offset: u32,
    pub cu: BitSpan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateSource {
    Neighbor(&'static str),
    Temporal,
    Pair(usize, usize),
    Zero,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Candidate {
    pub source: CandidateSource,
    pub motion: [Option<Motion>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Predictor {
    pub candidates: [(CandidateSource, [i16; 2]); 2],
    pub selected: usize,
    /// Raw difference is in whole samples if integer_mv, otherwise quarter samples.
    pub mvd: [i32; 2],
    pub integer_mv: bool,
    pub inferred_zero: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Temporal {
    pub list: usize,
    pub index: usize,
    pub position: (usize, usize),
    pub vector: (usize, Motion),
    pub reference_poc: i64,
    /// Clipped td and tb, and the fixed-point scaling factor.
    pub scale: Option<[i32; 3]>,
    pub destination: usize,
    pub predictor: [i16; 2],
}

#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Pcm,
    Palette {
        entries: u8,
        reused: u8,
        escape: bool,
        transpose: bool,
    },
    Intra {
        mode: u8,
        most_probable: [u8; 3],
        selected: Option<usize>,
    },
    Merge {
        selected: usize,
        candidates: Vec<Candidate>,
        suppressed_l1: bool,
        integer_mv: [bool; 2],
    },
    Amvp {
        lists: [Option<Predictor>; 2],
        suppressed_l1: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Prediction {
    pub rect: Rect,
    pub partition: &'static str,
    pub index: usize,
    pub decision: Decision,
    pub motion: [Option<Motion>; 2],
    pub weights: Option<[Option<[Weight; 3]>; 2]>,
    pub temporal: Vec<Temporal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    Diagonal,
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransformKind {
    Dct,
    Dst,
    Skip,
    Bypass,
}

/// Only materialized at an observed sample. Joint transforms cannot
/// report their final residual until all three planes have been decoded.
pub struct Transform {
    pub kind: TransformKind,
    pub qp: Option<i32>,
    pub scan: Scan,
    pub scan_to_raster: &'static [u16],
    pub levels: Vec<i32>,
    pub dequantized: Option<Vec<i32>>,
    pub before_modification: Option<Vec<i32>>,
}

pub enum ResidualInput {
    Transform(Transform),
    /// A nonzero share of the same TU's luma residual. A chroma
    /// transform contributes only if its own coded block flag was set.
    CrossComponent {
        scale: i8,
        transform: Option<Transform>,
    },
    /// Residual in the coded colour space after RDPCM and any
    /// cross-component prediction, before the inverse colour transform.
    AdaptiveColour {
        transform: Option<Transform>,
        scale: Option<i8>,
        before: Vec<i32>,
        bypass: bool,
    },
}

/// Evidence for each direct palette sample in displayed component order.
/// An escape is raw when bypassed and quantized otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteSample {
    Entry { index: u8, predictor: Option<u8> },
    Escape { value: u16, qp: Option<u8> },
}

pub enum Residual<'a> {
    Pcm(Rect),
    Palette {
        c: usize,
        rect: Rect,
        samples: Vec<PaletteSample>,
    },
    Skip(Rect),
    NoTree(Rect),
    Uncoded {
        c: usize,
        rect: Rect,
    },
    Applied {
        c: usize,
        rect: Rect,
        input: ResidualInput,
        predictor: &'a [u16],
        residual: &'a [i32],
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sample {
    pub at: (usize, usize),
    pub value: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tap {
    pub sample: Sample,
    pub requested: (i32, i32),
    pub weights: [i16; 2],
}

pub enum Inputs<'a> {
    Intra {
        rect: Rect,
        mode: u8,
        top: &'a [Option<u16>],
        left: &'a [Option<u16>],
        corner: Option<u16>,
    },
    Inter {
        list: usize,
        motion: Motion,
        frame: u32,
        before_filter: bool,
        image: &'a Image,
        phase: [u8; 2],
        interpolated: i32,
        fractional_bits: u8,
        taps: &'a [Tap],
    },
    Deblock {
        vertical: bool,
        edge: (usize, usize),
        order: u64,
        strength: u8,
        before: u16,
        after: u16,
        samples: &'a [Sample],
    },
    Sao {
        edge_class: Option<u8>,
        offset: i16,
        center: Sample,
        after: u16,
        neighbors: &'a [Sample],
    },
}
