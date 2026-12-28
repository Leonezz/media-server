//! Time fields in the layer, group and picture use the coded timescale.
//! Absolute presentation time and reference ownership belong to the caller.
use super::marker;
use crate::{VideoResult, error::invalid, start::bounded};
use std::num::NonZeroU16;
use wire_codec::{BitCursor, FieldSpec, WireSchema};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.4",semantics="6.3.4")]
#[wire_transient(
    marker_bit,
    doc = "Fixed separator between the minute and second fields."
)]
pub struct Group {
    /// Hours since the beginning of the day.
    pub time_code_hours: u8,
    /// Minutes within this hour.
    pub time_code_minutes: u8,
    /// Seconds within this minute.
    pub time_code_seconds: u8,
    /// Whether the group can be decoded independently.
    pub closed_gov: bool,
    /// Whether leading B-VOP predictions may be broken by an edit.
    pub broken_link: bool,
}
impl Group {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        let time_code_hours = bounded(b, f.time_code_hours, 5, 24, "time_code_hours")?;
        let time_code_minutes = bounded(b, f.time_code_minutes, 6, 60, "time_code_minutes")?;
        marker(b, f.marker_bit)?;
        Ok(Self {
            time_code_hours,
            time_code_minutes,
            time_code_seconds: bounded(b, f.time_code_seconds, 6, 60, "time_code_seconds")?,
            closed_gov: b.bit(f.closed_gov)?,
            broken_link: b.bit(f.broken_link)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resolution(NonZeroU16);

impl Resolution {
    pub fn ticks_per_second(self) -> u16 {
        self.0.get()
    }
    /// Minimum field width covering [0, resolution), with at least one bit.
    pub fn increment_bits(self) -> u32 {
        let last = self.ticks_per_second() - 1;
        (u16::BITS - last.leading_zeros()).max(1)
    }

    pub(super) fn increment(
        self,
        b: &mut impl BitCursor,
        f: FieldSpec,
        name: &'static str,
    ) -> VideoResult<u16> {
        b.try_map_bits(f, self.increment_bits(), |v| {
            if v < u64::from(self.ticks_per_second()) {
                Ok(v as u16)
            } else {
                Err(invalid(name, v))
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_14496_2_2004,syntax="6.2.3",semantics="6.3.3")]
#[wire_transient(marker_bit, doc = "Fixed separator around the VOP clock resolution.")]
#[wire_transient(fixed_vop_rate, doc = "A fixed interval is explicitly transmitted.")]
pub struct Timing {
    /// Number of subsecond ticks per second.
    pub vop_time_increment_resolution: Resolution,
    /// Signalled tick interval in [0, resolution). Zero is retained as
    /// syntax and cannot serve as a denominator for frame-rate estimates.
    pub fixed_vop_time_increment: Option<u16>,
}
impl Timing {
    pub(super) fn read(b: &mut impl BitCursor) -> VideoResult<Self> {
        let f = Self::F;
        marker(b, f.marker_bit)?;
        let resolution = Resolution(b.try_map_bits(f.vop_time_increment_resolution, 16, |v| {
            NonZeroU16::new(v as u16).ok_or_else(|| invalid("vop_time_increment_resolution", v))
        })?);
        marker(b, f.marker_bit)?;
        let fixed_vop_time_increment = if b.bit(f.fixed_vop_rate)? {
            Some(resolution.increment(b, f.fixed_vop_time_increment, "fixed_vop_time_increment")?)
        } else {
            None
        };
        Ok(Self {
            vop_time_increment_resolution: resolution,
            fixed_vop_time_increment,
        })
    }
}
