//! A bounded observation of one luma point and its co-sited chroma. Lists
//! of arithmetic inputs are filled by the prediction and filtering kernels
//! themselves, before any sample is overwritten.

use super::{DecodeError::Invalid, Geometry, Motion, Pixels, Rect, Result};

#[derive(Debug, PartialEq, Eq)]
pub struct Sample {
    /// Half-open physical bit range in the complete slice NAL. A CAVLC
    /// skip refers to the run that drove it. An entirely implicit arithmetic
    /// decision that retired no bits has no independent range.
    pub origin: Option<std::ops::Range<u64>>,
    pub point: (u32, u32),
    pub unit: Unit,
    pub planes: Vec<PlaneSample>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Unit {
    pub rect: Rect,
    pub index: u8,
    pub sub_index: Option<u8>,
    pub method: Method,
    pub motion: [Option<Motion>; 2],
    pub predictors: [Option<Predictor>; 2],
    pub collocated: Option<Collocated>,
    pub weighting: Weighting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Pcm,
    Intra {
        mode: u8,
        predicted: Option<u8>,
        remaining: Option<u8>,
    },
    Inter,
    Skip {
        forced_zero: bool,
    },
    SpatialDirect {
        zero_fallback: bool,
        col_zero: bool,
    },
    TemporalDirect,
}

impl Unit {
    pub(super) fn new(rect: Rect, index: u8, method: Method) -> Self {
        Self {
            rect,
            index,
            method,
            sub_index: None,
            motion: [None; 2],
            predictors: [None; 2],
            collocated: None,
            weighting: Weighting::Default,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Predictor {
    /// A, B, C (or D when C is unavailable), before the partition write.
    pub neighbours: [Option<Neighbour>; 3],
    pub rule: Rule,
    pub vector: [i16; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Neighbour {
    pub position: (u32, u32),
    pub motion: Option<Motion>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rule {
    Directional(usize),
    UniqueMatch(usize),
    Left,
    Median,
    NoNeighbours,
    SkipZero,
    DirectZero,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Collocated {
    pub position: (u32, u32),
    pub motion: Option<(usize, Motion)>,
    pub reference_poc: Option<i64>,
    pub scale: Option<Scale>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scale {
    pub td: i32,
    pub tb: i32,
    pub factor: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffectiveWeight {
    pub weight: i32,
    pub offset: i32,
    pub denominator: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weighting {
    Default,
    Explicit([Option<[EffectiveWeight; 3]>; 2]),
    Implicit([i32; 2]),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct PlaneSample {
    pub point: (u32, u32),
    /// Transform extent, or the whole PCM plane of the macroblock.
    pub rect: Rect,
    pub transform: Option<Transform>,
    pub dc: Option<Dc>,
    pub prediction: Vec<u16>,
    pub residual: Vec<i32>,
    pub pre_filter: Vec<u16>,
    pub inputs: Vec<Input>,
    pub filter: Window,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Transform {
    /// Effective QP prime used by the inverse transform, including QpBdOffset.
    pub qp: u8,
    pub bypass: bool,
    pub interleaved: bool,
    pub scan_to_raster: Vec<u8>,
    pub levels: Vec<i32>,
    pub dequantized: Option<Vec<i32>>,
    pub before_dpcm: Option<Vec<i32>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Dc {
    pub columns: usize,
    pub scan_to_raster: Vec<u8>,
    pub levels: Vec<i32>,
    /// Both subsequent stages are empty when raw levels bypass the transform.
    pub hadamard: Vec<i32>,
    pub scaled: Vec<i32>,
    pub selected: usize,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Window {
    pub rect: Rect,
    pub before: Vec<u16>,
    pub after: Vec<u16>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Input {
    pub source: Source,
    pub reads: Vec<Read>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Intra {
        block: Rect,
        mode: u8,
        default: Option<u16>,
    },
    Inter {
        list: usize,
        picture: u32,
        geometry: Geometry,
        motion: Motion,
        phase: [u8; 2],
        denominator: u8,
        interpolated: u16,
    },
    Deblock {
        vertical: bool,
        edge: (u32, u32),
        order: u64,
        strength: u8,
        before: u16,
        after: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Read {
    pub at: (u32, u32),
    pub value: u16,
    pub extended_from: Option<(i32, i32)>,
    pub role: Role,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Full,
    Horizontal(i16),
    Vertical(i16),
    Diagonal([i16; 2]),
    Shared([i16; 2]),
    Bilinear([i16; 2]),
    LoadedOnly,
    Top,
    Left,
    Corner,
    Kernel,
}

pub(super) struct Probe {
    pub origin: Option<std::ops::Range<u64>>,
    pub point: (u32, u32),
    pub unit: Option<Unit>,
    pub planes: Vec<PlaneSample>,
}

impl Probe {
    pub fn new(geometry: Geometry, (x, y): (u32, u32)) -> Result<Self> {
        if !geometry.crop.contains((x, y)) {
            return Err(Invalid("selected point outside crop"));
        }
        let point = (x, y);
        let planes = (0..geometry.plane_count())
            .map(|i| {
                let grid = geometry.grid(i);
                PlaneSample {
                    point: (point.0 >> grid.x, point.1 >> grid.y),
                    ..Default::default()
                }
            })
            .collect();
        Ok(Self {
            origin: None,
            point,
            unit: None,
            planes,
        })
    }

    pub fn before_filter(&mut self, pixels: &Pixels) {
        for (p, plane) in self.planes.iter_mut().zip(&pixels.planes) {
            let (x, y) = p.point;
            let crop = plane.crop;
            let n = crop.width.min(crop.height).min(8);
            let center =
                |v: u32, start, extent| v.saturating_sub(n / 2).clamp(start, start + extent - n);
            let rect = Rect {
                x: center(x, crop.x, crop.width),
                y: center(y, crop.y, crop.height),
                width: n,
                height: n,
            };
            p.filter.rect = rect;
            p.filter.before = plane.region(rect);
        }
    }

    pub fn finish(mut self, pixels: &Pixels) -> Result<Sample> {
        for (p, plane) in self.planes.iter_mut().zip(&pixels.planes) {
            p.filter.after = plane.region(p.filter.rect);
        }
        Ok(Sample {
            origin: self.origin,
            point: self.point,
            unit: self
                .unit
                .ok_or(Invalid("missing selected prediction unit"))?,
            planes: self.planes,
        })
    }
}
