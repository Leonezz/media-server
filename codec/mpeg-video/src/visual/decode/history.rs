//! Pixel ownership and co-located vectors for the active VOL. Only a
//! complete picture may replace either reference or commit its clock.
use super::{
    Direction,
    motion::{Motion, Vector},
};
use crate::{
    VideoError, VideoResult,
    error::invalid,
    raster::{Image, Parity},
    visual::{
        Plane, Resolution,
        clock::{Clock, Origin, Times},
        plane::Prefix,
    },
};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(super) enum Colocated {
    Skipped,
    Coded(Motion),
}

pub(super) enum Vectors {
    Intra,
    Predictive(Box<[Colocated]>),
}

impl Vectors {
    fn at(&self, index: u32) -> VideoResult<Colocated> {
        match self {
            Self::Intra => Ok(Colocated::Coded(Motion::Frame(Vector::ZERO))),
            Self::Predictive(blocks) => blocks
                .get(index as usize)
                .copied()
                .ok_or_else(|| invalid("macroblock_number", index)),
        }
    }
}

struct Window {
    past: Option<Arc<Image>>,
    latest: Arc<Image>,
    vectors: Vectors,
}

pub(super) struct History {
    clock: Clock,
    window: Option<Window>,
}

pub(super) enum Update {
    Reference { clock: Clock, vectors: Vectors },
    Between(Clock),
}

impl History {
    pub(super) fn new(rate: Resolution) -> Self {
        Self::from_clock(Clock::new(rate))
    }

    pub(super) fn from_clock(clock: Clock) -> Self {
        Self {
            clock,
            window: None,
        }
    }

    pub(super) fn forward(&self) -> VideoResult<&Image> {
        self.window
            .as_ref()
            .map(|w| w.latest.as_ref())
            .ok_or(VideoError::MissingReference {
                direction: Direction::Forward,
            })
    }

    pub(super) fn reference(
        &self,
        header: &Plane,
        origin: Origin,
        vectors: Vectors,
    ) -> VideoResult<Update> {
        Ok(Update::Reference {
            clock: self.clock.reference(header, origin)?,
            vectors,
        })
    }

    fn backward(&self) -> VideoResult<&Window> {
        self.window.as_ref().ok_or(VideoError::MissingReference {
            direction: Direction::Backward,
        })
    }

    pub(super) fn advance_b(&mut self, plane: &Plane, origin: Origin) -> VideoResult<()> {
        self.backward()?;
        self.clock.advance_b(plane, origin)
    }

    pub(super) fn between(&self, prefix: Prefix, origin: Origin) -> VideoResult<Between<'_>> {
        let window = self.backward()?;
        let mut clock = self.clock;
        let time = clock.advance_prefix(prefix, origin)?;
        Ok(Between {
            // A seek may restore earlier timestamps without their pixels.
            past: window
                .past
                .as_ref()
                .zip(time)
                .map(|(image, time)| Past { image, time }),
            future: &window.latest,
            vectors: &window.vectors,
            clock,
        })
    }

    // Only after decode_with_exact accepts the entire bounded sample.
    pub(super) fn commit(&mut self, update: Update, image: &Arc<Image>) {
        match update {
            Update::Reference { clock, vectors } => {
                self.clock = clock;
                self.window = Some(Window {
                    past: self
                        .window
                        .take()
                        .filter(|_| clock.has_past())
                        .map(|w| w.latest),
                    latest: Arc::clone(image),
                    vectors,
                });
            }
            Update::Between(clock) => self.clock = clock,
        }
    }
}

pub(super) struct Past<'a> {
    pub(super) image: &'a Arc<Image>,
    pub(super) time: Times,
}

pub(super) struct Between<'a> {
    past: Option<Past<'a>>,
    pub(super) future: &'a Image,
    vectors: &'a Vectors,
    clock: Clock,
}

impl<'a> Between<'a> {
    pub(super) fn past(&self) -> VideoResult<&Past<'a>> {
        self.past.as_ref().ok_or(VideoError::MissingReference {
            direction: Direction::Forward,
        })
    }

    pub(super) fn colocated(&self, index: u32) -> VideoResult<Colocated> {
        self.vectors.at(index)
    }

    pub(super) fn finish(self) -> Update {
        Update::Between(self.clock)
    }
}

/// Temporal distances in ticks (frame prediction) or field periods.
/// The clock fields and at most one extra day bound adjacent distances,
/// so even a doubled distance times a decoded vector fits in i64.
#[derive(Clone, Copy)]
pub(super) struct Distances {
    trb: i64,
    trd: i64,
}

impl Distances {
    pub(super) fn scale(self, vector: Vector, delta: Vector) -> (Vector, Vector) {
        // Use the transmitted delta per component. For zero delta the
        // backward displacement has its own truncation towards zero.
        let component = |v: i32, d: i32| {
            let forward = (i64::from(v) * self.trb / self.trd) as i32 + d;
            let backward = if d == 0 {
                (i64::from(v) * (self.trb - self.trd) / self.trd) as i32
            } else {
                forward - v
            };
            (forward, backward)
        };
        let (x, bx) = component(vector.x, delta.x);
        let (y, by) = component(vector.y, delta.y);
        (Vector { x, y }, Vector { x: bx, y: by })
    }
}

impl Times {
    pub(super) fn frame(self) -> Distances {
        Distances {
            trb: (self.current - self.past) as i64,
            trd: (self.future - self.past) as i64,
        }
    }

    pub(super) fn field(
        self,
        current: Parity,
        reference: Parity,
        top_first: bool,
    ) -> VideoResult<Distances> {
        let first = if top_first {
            Parity::Top
        } else {
            Parity::Bottom
        };
        let offset = i64::from(current != first) - i64::from(reference != first);
        // Cor.1: round each cumulative timestamp before subtracting.
        let period = self.period.get();
        let position = |t: u64| t / period + u64::from(t % period >= period.div_ceil(2));
        let past = position(self.past);
        let trb = position(self.current) - past;
        let trd = position(self.future) - past;
        if trb == 0 || trb >= trd {
            return Err(invalid("b_vop_field_time", self.current));
        }
        Ok(Distances {
            trb: 2 * trb as i64 + offset,
            trd: 2 * trd as i64 + offset,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    #[test]
    fn direct_uses_separate_backward_truncation_only_for_zero_delta_components() {
        let distance = Times::between(Some(0), 1, 3, None)
            .unwrap()
            .unwrap()
            .frame();
        assert_eq!(
            distance.scale(Vector { x: 5, y: -5 }, Vector { x: 0, y: 1 }),
            (Vector { x: 1, y: 0 }, Vector { x: -3, y: 5 })
        );
    }

    #[test]
    fn a_field_interval_can_collapse_after_rounding_absolute_timestamps() {
        let time = Times::between(Some(5), 6, 9, NonZeroU64::new(4))
            .unwrap()
            .unwrap();
        // 5/4, 6/4, 9/4 round to 1, 2, 2, even for opposite parities.
        assert!(matches!(
            time.field(Parity::Top, Parity::Bottom, true),
            Err(VideoError::Invalid {
                field: "b_vop_field_time",
                ..
            })
        ));
    }
}
