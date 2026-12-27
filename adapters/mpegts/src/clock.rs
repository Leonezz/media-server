//! 33-bit 90 kHz PTS/DTS modular unwrapping, signed B-frame CTS preservation,
//! and 27 MHz PCR conversions.

use mpegts_formats::{PCR_TICKS_27MHZ_MOD, Pcr, TIMESTAMP_33_MAX, Timestamp33};

use crate::errors::{MpegTsAdapterError, MpegTsAdapterResult};

pub const TS_TIMESCALE: u64 = 90_000;
pub const PCR_TIMESCALE: u64 = 27_000_000;
pub const MODULO_33: i128 = 1i128 << 33;
pub const HALF_MODULO_33: i128 = 1i128 << 32;
const SUB_SAMPLE_TOLERANCE_TICKS: i128 = 90; // 1 ms at 90 kHz
const MAX_NEGATIVE_PREROLL_TICKS: i128 = 2 * TS_TIMESCALE as i128; // 2 s at 90 kHz
const SUB_SAMPLE_TOLERANCE_NS: i128 = 1_000_000; // 1 ms
const MAX_NEGATIVE_PREROLL_NS: i128 = 2_000_000_000; // 2 s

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

/// Convert nanoseconds + base 90 kHz ticks into a wrapped 33-bit `Timestamp33`.
#[inline]
pub fn ns_to_ts_ticks_mod33(ns: u64, base_ticks: u64) -> Timestamp33 {
    // Round once at the 90 kHz boundary. Truncation in both directions loses
    // a tick on remux for common rates such as 30 fps (33,333,333 ns -> 3,000).
    let ticks = (u128::from(ns) * u128::from(TS_TIMESCALE) + 500_000_000) / 1_000_000_000;
    let total = ticks.wrapping_add(u128::from(base_ticks));
    Timestamp33::new_masked(total as u64)
}

/// Convert nanoseconds + base 27 MHz ticks into a wrapped 42-bit `Pcr`.
#[inline]
pub fn ns_to_pcr(ns: u64, base_pcr_27m: u64) -> Pcr {
    let ticks = (u128::from(ns) * u128::from(PCR_TIMESCALE)) / 1_000_000_000;
    let total = ticks.wrapping_add(u128::from(base_pcr_27m)) % u128::from(PCR_TICKS_27MHZ_MOD);
    Pcr::from_ticks_27mhz(total as u64)
}

/// Convert relative 90 kHz ticks to nanoseconds using checked `i128` arithmetic.
/// Rejects negative values beyond 1 ms sub-sample rounding tolerance instead of
/// flattening distinct preroll frames to `0`.
#[inline]
pub fn ticks_to_ns_u64(rel_ticks: i128) -> MpegTsAdapterResult<u64> {
    if rel_ticks < -SUB_SAMPLE_TOLERANCE_TICKS {
        return Err(MpegTsAdapterError::TimestampOutOfRange);
    }
    if rel_ticks < 0 {
        return Ok(0);
    }
    let ns = rel_ticks
        .checked_mul(1_000_000_000)
        .ok_or(MpegTsAdapterError::TimestampOutOfRange)?
        / i128::from(TS_TIMESCALE);
    u64::try_from(ns).map_err(|_| MpegTsAdapterError::TimestampOutOfRange)
}

/// Shared timeline state unwrapping 33-bit 90 kHz timestamps across video/audio PIDs
/// and paired HLS renditions or variant switches.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct TsClockUnwrapper {
    /// Unwrapped origin anchored to the first observed media timestamp.
    origin_ticks: Option<i128>,
    /// Last unwrapped reference timestamp (tracks wraparound across 26.5h boundaries).
    last_ticks: Option<i128>,
    /// Latest observed 27 MHz PCR.
    latest_pcr: Option<Pcr>,
    /// Whether `origin_ticks` has already been observed by at least one emitted frame.
    anchored: bool,
}

impl TsClockUnwrapper {
    pub const fn new() -> Self {
        Self {
            origin_ticks: None,
            last_ticks: None,
            latest_pcr: None,
            anchored: false,
        }
    }

    pub fn reset(&mut self) {
        self.origin_ticks = None;
        self.last_ticks = None;
        self.anchored = false;
    }

    pub fn origin_ticks(&self) -> Option<i128> {
        self.origin_ticks
    }

    pub fn set_origin_ticks(&mut self, origin: i128) {
        if self.origin_ticks.is_none() {
            self.origin_ticks = Some(origin);
            self.last_ticks = Some(origin);
            self.anchored = true;
        }
    }

    pub(crate) fn mark_anchored(&mut self) {
        if self.origin_ticks.is_some() {
            self.anchored = true;
        }
    }

    pub fn latest_pcr(&self) -> Option<Pcr> {
        self.latest_pcr
    }

