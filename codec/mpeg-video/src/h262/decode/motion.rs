//! Per-slice motion predictors, independent of reference image storage.
//! H.262 Tables 7-9–7-14 and §§7.6.3, 7.6.6.
mod vector;

use std::fmt;

use crate::raster::{Parity, Scan};
use crate::{
    VideoError, VideoResult,
    error::invalid,
    h262::{
        PictureCoding,
        codes::PictureType,
        slice::{Differential, Macroblock, MotionVector, Prediction, Vectors},
    },
};
pub(super) use vector::Vector;

/// Relative to presentation order. In decoding order both references
/// of a B picture precede the current picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Forward,
    Backward,
}

impl Direction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Forward => "forward",
            Self::Backward => "backward",
        }
    }
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Source {
    pub direction: Direction,
    pub scan: Scan,
    pub displacement: Vector,
}

/// Each projection fills the entire macroblock, possibly in two parts.
#[derive(Clone, Copy)]
pub(super) enum Projection {
    Whole(Source),
    Fields([Source; 2]),
    Split([Source; 2]),
}

#[derive(Clone, Copy)]
pub(super) enum Motion {
    Intra,
    Single(Projection),
    Average(Projection, Projection),
}

pub(super) struct Predictors<'a> {
    coding: &'a PictureCoding,
    target: Scan,
    pmv: [[Vector; 2]; 2],
    preceding: Option<Prediction>,
}

impl<'a> Predictors<'a> {
    pub fn new(coding: &'a PictureCoding, target: Scan) -> Self {
        Self {
            coding,
            target,
            pmv: Default::default(),
            preceding: None,
        }
    }

    fn zero_motion(&mut self) -> Motion {
        self.pmv = Default::default();
        Motion::Single(Projection::Whole(Source {
            direction: Direction::Forward,
            scan: self.target,
            displacement: Vector::default(),
        }))
    }

    /// B skips inherit directions only. They use the first predictor in
    /// each direction and the current parity even after a split prediction.
    pub fn skipped(&mut self, kind: PictureType) -> VideoResult<Motion> {
        match kind {
            PictureType::Predictive => Ok(self.zero_motion()),
            PictureType::Bidirectional => {
                let project = |direction: Direction| {
                    Projection::Whole(Source {
                        direction,
                        scan: self.target,
                        displacement: self.pmv[direction as usize][0],
                    })
                };
                let f = project(Direction::Forward);
                let b = project(Direction::Backward);
                match self.preceding {
                    Some(Prediction::Forward) => Ok(Motion::Single(f)),
                    Some(Prediction::Backward) => Ok(Motion::Single(b)),
                    Some(Prediction::Bidirectional) => Ok(Motion::Average(f, b)),
                    _ => Err(VideoError::Missing {
                        syntax: "preceding B prediction",
                    }),
                }
            }
            _ => Err(invalid("skipped picture_coding_type", u8::from(kind))),
        }
    }

    pub fn coded(&mut self, mb: &Macroblock) -> VideoResult<Motion> {
        let prediction = mb.macroblock_type.prediction();
        self.preceding = Some(prediction);
        match prediction {
            Prediction::Intra => {
                // Concealment updates forward predictors but performs no
                // reference reads, even when a vector falls outside the image.
                if let Some(v) = mb.forward {
                    self.direction(Direction::Forward, v)?;
                } else {
                    self.pmv = Default::default();
                }
                Ok(Motion::Intra)
            }
            Prediction::ZeroMotion => Ok(self.zero_motion()),
            Prediction::Forward | Prediction::Backward | Prediction::Bidirectional => {
                match (mb.forward, mb.backward) {
                    (Some(f), None) => self.direction(Direction::Forward, f),
                    (None, Some(b)) => self.direction(Direction::Backward, b),
                    (Some(f), Some(b)) => {
                        let first = self.direction(Direction::Forward, f)?;
                        let second = self.direction(Direction::Backward, b)?;
                        match (first, second) {
                            (Motion::Single(a), Motion::Single(b)) => Ok(Motion::Average(a, b)),
                            _ => Err(invalid("bidirectional dual prime", 1u8)),
                        }
                    }
                    _ => Err(VideoError::Missing {
                        syntax: "motion_vectors",
                    }),
                }
            }
        }
    }

    fn direction(&mut self, direction: Direction, vectors: Vectors) -> VideoResult<Motion> {
        let codes = self.coding.f_code[direction as usize];
        let predictors = &mut self.pmv[direction as usize];
        let v = vectors.first;
        let dual = v.axis[0].dmvector.is_some();
        let field_in_frame = matches!(self.target, Scan::Frame)
            && (dual || v.motion_vertical_field_select.is_some());
        let first = predictors[0].advance(v, codes, field_in_frame)?;
        let source = |vector: MotionVector, displacement| Source {
            direction,
            displacement,
            scan: match vector.motion_vertical_field_select {
                Some(false) => Scan::Field(Parity::Top),
                Some(true) => Scan::Field(Parity::Bottom),
                None => Scan::Frame,
            },
        };
        if let Some(other) = vectors.second {
            let second = predictors[1].advance(other, codes, field_in_frame)?;
            let pair = [source(v, first), source(other, second)];
            return Ok(Motion::Single(match self.target {
                Scan::Frame => Projection::Fields(pair),
                Scan::Field(_) => Projection::Split(pair),
            }));
        }
        predictors[1] = predictors[0];
        if let [Some(x), Some(y)] = v.axis.map(|a| a.dmvector) {
            return Ok(self.dual_prime(first, [x, y]));
        }
        Ok(Motion::Single(Projection::Whole(source(v, first))))
    }

    fn dual_prime(&self, vector: Vector, delta: [Differential; 2]) -> Motion {
        let first = match self.target {
            Scan::Frame => Some(if self.coding.top_field_first {
                Parity::Top
            } else {
                Parity::Bottom
            }),
            Scan::Field(_) => None,
        };
        let source = |p: Parity, displacement| Source {
            direction: Direction::Forward,
            scan: Scan::Field(p),
            displacement,
        };
        let same = |p| source(p, vector);
        let opposite = |p| {
            source(
                match p {
                    Parity::Top => Parity::Bottom,
                    Parity::Bottom => Parity::Top,
                },
                vector.opposite(p, first, delta),
            )
        };
        match self.target {
            Scan::Frame => {
                let fields = [Parity::Top, Parity::Bottom];
                Motion::Average(
                    Projection::Fields(fields.map(same)),
                    Projection::Fields(fields.map(opposite)),
                )
            }
            Scan::Field(p) => {
                Motion::Average(Projection::Whole(same(p)), Projection::Whole(opposite(p)))
            }
        }
    }
}
