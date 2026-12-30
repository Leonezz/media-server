//! 33-bit 90 kHz PTS/DTS modular unwrapping, signed B-frame CTS preservation,
//! and 27 MHz PCR conversions.

use codec_vvc::{
    VvcAccessUnit, VvcCodecError,
    access::{VvcHrdClock, VvcHrdTime},
};
use mpegts_formats::{PCR_TICKS_27MHZ_MOD, Pcr, Timestamp33};

use crate::errors::{MpegTsAdapterError, MpegTsAdapterResult};

use mpeg2_formats::{HALF_MODULO_33, MODULO_33, TIMESCALE, ns_to_ticks_mod33, signed_mod33_diff};
pub const PCR_TIMESCALE: u64 = 27_000_000;
const SUB_SAMPLE_TOLERANCE_TICKS: i128 = 90; // 1 ms at 90 kHz
const MAX_NEGATIVE_PREROLL_TICKS: i128 = 2 * TIMESCALE as i128; // 2 s at 90 kHz
const SUB_SAMPLE_TOLERANCE_NS: i128 = 1_000_000; // 1 ms
const MAX_NEGATIVE_PREROLL_NS: i128 = 2_000_000_000; // 2 s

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
    mpeg2_formats::nonnegative_ticks_to_ns(rel_ticks).ok_or(MpegTsAdapterError::TimestampOutOfRange)
}

/// H.222.0 §2.4.3.7 timestamps the *nominal* removal and output.
/// H.266 (1608) may shift the decoder's actual removal, and hence
/// (1610)'s output, by the same number of ClockTicks for this AU.
#[derive(Clone, Default)]
pub(crate) struct VvcPesClock(Option<std::sync::Arc<VvcTiming>>);

#[derive(Clone, Default)]
struct VvcTiming {
    clock: VvcHrdClock,
    // Only the mux has a media input. Keep its actual origin in the
    // original timebase, independent of the emitted nominal PES origin.
    media_origin_ns: Option<u64>,
    last_dts: Option<Timestamp33>,
    elapsed: i128,
}

impl VvcTiming {
    fn check_media(
        origin: u64,
        dts_ns: u64,
        pts_ns: u64,
        actual: VvcHrdTime,
    ) -> Result<(), &'static str> {
        // The source may have independently rounded PES/RTP timestamps.
        // Allow one 90 kHz tick in their difference plus the <1 ns loss
        // in projecting it to integer nanoseconds. Rounding again to PES
        // ticks here could reject a correctly demuxed fractional delay.
        let scale = i128::from(actual.time_scale);
        let tick = i128::from(actual.num_units_in_tick) * 1_000_000_000;
        let tolerance = scale * 1_000_000_000 / i128::from(TIMESCALE) + scale;
        let agrees = |stamp: u64, delay: u64| {
            let elapsed = i128::from(stamp) - i128::from(origin);
            (elapsed * scale - i128::from(delay) * tick).abs() <= tolerance
        };
        if !agrees(dts_ns, actual.removal) {
            return Err("VVC DTS conflicts with actual CPB removal time");
        }
        if !agrees(pts_ns, actual.output) {
            return Err("VVC PTS conflicts with actual DPB output time");
        }
        Ok(())
    }

    fn check_pes(
        &mut self,
        dts: Timestamp33,
        pts: Timestamp33,
        time: VvcHrdTime,
    ) -> Result<(), &'static str> {
        // A shared media origin may move when renditions pair. Accumulate
        // exact modular differences on the ordered PID group instead.
        if let Some(last) = self.last_dts {
            self.elapsed += signed_mod33_diff(dts.get(), last.get());
        }
        self.last_dts = Some(dts);
        // The origin and each timestamp may round separately. Allow at
        // most one tick of error in their difference, without drift.
        let scale = i128::from(time.time_scale);
        let tick = i128::from(time.num_units_in_tick) * i128::from(TIMESCALE);
        let agrees =
            |stamp: i128, delay: u64| (stamp * scale - i128::from(delay) * tick).abs() <= scale;
        if !agrees(self.elapsed, time.removal) {
            return Err("VVC DTS conflicts with nominal CPB removal time");
        }
        let output = self.elapsed + signed_mod33_diff(pts.get(), dts.get());
        if !agrees(output, time.output) {
            return Err("VVC PTS conflicts with nominal DPB output time");
        }
        Ok(())
    }
}