    pub fn observe_pcr(&mut self, pcr: Pcr) {
        self.latest_pcr = Some(pcr);
    }

    /// Share the earliest established epoch between two demuxers (e.g. HLS Primary & Audio).
    pub fn pair_with(&mut self, other: &mut Self) {
        match (self.origin_ticks, other.origin_ticks) {
            (Some(a), Some(b)) => {
                let common = a.min(b);
                let anchored = self.anchored || other.anchored;
                self.origin_ticks = Some(common);
                other.origin_ticks = Some(common);
                self.anchored = anchored;
                other.anchored = anchored;
            }
            (Some(a), None) => {
                other.origin_ticks = Some(a);
                other.last_ticks = Some(a);
                other.anchored = self.anchored;
            }
            (None, Some(b)) => {
                self.origin_ticks = Some(b);
                self.last_ticks = Some(b);
                self.anchored = other.anchored;
            }
            (None, None) => {}
        }
    }

    /// Adopt another demuxer's established epoch (e.g. after an ABR variant switch).
    pub fn align_with(&mut self, other: &Self) {
        if let Some(origin) = other.origin_ticks {
            self.origin_ticks = Some(origin);
            self.last_ticks = other.last_ticks.or(Some(origin));
            self.anchored = other.anchored;
        }
    }

    /// Unwrap a single 33-bit timestamp into absolute ticks without rejecting negative
    /// preroll offsets relative to `origin_ticks`.
    pub fn unwrap_abs_ticks(&mut self, ts: Timestamp33) -> i128 {
        let abs = self.unwrap_abs_ticks_unanchored(ts);
        self.anchored = true;
        abs
    }

    /// Unwrap a single 33-bit timestamp without locking `origin_ticks` until a frame is emitted.
    pub(crate) fn unwrap_abs_ticks_unanchored(&mut self, ts: Timestamp33) -> i128 {
        let raw = ts.get();
        match (self.origin_ticks, self.last_ticks) {
            (None, _) | (_, None) => {
                let abs = i128::from(raw);
                self.origin_ticks = Some(abs);
                self.last_ticks = Some(abs);
                abs
            }
            (Some(_), Some(prev)) => {
                let prev_mod = prev.rem_euclid(MODULO_33) as u64;
                let delta = signed_mod33_diff(raw, prev_mod);
                let abs = prev + delta;
                self.last_ticks = Some(abs);
                abs
            }
        }
    }

    /// Unwrap a `(pts, optional dts)` pair into `Option<(dts_ticks_abs, pts_ticks_abs, dts_ns, pts_ns)>`.
    ///
    /// Shares the bounded `[-2 s, 0)` preroll contract with [`Self::audio_sample_ns_opt`]:
    /// - Rejects timestamps more than 2 s before `origin_ticks` with `TimestampOutOfRange`.
    /// - Before any frame has been emitted (`!anchored`), rebases `origin_ticks` backwards
    ///   so both `dts_ns` and `pts_ns` keep exact unsigned values and CTS.
    /// - After anchoring, bounded pre-origin frames (`pts_abs < origin - 1 ms`) return `Ok(None)`
    ///   so callers can skip preroll symmetrically with audio while still caching parameter sets.
    /// - After anchoring, B-frame decode lead (`dts_abs < origin <= pts_abs - (-1 ms)`) clamps
    ///   `dts_ns` to `0` (preserving monotonic non-negative DTS and accurate PTS alignment).
    pub fn unwrap_pts_dts_opt(
        &mut self,
        pts: Timestamp33,
        dts: Option<Timestamp33>,
    ) -> MpegTsAdapterResult<Option<(i128, i128, u64, u64)>> {
        let pts_raw = pts.get();
        let dts_raw = dts.map_or(pts_raw, Timestamp33::get);

        let (dts_abs, pts_abs) = match (self.origin_ticks, self.last_ticks) {
            (None, _) | (_, None) => {
                let base_dts = i128::from(dts_raw);
                let cts = signed_mod33_diff(pts_raw, dts_raw);
                let base_pts = base_dts + cts;
                let origin = base_dts.min(base_pts);
                self.origin_ticks = Some(origin);
                self.last_ticks = Some(base_dts);
                self.anchored = true;
                (base_dts, base_pts)
            }
            (Some(_origin), Some(prev)) => {
                let prev_mod = prev.rem_euclid(MODULO_33) as u64;
                let delta_dts = signed_mod33_diff(dts_raw, prev_mod);
                let dts_abs = prev + delta_dts;
                let cts = signed_mod33_diff(pts_raw, dts_raw);
                let pts_abs = dts_abs + cts;
                // Advance the wrap anchor even when DTS jumps backwards slightly (reordering),
                // because `signed_mod33_diff` handles negative deltas accurately.
                self.last_ticks = Some(dts_abs);
                (dts_abs, pts_abs)
            }
        };

        let mut origin = self.origin_ticks.expect("initialized above");
        let mut dts_rel = dts_abs - origin;
        let mut pts_rel = pts_abs - origin;
        if dts_rel < -MAX_NEGATIVE_PREROLL_TICKS || pts_rel < -MAX_NEGATIVE_PREROLL_TICKS {
            return Err(MpegTsAdapterError::TimestampOutOfRange);
        }
        if !self.anchored
            && (dts_rel < -SUB_SAMPLE_TOLERANCE_TICKS || pts_rel < -SUB_SAMPLE_TOLERANCE_TICKS)
        {
            origin = origin.min(dts_abs).min(pts_abs);
            self.origin_ticks = Some(origin);
            self.anchored = true;
            dts_rel = dts_abs - origin;
            pts_rel = pts_abs - origin;
        } else if pts_rel < -SUB_SAMPLE_TOLERANCE_TICKS {
            return Ok(None);
        }
        let dts_ns = if dts_rel < -SUB_SAMPLE_TOLERANCE_TICKS {
            0
        } else {
            ticks_to_ns_u64(dts_rel)?
        };
        let pts_ns = ticks_to_ns_u64(pts_rel)?;
        self.anchored = true;
        Ok(Some((dts_abs, pts_abs, dts_ns, pts_ns)))
    }

