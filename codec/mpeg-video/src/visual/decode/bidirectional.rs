//! ISO/IEC 14496-2 §§7.6–7.7 and Cor.1 Tables 7-14 and 7-15.
//! B predictors are local to a direction and a row. Direct prediction
//! reads the future reference and never modifies either predictor.
use super::{
    compensation::Prediction,
    history::{Between, Colocated, Update},
    motion::{LumaPrecision, Motion, Vector},
};
use crate::{
    VideoError, VideoResult,
    error::invalid,
    raster::{Image, Parity, Rounding},
    visual::{
        CodedPlane,
        clock::Times,
        picture::{BMotion, Directions, Macroblock, MacroblockType, MotionVector},
    },
};
use std::{num::NonZeroU8, sync::Arc};

struct Predictor {
    fcode: NonZeroU8,
    // Both entries are stored in frame units. A frame uses the top
    // predictor and replaces both. A field uses only its own entry.
    last: [Vector; 2],
}

impl Predictor {
    fn frame(&mut self, coded: MotionVector) -> VideoResult<Motion> {
        let vector = self.last[0].decode(coded, self.fcode)?;
        self.last = [vector; 2];
        Ok(Motion::Frame(vector))
    }

    fn fields(&mut self, references: [Parity; 2], coded: [MotionVector; 2]) -> VideoResult<Motion> {
        let decode = |v: Vector, c| Vector { x: v.x, y: v.y / 2 }.decode_field(c, self.fcode);
        let vectors = [
            decode(self.last[0], coded[0])?,
            decode(self.last[1], coded[1])?,
        ];
        self.last = vectors.map(|v| Vector { x: v.x, y: v.y * 2 });
        Ok(Motion::Fields {
            references,
            vectors,
        })
    }
}

pub(super) struct Bidirectional<'a> {
    pair: Between<'a>,
    forward: Predictor,
    backward: Predictor,
    precision: LumaPrecision,
    top_field_first: Option<bool>,
}

impl<'a> Bidirectional<'a> {
    pub(super) fn new(
        pair: Between<'a>,
        coded: &CodedPlane,
        precision: LumaPrecision,
    ) -> VideoResult<Self> {
        let predictor = |range: Option<NonZeroU8>, syntax| -> VideoResult<Predictor> {
            Ok(Predictor {
                fcode: range.ok_or(VideoError::Missing { syntax })?,
                last: [Vector::ZERO; 2],
            })
        };
        Ok(Self {
            pair,
            forward: predictor(coded.vop_fcode_forward, "vop_fcode_forward")?,
            backward: predictor(coded.vop_fcode_backward, "vop_fcode_backward")?,
            precision,
            top_field_first: coded.interlace.map(|i| i.top_field_first),
        })
    }

    pub(super) fn skipped(&self, index: u32) -> VideoResult<bool> {
        Ok(matches!(self.pair.colocated(index)?, Colocated::Skipped))
    }

    pub(super) fn repeated_image(&self) -> VideoResult<Arc<Image>> {
        Ok(Arc::clone(self.pair.past()?.image))
    }