/// A nominal VVC timestamp can precede the media origin by more than
/// the permitted preroll until its AU supplies the HRD adjustment.
pub(crate) enum Preroll {
    CheckNow,
    AwaitHrd,
}

/// Exact late-arrival adjustment in fractional 90 kHz ticks.
#[derive(Clone, Copy)]
pub(crate) struct VvcLateness {
    ticks: i128,
    scale: i128,
}

impl VvcLateness {
    const ZERO: Self = Self { ticks: 0, scale: 1 };

    fn new(actual: VvcHrdTime, nominal: VvcHrdTime, initial: u64) -> Result<Self, &'static str> {
        // Each timeline is relative to its own first removal. Add back
        // AU 0's lateness to retain phase against other PIDs.
        let late = i128::from(actual.removal) + i128::from(initial) - i128::from(nominal.removal);
        if late == 0 {
            return Ok(Self::ZERO);
        }
        let ticks = late * i128::from(actual.num_units_in_tick) * i128::from(TIMESCALE);
        let scale = i128::from(actual.time_scale);
        if !(0..HALF_MODULO_33 * scale).contains(&ticks) {
            return Err("ambiguous VVC low-delay clock adjustment");
        }
        Ok(Self { ticks, scale })
    }

    fn nominal(self, ns: u64, base: u64) -> Timestamp33 {
        if self.ticks == 0 {
            return ns_to_ticks_mod33(ns, base);
        }
        // Subtract before rounding. At AU 0 this can precede the media
        // origin. Stay signed up to the final wrap onto the PES timeline.
        let divisor = 1_000_000_000 * self.scale;
        let time = i128::from(ns) * i128::from(TIMESCALE) * self.scale - 1_000_000_000 * self.ticks;
        let ticks = (time + divisor / 2).div_euclid(divisor);
        Timestamp33::new_masked((ticks + i128::from(base)).rem_euclid(MODULO_33) as u64)
    }
}