    /// Unwrap a `(pts, optional dts)` pair into `(dts_ticks_abs, pts_ticks_abs, dts_ns, pts_ns)`.
    /// Preserves both positive and negative signed composition offsets across 33-bit wraparound.
    pub fn unwrap_pts_dts(
        &mut self,
        pts: Timestamp33,
        dts: Option<Timestamp33>,
    ) -> MpegTsAdapterResult<(i128, i128, u64, u64)> {
        self.unwrap_pts_dts_opt(pts, dts)?
            .ok_or(MpegTsAdapterError::TimestampOutOfRange)
    }

    /// Unwrap an audio sample anchored at an unwrapped PES PTS tick value plus `sample_offset`
    /// samples at `sample_rate` Hz (eliminating cumulative rounding drift across multi-frame PES).
    /// Returns `Ok(None)` for bounded pre-origin preroll samples (`[-2 s, -1 ms)`) so callers
    /// skip them cleanly instead of flattening multiple frames onto timestamp `0`.
    pub fn audio_sample_ns_opt(
        &self,
        pes_pts_abs_ticks: i128,
        sample_offset: u64,
        sample_rate: u32,
    ) -> MpegTsAdapterResult<Option<(u64, u64)>> {
        let origin = self.origin_ticks.unwrap_or(pes_pts_abs_ticks);
        let rate = i128::from(sample_rate.max(1));
        let base_ns = (pes_pts_abs_ticks - origin)
            .checked_mul(1_000_000_000)
            .ok_or(MpegTsAdapterError::TimestampOutOfRange)?
            / i128::from(TS_TIMESCALE);
        let offset_ns = i128::from(sample_offset)
            .checked_mul(1_000_000_000)
            .ok_or(MpegTsAdapterError::TimestampOutOfRange)?
            / rate;
        let ns_i128 = base_ns
            .checked_add(offset_ns)
            .ok_or(MpegTsAdapterError::TimestampOutOfRange)?;
        if ns_i128 < -MAX_NEGATIVE_PREROLL_NS {
            return Err(MpegTsAdapterError::TimestampOutOfRange);
        }
        if ns_i128 < -SUB_SAMPLE_TOLERANCE_NS {
            return Ok(None);
        }
        let ns =
            u64::try_from(ns_i128.max(0)).map_err(|_| MpegTsAdapterError::TimestampOutOfRange)?;
        let ticks_rel = (pes_pts_abs_ticks - origin)
            .saturating_add(i128::from(sample_offset) * i128::from(TS_TIMESCALE) / rate);
        let ticks_u64 = u64::try_from(ticks_rel.max(0)).unwrap_or(0);
        Ok(Some((ns, ticks_u64)))
    }

    /// Unwrap an audio sample anchored at an unwrapped PES PTS tick value plus `sample_offset`
    /// samples at `sample_rate` Hz. Rejects preroll more than 1 ms before `origin_ticks`.
    pub fn audio_sample_ns(
        &self,
        pes_pts_abs_ticks: i128,
        sample_offset: u64,
        sample_rate: u32,
    ) -> MpegTsAdapterResult<(u64, u64)> {
        self.audio_sample_ns_opt(pes_pts_abs_ticks, sample_offset, sample_rate)?
            .ok_or(MpegTsAdapterError::TimestampOutOfRange)
    }
}
