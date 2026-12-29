//! ISO/IEC 14496-2 §§7.6–7.7. The latest reference and the B-VOPs
//! leading up to it share the same whole-second origin. A GOV can move
//! that origin across a second or midnight without invalidating pictures.
//! This clock belongs to the bitstream, independently of container PTS.
//! The index and the pixel decoder must agree about the first B after a VOL
//! and the rounding phase of later field predictions (14496-2 Cor.1 §7.6.3).
use super::{Group, Plane, Resolution, access::AccessUnit, plane::Prefix};
use crate::{VideoResult, error::invalid};
use std::num::NonZeroU64;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Anchors {
    past: Option<u64>,
    base: u64,
    latest: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Clock {
    rate: Resolution,
    anchors: Option<Anchors>,
    period: Option<NonZeroU64>,
}

impl Clock {
    pub(super) fn new(rate: Resolution) -> Self {
        Self {
            rate,
            anchors: None,
            period: None,
        }
    }

    #[cfg(feature = "decode")]
    pub(super) fn has_past(self) -> bool {
        self.anchors.is_some_and(|a| a.past.is_some())
    }

    fn base(&self, group: Option<Group>) -> VideoResult<u64> {
        const DAY: u64 = 24 * 60 * 60;
        let rate = u64::from(self.rate.ticks_per_second());
        let latest = self.anchors.map_or(0, |a| a.latest);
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

    fn period(&self, origin: Origin) -> Option<NonZeroU64> {
        if origin.starts_layer {
            None
        } else {
            self.period
        }
    }

    pub(super) fn reference(self, header: &Plane, origin: Origin) -> VideoResult<Self> {
        let base = self.base(origin.group)?;
        let latest = self.timestamp(base, header.modulo_time_base, header.vop_time_increment)?;
        let past = self
            .anchors
            .filter(|_| !origin.reset_references)
            .map(|a| a.latest);
        Ok(Self {
            anchors: Some(Anchors { past, base, latest }),
            period: self.period(origin),
            ..self
        })
    }

    pub(super) fn between(self, prefix: Prefix, origin: Origin) -> VideoResult<Option<Times>> {
        let Some(Anchors { past, base, latest }) = self.anchors else {
            // An index may start at a leading B without its previous group.
            return Ok(None);
        };
        let current = self.timestamp(base, prefix.seconds, prefix.increment)?;
        Times::between(past, current, latest, self.period(origin))
    }

    pub(super) fn advance_b(&mut self, plane: &Plane, origin: Origin) -> VideoResult<()> {
        let prefix = Prefix {
            coding: plane.vop_coding_type,
            seconds: plane.modulo_time_base,
            increment: plane.vop_time_increment,
        };
        self.advance_prefix(prefix, origin).map(|_| ())
    }

    pub(super) fn advance_prefix(
        &mut self,
        prefix: Prefix,
        origin: Origin,
    ) -> VideoResult<Option<Times>> {
        let time = self.between(prefix, origin)?;
        // A leading B may use only the future I. It still has to precede
        // that I, but it cannot establish a distance to the absent past.
        self.period = time.map(|t| t.period).or_else(|| self.period(origin));
        Ok(time)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Times {
    pub(super) past: u64,
    pub(super) current: u64,
    pub(super) future: u64,
    pub(super) period: NonZeroU64,
}

impl Times {
    pub(super) fn between(
        past: Option<u64>,
        current: u64,
        future: u64,
        period: Option<NonZeroU64>,
    ) -> VideoResult<Option<Self>> {
        if current >= future {
            return Err(invalid("b_vop_time", current));
        }
        // A known future picture bounds leading B pictures even when we
        // have no previous group from which to infer a frame period.
        let Some(past) = past else { return Ok(None) };
        let distance = current
            .checked_sub(past)
            .and_then(NonZeroU64::new)
            .ok_or_else(|| invalid("b_vop_time", current))?;
        let period = period.unwrap_or(distance);
        Ok(Some(Self {
            past,
            current,
            future,
            period,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::visual::{CodingType, Context, Header, Headers};
    use wire_codec::WireDecodeWith;

    #[test]
    fn leading_b_distances_use_both_sides_of_midnight() {
        let header = b"\0\0\x01\x20\x08\xd4\x8d\x08\x00\x45\x01\x04\x02\x14\x38\x3f\0\0\x01\xb6\x11\x81\xc6\xc1\x3e\xdf\xc6\xdb\x7e";
        let headers = Headers::decode_with_exact(&header[..], Context::default()).unwrap();
        let Header::Plane(plane) = &headers.units()[1].header else {
            panic!()
        };
        let mut intra = plane.available().unwrap().clone();
        let rate = headers.context().resolution().unwrap();
        assert_eq!(rate.ticks_per_second(), 8);
        let gov = |h, m, s| Origin {
            group: Some(Group {
                time_code_hours: h,
                time_code_minutes: m,
                time_code_seconds: s,
                closed_gov: false,
                broken_link: false,
            }),
            ..Origin::default()
        };
        intra.vop_time_increment = 6;
        let prior = Clock::new(rate).reference(&intra, gov(23, 59, 59)).unwrap();
        intra.vop_time_increment = 1;
        let next = prior.reference(&intra, gov(0, 0, 0)).unwrap();
        let before = |clock: Clock, seconds, increment| {
            clock
                .between(
                    Prefix {
                        coding: CodingType::Bidirectional,
                        seconds,
                        increment,
                    },
                    Origin::default(),
                )
                .unwrap()
                .unwrap()
        };
        let zero = before(next, 0, 0);
        assert_eq!(
            (zero.past, zero.current, zero.future),
            (691198, 691200, 691201)
        );
        // Same future instant, but the GOV starts one second earlier.
        intra.modulo_time_base = 1;
        let next = prior.reference(&intra, gov(23, 59, 59)).unwrap();
        let last = before(next, 0, 7);
        assert_eq!(
            (last.past, last.current, last.future),
            (691198, 691199, 691201)
        );
        assert_eq!(before(next, 1, 0), zero);
    }
}