    pub(super) fn repeat(&self) -> VideoResult<Prediction<'a>> {
        Ok(Prediction::Single(
            self.pair.past()?.image,
            Motion::Frame(Vector::ZERO),
            Rounding::Up,
        ))
    }

    pub(super) fn finish(self) -> Update {
        self.pair.finish()
    }

    pub(super) fn restore(
        &mut self,
        index: u32,
        reset: bool,
        mb: &Macroblock,
    ) -> VideoResult<Prediction<'a>> {
        if reset {
            self.forward.last = [Vector::ZERO; 2];
            self.backward.last = [Vector::ZERO; 2];
        }
        let future = self.pair.future;
        if mb.kind() == MacroblockType::CoLocatedSkip {
            return self.repeat();
        }
        let header = mb
            .bidirectional()
            .ok_or(VideoError::Missing { syntax: "modb" })?;
        let motion = match header.motion {
            BMotion::Direct(diff) => {
                let Colocated::Coded(motion) = self.pair.colocated(index)? else {
                    return Err(invalid("co_located_not_coded", 1u8));
                };
                let delta = match diff {
                    None => Vector::ZERO,
                    Some(v) => Vector::ZERO.decode(v, NonZeroU8::MIN)?,
                };
                let (forward, backward) = direct(
                    motion,
                    delta,
                    self.pair.past()?.time,
                    self.precision,
                    self.top_field_first,
                )?;
                Directions::Interpolated { forward, backward }
            }
            BMotion::Frame(Directions::Forward(v)) => Directions::Forward(self.forward.frame(v)?),
            BMotion::Frame(Directions::Backward(v)) => {
                Directions::Backward(self.backward.frame(v)?)
            }
            BMotion::Frame(Directions::Interpolated { forward, backward }) => {
                Directions::Interpolated {
                    forward: self.forward.frame(forward)?,
                    backward: self.backward.frame(backward)?,
                }
            }
            BMotion::Fields(Directions::Forward(f)) => {
                Directions::Forward(self.forward.fields(f.references.parities(), f.vectors)?)
            }
            BMotion::Fields(Directions::Backward(b)) => {
                Directions::Backward(self.backward.fields(b.references.parities(), b.vectors)?)
            }
            BMotion::Fields(Directions::Interpolated { forward, backward }) => {
                Directions::Interpolated {
                    forward: self
                        .forward
                        .fields(forward.references.parities(), forward.vectors)?,
                    backward: self
                        .backward
                        .fields(backward.references.parities(), backward.vectors)?,
                }
            }
        };
        Ok(match motion {
            Directions::Forward(v) => Prediction::Single(self.pair.past()?.image, v, Rounding::Up),
            Directions::Backward(v) => Prediction::Single(future, v, Rounding::Up),
            Directions::Interpolated { forward, backward } => Prediction::Interpolated {
                past: self.pair.past()?.image,
                forward,
                future,
                backward,
            },
        })
    }
}

fn direct(
    colocated: Motion,
    delta: Vector,
    time: Times,
    precision: LumaPrecision,
    top_field_first: Option<bool>,
) -> VideoResult<(Motion, Motion)> {
    match colocated {
        Motion::Frame(v) => {
            let (a, b) = time.frame().scale(v, delta);
            // In direct mode a quarter-sample displacement has four
            // independent 8x8 filter supports, even for one source MV.
            let partition = |v| match precision {
                LumaPrecision::Half => Motion::Frame(v),
                LumaPrecision::Quarter => Motion::Four([v; 4]),
            };
            Ok((partition(a), partition(b)))
        }
        Motion::Four(v) => {
            let distance = time.frame();
            let both = v.map(|v| distance.scale(v, delta));
            Ok((
                Motion::Four(both.map(|(a, _)| a)),
                Motion::Four(both.map(|(_, b)| b)),
            ))
        }
        Motion::Fields {
            references,
            vectors,
        } => {
            let top_first = top_field_first.ok_or(VideoError::Missing {
                syntax: "top_field_first",
            })?;
            let order = [Parity::Top, Parity::Bottom];
            let field = |i: usize| -> VideoResult<_> {
                // The forward reference is selected by the future P-VOP.
                // Backward prediction uses the same parity as the current field.
                let distance = time.field(order[i], references[i], top_first)?;
                // Scale the doubled vertical component, add the delta
                // and derive both directions in frame units. Dropping
                // the half line earlier changes negative odd quotients.
                let mut v = vectors[i];
                v.y *= 2;
                let (mut forward, mut backward) = distance.scale(v, delta);
                forward.y = forward.y.div_euclid(2);
                backward.y = backward.y.div_euclid(2);
                Ok((forward, backward))
            };
            let (a, b) = field(0)?;
            let (c, d) = field(1)?;
            Ok((
                Motion::Fields {
                    references,
                    vectors: [a, c],
                },
                Motion::Fields {
                    references: order,
                    vectors: [b, d],
                },
            ))
        }
    }
}
