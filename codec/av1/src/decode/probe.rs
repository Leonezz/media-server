//! Single-point prediction evidence from the captured pre-filter picture.
//! The observer passed to each kernel is a no-op during reconstruction.
//! Reading a point never decodes another block or changes a reference slot.
use super::{
    Cell, Inspection, Samples,
    frame::Area,
    inter::{self, Prediction},
    intra::{self, round2},
    tiles::{Leaf, Mv, Transform},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tap {
    Top,
    Left,
    Corner,
    Center,
    Kernel,
    /// Horizontal and vertical integer filter coefficients.
    Fir([i16; 2]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Read {
    /// None for a generated edge default.
    pub at: Option<(u32, u32)>,
    pub extended_from: Option<(i32, i32)>,
    pub tap: Tap,
    pub value: u16,
}

impl Read {
    pub(super) fn sample(at: (usize, usize), want: (i32, i32), tap: Tap, value: u16) -> Self {
        Self {
            at: Some((at.0 as u32, at.1 as u32)),
            extended_from: ((at.0 as i32, at.1 as i32) != want).then_some(want),
            tap,
            value,
        }
    }

    pub(super) fn fallback(tap: Tap, value: i32) -> Self {
        Self {
            at: None,
            extended_from: None,
            tap,
            value: value as u16,
        }
    }
}

#[derive(Debug)]
pub struct Source {
    /// None denotes a copy from the current, still unfiltered picture.
    pub slot: Option<u8>,
    pub motion: Mv,
    pub warped: bool,
    /// Source centers in transform raster order, in the source's own plane.
    pub patch: Vec<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredictionDetail {
    Plain,
    Palette {
        index: u8,
        value: u16,
    },
    FilterIntra([i32; 7]),
    Directional {
        angle: i32,
        top: bool,
        phase: i32,
    },
    ChromaDc(i32),
    Luma {
        alpha: i32,
        selected: i32,
        mean: i32,
        delta: i32,
    },
    /// Fixed-point filter output, before rounding either operand.
    Compound {
        raw: i32,
        weight: i32,
        denominator: i32,
        shift: u32,
    },
    InterIntra {
        weight: i32,
    },
    Overlap {
        prior: i32,
        weight: i32,
        value: i32,
    },
}

#[derive(Debug)]
pub struct Contributor {
    pub plane: usize,
    pub reads: Vec<Read>,
    pub source: Option<Source>,
    /// A separately rounded prediction would be misleading for compound inputs.
    pub prediction: Option<u16>,
    pub detail: PredictionDetail,
}

impl Contributor {
    pub(super) fn new(plane: usize) -> Self {
        Self {
            plane,
            reads: Vec::new(),
            source: None,
            prediction: None,
            detail: PredictionDetail::Plain,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PredictionError {
    #[error("sample observations were not retained")]
    Unavailable,
    #[error("position outside the coded plane")]
    OutsidePicture,
    #[error("source picture unavailable")]
    MissingReference,
    #[error("predictor does not match the captured reconstruction")]
    Mismatch,
}

pub(super) struct Probe<'a> {
    pub samples: &'a Samples,
    pub cell: &'a Cell,
    pub block: &'a Leaf,
    pub tx: &'a Transform,
    pub plane: usize,
    pub x: usize,
    pub y: usize,
}

impl Inspection {
    /// Coordinates are in the selected plane before super-resolution.
    /// A successful result verifies the final prediction, including all
    /// intermediate filter outputs retained for compound and OBMC blocks.
    pub fn prediction(
        &self,
        plane: usize,
        x: usize,
        y: usize,
    ) -> Result<Vec<Contributor>, PredictionError> {
        use PredictionError::*;
        let samples = self.samples.as_ref().map_err(|e| match e {
            super::SampleError::OutsidePicture { .. } => OutsidePicture,
            super::SampleError::MissingTransform => Mismatch,
            super::SampleError::NotRequested | super::SampleError::Budget => Unavailable,
        })?;
        let src = samples.before.planes.get(plane).ok_or(OutsidePicture)?;
        if x >= src.width || y >= src.height {
            return Err(OutsidePicture);
        }
        let (index, block, tx) = self.at(plane, x, y).ok_or(Mismatch)?;
        let cell = samples.cell(plane, x, y).ok_or(Unavailable)?;
        let probe = Probe {
            samples,
            cell,
            block,
            tx,
            plane,
            x,
            y,
        };
        if block.inter {
            probe.inter(samples.reconstruction.predictions(index).ok_or(Mismatch)?)
        } else {
            intra::inspect(&probe, i32::from(cell.prediction))
        }
    }
}

impl Probe<'_> {
    fn max(&self) -> i32 {
        (1 << self.samples.before.bit_depth) - 1
    }

    fn inter(&self, parts: &[Prediction]) -> Result<Vec<Contributor>, PredictionError> {
        use PredictionError::*;
        let (x, y) = (self.x, self.y);
        let mut active = parts.iter().filter(|p| p.contains(self.plane, x, y));
        let mut next = || {
            active
                .next()
                .filter(|p| p.overlap.is_none())
                .ok_or(MissingReference)
        };
        let mut inputs = Vec::new();
        let mut predict = |p: &Prediction, n: usize| {
            let (v, input) = self.filter(p)?;
            if self.cell.inter[n] != v {
                return Err(Mismatch);
            }
            inputs.push(input);
            Ok(v)
        };
        let first = next()?;
        let a = predict(first, 0)?;
        let post = first.shifts[2];
        let m = i32::from(self.cell.weight);
        let max = self.max();
        let mut value = if let Some(kind) = self.block.compound {
            let b = predict(next()?, 1)?;
            let bits = inter::compound_bits(kind).ok_or(Mismatch)?;
            let denominator = 1 << bits;
            for (input, (raw, weight)) in inputs.iter_mut().zip([(a, m), (b, denominator - m)]) {
                input.prediction = None;
                input.detail = PredictionDetail::Compound {
                    raw,
                    weight,
                    denominator,
                    shift: post,
                };
            }
            inter::blend(a, b, m, bits, post).clamp(0, max)
        } else if self.block.interintra.is_some() {
            let prior = self.cell.inter[1];
            inputs[0].detail = PredictionDetail::InterIntra { weight: 64 - m };
            let mut intra = intra::inspect(self, prior)?;
            intra[0].prediction = Some(prior as u16);
            intra[0].detail = PredictionDetail::InterIntra { weight: m };
            inputs.extend(intra);
            inter::blend(prior, round2(a, post).clamp(0, max), m, 6, 0)
        } else {
            round2(a, post).clamp(0, max)
        };
        for p in active {
            let weight = p.overlap_weight(x, y).ok_or(Mismatch)?;
            let (raw, mut input) = self.filter(p)?;
            let v = raw.clamp(0, max);
            input.detail = PredictionDetail::Overlap {
                prior: value,
                weight,
                value: v,
            };
            value = inter::blend(value, v, weight, 6, 0);
            inputs.push(input);
        }
        if value != i32::from(self.cell.prediction) {
            return Err(Mismatch);
        }
        Ok(inputs)
    }

    fn filter(&self, p: &Prediction) -> Result<(i32, Contributor), PredictionError> {
        use PredictionError::*;
        let frame = match p.slot {
            Some(id) => self.samples.references[usize::from(id)]
                .as_deref()
                .ok_or(MissingReference)?,
            None => &self.samples.before,
        };
        let src = &frame.planes[self.plane];
        let [mx, my] = p.last;
        // IntraBC may refer to previously reconstructed padding in the mi grid.
        let (w, h) = if p.slot.is_none() {
            (src.stride, src.samples().len() / src.stride)
        } else {
            (src.width, src.height)
        };
        if mx as usize >= w || my as usize >= h {
            return Err(Mismatch);
        }
        let mut input = Contributor::new(self.plane);
        let (x, y) = (self.x, self.y);
        let raw = p.sample_with(src, x, y, |read| input.reads.push(read));
        input.prediction = Some(round2(raw, p.shifts[2]).clamp(0, self.max()) as u16);
        let [cx, cy] = p.center(x, y);
        let r = Area::transform(self.tx, self.samples.before.color);
        let mut patch = Vec::with_capacity(r.w * r.h);
        for row in r.y..r.y + r.h {
            for col in r.x..r.x + r.w {
                // A sub-8x8 chroma contributor need not span this whole transform.
                let [u, v] = if p.contains(self.plane, col, row) {
                    p.center(col, row)
                } else {
                    [cx + col as i64 - x as i64, cy + row as i64 - y as i64]
                };
                patch.push(src.at(u.clamp(0, mx) as usize, v.clamp(0, my) as usize));
            }
        }
        input.source = Some(Source {
            slot: p.slot,
            motion: p.mv,
            warped: p.warp.is_some(),
            patch,
        });
        Ok((raw, input))
    }
}