impl VvcPesClock {
    fn next<T>(
        &mut self,
        unit: &VvcAccessUnit<T>,
    ) -> Result<Option<(VvcTiming, VvcHrdTime)>, &'static str> {
        let mut next = self.0.as_deref().cloned().unwrap_or_default();
        let mut time = next.clock.observe(unit);
        // Joining a new independent sequence can change the HRD model,
        // or end a previous sequence's in-band clock altogether.
        if self.0.is_some() && time.is_err() && unit.can_start_stream() {
            let mut fresh = VvcTiming::default();
            let first = fresh.clock.observe(unit);
            if matches!(time, Err(VvcCodecError::Unsupported { .. })) || matches!(first, Ok(None)) {
                time = first;
                next = fresh;
            }
        }
        match time {
            Ok(Some(time)) => Ok(Some((next, time))),
            // External arrival schedules and a partial BP give no
            // independent evidence against the PES clock. Never bridge
            // the resulting gap with a stale predictor.
            Ok(None) | Err(VvcCodecError::Unsupported { .. }) => {
                self.0 = None;
                Ok(None)
            }
            Err(VvcCodecError::InvalidPicture { reason }) => Err(reason),
            Err(_) => Err("invalid VVC HRD timing"),
        }
    }

    pub(crate) fn mux<T>(
        &mut self,
        unit: &VvcAccessUnit<T>,
        dts_ns: u64,
        pts_ns: u64,
        base: u64,
    ) -> Result<(Timestamp33, Timestamp33), &'static str> {
        let Some((mut next, actual)) = self.next(unit)? else {
            return Ok((
                ns_to_ticks_mod33(dts_ns, base),
                ns_to_ticks_mod33(pts_ns, base),
            ));
        };
        let nominal = next.clock.nominal_time().expect("observed HRD time");
        let initial = next.clock.initial_lateness();
        let late = VvcLateness::new(actual, nominal, initial)?;
        let origin = *next.media_origin_ns.get_or_insert(dts_ns);
        // When the two origins and both times agree, the existing PES
        // check below already checks the unmodified input timestamps.
        if initial != 0 || late.ticks != 0 {
            VvcTiming::check_media(origin, dts_ns, pts_ns, actual)?;
        }
        let dts = late.nominal(dts_ns, base);
        let pts = late.nominal(pts_ns, base);
        next.check_pes(dts, pts, nominal)?;
        self.0 = Some(std::sync::Arc::new(next));
        Ok((dts, pts))
    }

    pub(crate) fn demux<T>(
        &mut self,
        unit: &VvcAccessUnit<T>,
        dts: Timestamp33,
        pts: Timestamp33,
    ) -> Result<VvcLateness, &'static str> {
        let Some((mut next, actual)) = self.next(unit)? else {
            return Ok(VvcLateness::ZERO);
        };
        let nominal = next.clock.nominal_time().expect("observed HRD time");
        next.check_pes(dts, pts, nominal)?;
        let late = VvcLateness::new(actual, nominal, next.clock.initial_lateness())?;
        self.0 = Some(std::sync::Arc::new(next));
        Ok(late)
    }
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
        let (dts, pts) = self.unwrap_video_ticks(pts, dts, Preroll::CheckNow)?;
        Ok(self
            .video_time_ns(dts, pts)?
            .map(|(dn, pn)| (dts, pts, dn, pn)))
    }

    /// Commit the wrap anchor in decoding order. A caller waiting for
    /// an AU delimiter may need to project these ticks in a later epoch.
    pub(crate) fn unwrap_video_ticks(
        &mut self,
        pts: Timestamp33,
        dts: Option<Timestamp33>,
        preroll: Preroll,
    ) -> MpegTsAdapterResult<(i128, i128)> {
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

        let origin = self.origin_ticks.expect("initialized above");
        let first = dts_abs.min(pts_abs);
        if first - origin < -MAX_NEGATIVE_PREROLL_TICKS {
            // Do not rebase a provisional audio origin on a nominal
            // timestamp outside the window. The actual time is checked
            // by video_time_after once the complete AU is available.
            if matches!(preroll, Preroll::CheckNow) {
                return Err(MpegTsAdapterError::TimestampOutOfRange);
            }
        } else if !self.anchored && first - origin < -SUB_SAMPLE_TOLERANCE_TICKS {
            self.origin_ticks = Some(first);
        }
        self.anchored = true;
        Ok((dts_abs, pts_abs))
    }

    pub(crate) fn video_time_ns(
        &self,
        dts: i128,
        pts: i128,
    ) -> MpegTsAdapterResult<Option<(u64, u64)>> {
        self.video_time_after(dts, pts, VvcLateness::ZERO)
    }

    pub(crate) fn video_time_after(
        &self,
        dts: i128,
        pts: i128,
        late: VvcLateness,
    ) -> MpegTsAdapterResult<Option<(u64, u64)>> {
        let origin = self
            .origin_ticks
            .ok_or(MpegTsAdapterError::TimestampOutOfRange)?;
        // A nominal timestamp can be in preroll while the actual picture
        // is on time. Apply preroll policy only after the HRD adjustment.
        let relative = |stamp: i128| {
            stamp
                .checked_sub(origin)
                .and_then(|v| v.checked_mul(late.scale))
                .and_then(|v| v.checked_add(late.ticks))
                .ok_or(MpegTsAdapterError::TimestampOutOfRange)
        };
        let dts_rel = relative(dts)?;
        let pts_rel = relative(pts)?;
        if dts_rel.min(pts_rel) < -MAX_NEGATIVE_PREROLL_TICKS * late.scale {
            return Err(MpegTsAdapterError::TimestampOutOfRange);
        }
        if pts_rel < -SUB_SAMPLE_TOLERANCE_TICKS * late.scale {
            return Ok(None);
        }
        let ns = |stamp: i128| {
            if late.ticks == 0 {
                return ticks_to_ns_u64(stamp.max(0));
            }
            let scaled = stamp
                .max(0)
                .checked_mul(1_000_000_000)
                .ok_or(MpegTsAdapterError::TimestampOutOfRange)?;
            u64::try_from(scaled / (i128::from(TIMESCALE) * late.scale))
                .map_err(|_| MpegTsAdapterError::TimestampOutOfRange)
        };
        Ok(Some((ns(dts_rel)?, ns(pts_rel)?)))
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
            / i128::from(TIMESCALE);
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
            .saturating_add(i128::from(sample_offset) * i128::from(TIMESCALE) / rate);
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
