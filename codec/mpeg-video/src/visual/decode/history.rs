//! ISO/IEC 14496-2 §§7.6–7.7. The latest reference and the B-VOPs
//! leading up to it share the same whole-second origin. A GOV can move
//! that origin across a second or midnight without invalidating pictures.
use super::{
    Direction,
    motion::{Motion, Vector},
};
use crate::{
    VideoError, VideoResult,
    error::invalid,
    raster::{Image, Parity},
    visual::{Group, Plane, Resolution, access::AccessUnit, plane::Prefix},
};
use std::{num::NonZeroU64, sync::Arc};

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

#[derive(Clone, Copy, Default)]
pub(super) struct Origin {
    group: Option<Group>,
    starts_layer: bool,
    reset_references: bool,
}

impl From<&AccessUnit<'_>> for Origin {
    fn from(unit: &AccessUnit<'_>) -> Self {
        Self {
            group: unit.group().copied(),
            starts_layer: unit.starts_layer(),
            reset_references: unit.resets_references(),
        }
    }
}

struct Anchor {
    image: Arc<Image>,
    ticks: u64,
}

struct Window {
    past: Option<Anchor>,
    latest: Anchor,
    base: u64,
    vectors: Vectors,
}

pub(super) struct History {
    rate: Resolution,
    window: Option<Window>,
    // Tframe is established by the first successful B-VOP after a VOL.
    period: Option<NonZeroU64>,
}

pub(super) enum Update {
    Reference {
        base: u64,
        ticks: u64,
        reset_references: bool,
        vectors: Vectors,
        period: Option<NonZeroU64>,
    },
    Between(NonZeroU64),
}

impl History {
    pub(super) fn new(rate: Resolution) -> Self {
        Self {
            rate,
            window: None,
            period: None,
        }
    }

    fn base(&self, group: Option<Group>) -> VideoResult<u64> {
        const DAY: u64 = 24 * 60 * 60;
        let rate = u64::from(self.rate.ticks_per_second());
        let latest = self.window.as_ref().map_or(0, |w| w.latest.ticks);
        let whole = latest / rate;
        let Some(group) = group else {
            return Ok(whole * rate);
        };
        let seconds = (u64::from(group.time_code_hours) * 60 + u64::from(group.time_code_minutes))
            * 60
            + u64::from(group.time_code_seconds);
        // Group time codes carry no day count. Interpret a smaller
        // second of day as a rollover on this continuous timeline.
        let advance = (seconds + DAY - whole % DAY) % DAY;
        (whole * rate)
            .checked_add(advance * rate)
            .ok_or_else(|| invalid("time_code", seconds))
    }

    fn timestamp(&self, base: u64, seconds: u16, increment: u16) -> VideoResult<u64> {
        let rate = u64::from(self.rate.ticks_per_second());
        let within = u64::from(seconds) * rate + u64::from(increment);
        base.checked_add(within)
            .ok_or_else(|| invalid("modulo_time_base", seconds))
    }

    pub(super) fn forward(&self) -> VideoResult<&Image> {
        self.window
            .as_ref()
            .map(|w| w.latest.image.as_ref())
            .ok_or(VideoError::MissingReference {
                direction: Direction::Forward,
            })
    }

    fn period(&self, origin: Origin) -> Option<NonZeroU64> {
        if origin.starts_layer {
            None
        } else {
            self.period
        }
    }

    pub(super) fn reference(
        &self,
        header: &Plane,
        origin: Origin,
        vectors: Vectors,
    ) -> VideoResult<Update> {
        let base = self.base(origin.group)?;
        let ticks = self.timestamp(base, header.modulo_time_base, header.vop_time_increment)?;
        Ok(Update::Reference {
            base,
            ticks,
            reset_references: origin.reset_references,
            vectors,
            period: self.period(origin),
        })
    }

    fn backward(&self) -> VideoResult<&Window> {
        self.window.as_ref().ok_or(VideoError::MissingReference {
            direction: Direction::Backward,
        })
    }

    // A seek starting at an open group's I picture may skip leading
    // B-VOPs without the previous group's last anchor. It still needs I.
    pub(super) fn advance_b(&mut self, plane: &Plane, origin: Origin) -> VideoResult<()> {
        self.period = if self.backward()?.past.is_some() {
            let prefix = Prefix {
                coding: plane.vop_coding_type,
                seconds: plane.modulo_time_base,
                increment: plane.vop_time_increment,
            };
            Some(self.between(prefix, origin)?.time.period)
        } else {
            self.period(origin)
        };
        Ok(())
    }

    pub(super) fn between(&self, prefix: Prefix, origin: Origin) -> VideoResult<Between<'_>> {
        let window = self.backward()?;
        let past = window.past.as_ref().ok_or(VideoError::MissingReference {
            direction: Direction::Forward,
        })?;
        let current = self.timestamp(window.base, prefix.seconds, prefix.increment)?;
        let time = Times::new(
            past.ticks,
            current,
            window.latest.ticks,
            self.period(origin),
        )?;
        Ok(Between {
            past: &past.image,
            future: &window.latest.image,
            vectors: &window.vectors,
            time,
        })
    }

    // Only after decode_with_exact accepts the entire bounded sample.
    pub(super) fn commit(&mut self, update: Update, image: &Arc<Image>) {
        match update {
            Update::Reference {
                base,
                ticks,
                reset_references,
                vectors,
                period,
            } => {
                self.period = period;
                self.window = Some(Window {
                    past: self
                        .window
                        .take()
                        .filter(|_| !reset_references)
                        .map(|w| w.latest),
                    latest: Anchor {
                        image: Arc::clone(image),
                        ticks,
                    },
                    base,
                    vectors,
                });
            }
            Update::Between(period) => self.period = Some(period),
        }
    }
}

pub(super) struct Between<'a> {
    pub(super) past: &'a Arc<Image>,
    pub(super) future: &'a Image,
    vectors: &'a Vectors,
    pub(super) time: Times,
}

impl Between<'_> {
    pub(super) fn colocated(&self, index: u32) -> VideoResult<Colocated> {
        self.vectors.at(index)
    }

    pub(super) fn finish(self) -> Update {
        Update::Between(self.time.period)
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

#[derive(Clone, Copy)]
pub(super) struct Times {
    past: u64,
    current: u64,
    future: u64,
    period: NonZeroU64,
}

impl Times {
    fn new(past: u64, current: u64, future: u64, period: Option<NonZeroU64>) -> VideoResult<Self> {
        if current >= future {
            return Err(invalid("b_vop_time", current));
        }
        let distance = current
            .checked_sub(past)
            .and_then(NonZeroU64::new)
            .ok_or_else(|| invalid("b_vop_time", current))?;
        let period = period.unwrap_or(distance);
        Ok(Self {
            past,
            current,
            future,
            period,
        })
    }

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

    #[test]
    fn direct_uses_separate_backward_truncation_only_for_zero_delta_components() {
        let distance = Times::new(0, 1, 3, None).unwrap().frame();
        assert_eq!(
            distance.scale(Vector { x: 5, y: -5 }, Vector { x: 0, y: 1 }),
            (Vector { x: 1, y: 0 }, Vector { x: -3, y: 5 })
        );
    }

    #[test]
    fn a_field_interval_can_collapse_after_rounding_absolute_timestamps() {
        let time = Times::new(5, 6, 9, NonZeroU64::new(4)).unwrap();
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
