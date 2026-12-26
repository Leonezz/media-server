//! 33-bit 90 kHz PTS/DTS modular unwrapping and nanosecond conversion for MPEG-PS.

use mpegps_formats::{TIMESTAMP_33_MAX, Timestamp33};

use crate::errors::{MpegPsAdapterError, MpegPsAdapterResult};

pub const PS_TIMESCALE: u64 = 90_000;
pub const MODULO_33: i128 = 1i128 << 33;
pub const HALF_MODULO_33: i128 = 1i128 << 32;

/// Signed difference `(a - b)` modulo `2^33`, mapped into `[-2^32, 2^32)`.
#[inline]
pub fn signed_mod33_diff(a: u64, b: u64) -> i128 {
    let a = i128::from(a & TIMESTAMP_33_MAX);
    let b = i128::from(b & TIMESTAMP_33_MAX);
    let mut delta = a - b;
    if delta >= HALF_MODULO_33 {
        delta -= MODULO_33;
    } else if delta < -HALF_MODULO_33 {
        delta += MODULO_33;
    }
    delta
}

/// Convert nanoseconds to a wrapped 33-bit 90 kHz [`Timestamp33`].
#[inline]
pub fn ns_to_ps_ticks(ns: u64, base_ticks: u64) -> Timestamp33 {
    let ticks = (u128::from(ns) * u128::from(PS_TIMESCALE)) / 1_000_000_000;
    Timestamp33::new_masked(ticks.wrapping_add(u128::from(base_ticks)) as u64)
}

/// Convert relative 90 kHz ticks to nanoseconds (`ticks * 100_000 / 9`).
#[inline]
pub fn ticks_to_ns_u64(rel_ticks: i128) -> MpegPsAdapterResult<u64> {
    if rel_ticks <= 0 {
        return Ok(0);
    }
    let ns = rel_ticks
        .checked_mul(100_000)
        .ok_or(MpegPsAdapterError::TimestampOutOfRange)?
        / 9;
    u64::try_from(ns).map_err(|_| MpegPsAdapterError::TimestampOutOfRange)
}

/// Shared 33-bit 90 kHz timeline unwrapper anchored to the first observed media timestamp.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PsClockUnwrapper {
    origin_ticks: Option<i128>,
    last_ticks: Option<i128>,
}

impl PsClockUnwrapper {
    pub const fn new() -> Self {
        Self {
            origin_ticks: None,
            last_ticks: None,
        }
    }

    pub fn reset(&mut self) {
        self.origin_ticks = None;
        self.last_ticks = None;
    }

    pub fn unwrap_to_ns(&mut self, ts: Timestamp33) -> MpegPsAdapterResult<u64> {
        let raw = ts.get() & TIMESTAMP_33_MAX;
        let unwrapped = match self.last_ticks {
            None => i128::from(raw),
            Some(prev) => {
                let prev_mod = prev.rem_euclid(MODULO_33) as u64;
                prev + signed_mod33_diff(raw, prev_mod)
            }
        };
        let origin = *self.origin_ticks.get_or_insert(unwrapped);
        self.last_ticks = Some(unwrapped);
        ticks_to_ns_u64(unwrapped - origin)
    }

    /// Unwrap `(pts, dts)` into `(pts_ns, dts_ns)` while advancing the shared reference.
    /// Anchors `origin_ticks` to `min(pts, dts)` on the first pair and never rewinds it mid-stream.
    pub fn unwrap_pair_ns(
        &mut self,
        pts: Option<Timestamp33>,
        dts: Option<Timestamp33>,
    ) -> MpegPsAdapterResult<(u64, u64)> {
        match (pts, dts) {
            (Some(p), Some(d)) => {
                let p_raw = p.get() & TIMESTAMP_33_MAX;
                let d_raw = d.get() & TIMESTAMP_33_MAX;
                let (p_unwrapped, d_unwrapped) = match self.last_ticks {
                    None => {
                        let d_u = i128::from(d_raw);
                        let p_u = d_u + signed_mod33_diff(p_raw, d_raw);
                        (p_u, d_u)
                    }
                    Some(prev) => {
                        let prev_mod = prev.rem_euclid(MODULO_33) as u64;
                        let d_u = prev + signed_mod33_diff(d_raw, prev_mod);
                        let d_mod = d_u.rem_euclid(MODULO_33) as u64;
                        let p_u = d_u + signed_mod33_diff(p_raw, d_mod);
                        (p_u, d_u)
                    }
                };
                let origin = *self
                    .origin_ticks
                    .get_or_insert_with(|| p_unwrapped.min(d_unwrapped));
                self.last_ticks = Some(d_unwrapped);
                Ok((
                    ticks_to_ns_u64(p_unwrapped - origin)?,
                    ticks_to_ns_u64(d_unwrapped - origin)?,
                ))
            }
            (Some(p), None) => {
                let ns = self.unwrap_to_ns(p)?;
                Ok((ns, ns))
            }
            (None, Some(d)) => {
                let ns = self.unwrap_to_ns(d)?;
                Ok((ns, ns))
            }
            (None, None) => Ok((0, 0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_unwrapper_anchors_first_pair_without_midstream_rewind() {
        let mut clock = PsClockUnwrapper::new();
        // First pair has PTS < DTS; origin anchors to min(pts, dts) = 9000.
        let (pts0, dts0) = clock
            .unwrap_pair_ns(
                Some(Timestamp33::new_masked(9_000)),
                Some(Timestamp33::new_masked(12_600)),
            )
            .unwrap();
        assert_eq!(pts0, 0);
        assert_eq!(dts0, 40_000_000);

        // A later timestamp earlier than origin clamps to 0 without rewinding origin.
        let earlier = clock.unwrap_to_ns(Timestamp33::new_masked(5_400)).unwrap();
        assert_eq!(earlier, 0);
        let later = clock.unwrap_to_ns(Timestamp33::new_masked(18_000)).unwrap();
        assert_eq!(later, 100_000_000);
    }
}
