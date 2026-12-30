//! H.266 V4 §§C.2.2–3. AU-level T0 hypothetical stream scheduler.
//! Keep the exact final arrival relative to the current nominal removal.
//! The correction in (1608) affects this AU only, never the HSS or next BP.

use super::{AuByteLimit, Period, clock_overflow, nal_bytes};
use crate::{
    VvcAccessUnit, VvcCodecError, VvcCodecResult, VvcConfig, VvcNalUnit,
    access::{VvcCpbSchedule, VvcGeneralTimingHrd, VvcHrdSublayer, VvcTypeIIBytes},
};
use codec_h26x::VvcBufferingPeriod;
use std::sync::Arc;

const BP_HZ: i128 = 90_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Initial {
    delay: u32,
    offset: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Initials {
    vcl: Option<Initial>,
    nal: Option<Initial>,
}

impl Initials {
    /// Retain each signalled conformance point independently.
    pub(super) fn from_bp(bp: &VvcBufferingPeriod) -> Option<Self> {
        let [row] = bp.sublayers.as_slice() else {
            return None;
        };
        let [cpb] = row.as_slice() else { return None };
        if bp.bp_max_sublayers_minus1 != 0
            || bp.du_hrd.is_some()
            || bp.bp_use_alt_cpb_params_flag.is_some()
            || bp.bp_concatenation_flag
            || bp.bp_max_initial_removal_delay_for_concatenation.is_some()
        {
            return None;
        }
        if cpb.bp_nal_initial_cpb_removal_delay.is_some()
            != cpb.bp_nal_initial_cpb_removal_offset.is_some()
            || cpb.bp_vcl_initial_cpb_removal_delay.is_some()
                != cpb.bp_vcl_initial_cpb_removal_offset.is_some()
        {
            return None;
        }
        let pair = |delay: Option<u32>, offset: Option<u32>| {
            Some(Initial {
                delay: delay?,
                offset: offset?,
            })
        };
        Some(Self {
            vcl: pair(
                cpb.bp_vcl_initial_cpb_removal_delay,
                cpb.bp_vcl_initial_cpb_removal_offset,
            ),
            nal: pair(
                cpb.bp_nal_initial_cpb_removal_delay,
                cpb.bp_nal_initial_cpb_removal_offset,
            ),
        })
    }
}

// Signed whole ClockTicks and a non-negative fraction in units of 1/tick.
// Splitting the two avoids multiplying the absolute timeline by a rate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Phase(i128, i128);

impl Phase {
    fn new(n: i128, tick: i128) -> Self {
        Self(n.div_euclid(tick), n.rem_euclid(tick))
    }
}

// §C.4 item 2. A removal can overflow only when more than free bits
// arrive after this AU and before its removal. Future idle time of at least
// slack makes that impossible, even at the full signalled rate.
#[derive(Clone, Copy, Debug)]
struct Limit {
    free: u64,
    slack: i128,
}

// Budgets for the retained candidates, not constraints on the bitstream.
// All but the first and last pages are full. A cloned clock shares these
// slices even after it advances: only the two boundaries need rewriting.
const MAX_LIMITS: usize = 64 * 1024 / size_of::<Limit>();
const PAGE_LIMITS: usize = 64;

#[derive(Clone, Debug)]
struct Page {
    entries: Arc<[Limit]>,
    spent: u64,
    idle: i128,
}

impl Page {
    fn new(earlier: impl IntoIterator<Item = Limit>, last: Limit) -> Self {
        Self {
            entries: earlier.into_iter().chain([last]).collect(),
            spent: 0,
            idle: 0,
        }
    }

    fn last_slack(&self) -> i128 {
        self.entries.last().expect("non-empty limit page").slack - self.idle
    }

    fn remaining(&self, entry: Limit) -> Limit {
        Limit {
            free: entry.free - self.spent,
            slack: entry.slack - self.idle,
        }
    }
}

// Constant-rate arrivals have no future idle time. The earliest possible
// overflow subsumes all later ones. Sparse VBR limits are sorted by both
// remaining bits and slack, with no allocation for an empty frontier.
#[derive(Clone, Debug)]
enum Supply {
    Constant {
        free: Option<u64>,
    },
    Variable {
        earliest: Phase,
        limits: Option<Arc<Vec<Page>>>,
        incomplete: bool,
    },
}

fn overflow() -> VvcCodecError {
    VvcCodecError::picture("VVC coded picture buffer overflow")
}

#[derive(Clone, Debug)]
pub(super) struct Arrival {
    tick: i128,
    scale: u32,
    capacity_bits: u64,
    supply: Supply,
    end: Phase,
    started: bool,
}

impl Period {
    pub(super) fn arrival(&self, config: &VvcConfig) -> VvcCodecResult<Arrival> {
        let unsupported = || VvcCodecError::unsupported("low-delay VVC HRD schedule");
        let sps = config.sequence();
        if !config.is_independent_layer()
            || sps.prefix.sps_max_sublayers_minus1 != 0
            || !self.covers(0)
        {
            return Err(unsupported());
        }
        let hrd = sps.timing_hrd.as_ref().ok_or_else(unsupported)?;
        let row = hrd.sublayers.first().ok_or_else(unsupported)?;
        let Some(Initials {
            vcl: Some(initial),
            nal: None,
        }) = self.initial
        else {
            return Err(unsupported());
        };
        Arrival::new(initial, &hrd.general, row)
    }
}

// §C.2.3. Only low delay can defer removal to a later ClockTick.
// A subsequent BP uses (1602) on its first AU instead of (1601).
#[derive(Clone, Copy)]
enum Removal {
    LowDelay,
    Nominal,
    Subsequent(Phase),
}

fn type_i_len<T>(units: &[(VvcNalUnit, T)]) -> VvcCodecResult<u64> {
    units.iter().try_fold(0_u64, |total, (nal, _)| {
        total
            .checked_add(nal_bytes(nal, false) as u64)
            .ok_or_else(clock_overflow)
    })
}

impl Arrival {
    fn subsequent(
        &mut self,
        next: &Self,
        initial: Initial,
        delta: u64,
        bp_tick: i128,
    ) -> VvcCodecResult<Removal> {
        // (1612)–(1614). The previous final arrival, relative to
        // this removal, must be strictly below (1 - delay)/90000,
        // and for CBR strictly above (-1 - delay)/90000. Keeping the
        // thresholds as phases handles both exact and fractional ticks.
        let previous = self.previous(delta)?;
        let boundary =
            |offset: i128| Phase::new((offset - i128::from(initial.delay)) * bp_tick, self.tick);
        if previous >= boundary(1)
            || (matches!(self.supply, Supply::Constant { .. }) && previous <= boundary(-1))
        {
            return Err(VvcCodecError::picture(
                "VVC initial removal delay conflicts with previous arrival",
            ));
        }
        if let (Supply::Variable { earliest, .. }, Supply::Variable { earliest: new, .. }) =
            (&mut self.supply, &next.supply)
        {
            *earliest = *new;
        }
        Ok(Removal::Subsequent(next.end))
    }

    fn previous(&self, delta: u64) -> VvcCodecResult<Phase> {
        Ok(Phase(
            self.end
                .0
                .checked_sub(i128::from(delta))
                .ok_or_else(clock_overflow)?,
            self.end.1,
        ))
    }

    // The clock already checks the time base. The remaining schedule
    // parameters are fixed by a single BP, one CPB and its HSS.
    fn same_schedule(&self, other: &Self) -> bool {
        self.tick == other.tick
            && self.scale == other.scale
            && self.capacity_bits == other.capacity_bits
            && std::mem::discriminant(&self.supply) == std::mem::discriminant(&other.supply)
    }

    pub(super) fn receive<T>(
        &mut self,
        delta: u64,
        units: &[(VvcNalUnit, T)],
        crossing: &mut Option<usize>,
    ) -> VvcCodecResult<u64> {
        self.advance_tracked(delta, type_i_len(units)?, Removal::LowDelay, |limit| {
            *crossing = AuByteLimit::type_i(limit).excess(units);
        })
    }

    pub(super) fn new(
        initial: Initial,
        general: &VvcGeneralTimingHrd,
        row: &VvcHrdSublayer,
    ) -> VvcCodecResult<Self> {
        let unsupported = || VvcCodecError::unsupported("low-delay VVC HRD schedule");
        let [cpb] = row.vcl_schedules.as_slice() else {
            return Err(unsupported());
        };
        if row.low_delay_hrd_flag != Some(true)
            || !row.nal_schedules.is_empty()
            || general.general_nal_hrd_params_present_flag
            || !general.general_vcl_hrd_params_present_flag
            || general.tick_divisor_minus2.is_some()
            || general.num_units_in_tick == 0
            || general.time_scale == 0
        {
            return Err(unsupported());
        }
        let (rate, capacity_bits) = cpb.au_limits(general).ok_or_else(unsupported)?;
        Ok(Self::bounded(
            initial,
            general,
            rate,
            capacity_bits,
            cpb.cbr_flag,
        ))
    }

    fn bounded(
        initial: Initial,
        general: &VvcGeneralTimingHrd,
        rate: u64,
        capacity_bits: u64,
        cbr: bool,
    ) -> Self {
        // The BP parser and operation-point check already bound the delay.
        // In units of 1 / (BitRate * 90000 * time_scale) seconds, (109)
        // limits BitRate to 2^53. Even the sum of both u32 BP values
        // times BitRate * time_scale fits in 118 bits.
        let tick = i128::from(rate) * BP_HZ * i128::from(general.num_units_in_tick);
        let bp_tick = i128::from(rate) * i128::from(general.time_scale);
        let first = -i128::from(initial.delay) * bp_tick;
        Self {
            tick,
            scale: general.time_scale,
            capacity_bits,
            supply: if cbr {
                Supply::Constant { free: None }
            } else {
                Supply::Variable {
                    earliest: Phase::new(first - i128::from(initial.offset) * bp_tick, tick),
                    limits: None,
                    incomplete: false,
                }
            },
            // AU 0 starts arriving at zero, (1604) schedules removal at delay/90000.
            end: Phase::new(first, tick),
            started: false,
        }
    }

    /// Whether §C.4 item 2 has been checked without losing a pending
    /// constraint in this schedule. Exhaustion cannot invalidate the HSS
    /// clock or erase an overflow proved by one of the retained limits.
    pub(super) fn occupancy_complete(&self) -> bool {
        !matches!(
            self.supply,
            Supply::Variable {
                incomplete: true,
                ..
            }
        )
    }

    /// Delta between nominal removals (zero only at AU 0). Count complete
    /// Use exact end-of-arrival times even when (1608) adds whole ticks.
    fn advance_tracked(
        &mut self,
        nominal_delta: u64,
        bytes: u64,
        removal: Removal,
        at: impl FnOnce(u64),
    ) -> VvcCodecResult<u64> {
        if self.started == (nominal_delta == 0) {
            return Err(VvcCodecError::picture(
                "invalid nominal VVC removal interval",
            ));
        }
        // §C.4 item 2. An entire AU must fit before its instantaneous
        // removal. Check this before subtracting the AU from the capacity.
        if bytes > self.capacity_bits / 8 {
            at(self.capacity_bits / 8);
            return Err(VvcCodecError::picture(
                "VVC access unit exceeds CPB capacity",
            ));
        }
        let bits = bytes * 8;
        let previous = self.previous(nominal_delta)?;
        // (1598)–(1601). CBR follows the previous final arrival, VBR
        // may require a later start. The BP offset never delays AU 0.
        let start = match self.supply {
            Supply::Constant { .. } => previous,
            Supply::Variable { earliest, .. } => previous.max(match removal {
                Removal::Subsequent(first) => first,
                _ => earliest,
            }),
        };
        // (1603). Only a fractional tick and one AU enter this product.
        let added = Phase::new(
            start.1 + i128::from(bits) * BP_HZ * i128::from(self.scale),
            self.tick,
        );
        let whole = start.0.checked_add(added.0).ok_or_else(clock_overflow)?;
        let end = Phase(whole, added.1);
        if end > Phase(0, 0) && !matches!(removal, Removal::LowDelay) {
            // At a proven crossing the non-negative time left cannot
            // exceed this AU's size at the declared supply rate.
            let remaining = if start < Phase(0, 0) {
                (-start.0 * self.tick - start.1) / (8 * BP_HZ * i128::from(self.scale))
            } else {
                0
            };
            at(remaining as u64);
            return Err(VvcCodecError::picture("VVC coded picture buffer underflow"));
        }
        let late = u64::try_from(whole.max(0))
            .ok()
            .and_then(|v| v.checked_add(u64::from(whole >= 0 && added.1 != 0)))
            .ok_or_else(clock_overflow)?;
        self.check_capacity(previous, start, end, late, bits)
            .map_err(|bits_left| {
                at(bits_left / 8);
                overflow()
            })?;
        self.end = end;
        self.started = true;
        Ok(late)
    }

    // At the end of a burst, a pending AU's remaining slack is
    //   removal - current_final_arrival - free / BitRate.
    // The next burst consumes both time and free bits at BitRate. Only
    // idle time cuts the slack. Comparing *before* the burst catches
    // even fractional bits arriving before a prior AU's removal.
    fn check_capacity(
        &mut self,
        previous: Phase,
        start: Phase,
        end: Phase,
        late: u64,
        bits: u64,
    ) -> Result<(), u64> {
        let free = self.capacity_bits - bits;
        let fill = i128::from(free) * BP_HZ * i128::from(self.scale);
        let (limits, incomplete) = match &mut self.supply {
            Supply::Constant { free: pending } => {
                if let Some(left) = pending {
                    *left = left.checked_sub(bits).ok_or(*left)?;
                } else {
                    let mut latest = Phase::new(-fill, self.tick);
                    latest.0 += i128::from(late);
                    if end < latest {
                        *pending = Some(free);
                    }
                }
                return Ok(());
            }
            Supply::Variable {
                limits, incomplete, ..
            } => (limits, incomplete),
        };
        // For VBR, (1601) bounds an early arrival by the BP delay plus
        // offset (< 2^118 scaled units). A late arrival has less than
        // one tick left. A larger idle gap expires *all* prior limits.
        let slack = (i128::from(late) - end.0) * self.tick - end.1 - fill;
        if slack <= 0 && limits.is_none() {
            return Ok(());
        }
        let gap = (start.0 - previous.0)
            .saturating_mul(self.tick)
            .saturating_add(start.1 - previous.1);
        // The expired limits form a prefix. Check the smallest surviving
        // allowance before changing any page or the completeness flag.
        let pages = limits.as_deref().map(Vec::as_slice).unwrap_or_default();
        let first = pages.partition_point(|p| p.last_slack() <= gap);
        let skip = if let Some(head) = pages.get(first) {
            // The last entry survives, so adding this gap cannot overflow.
            let skip = head.entries.partition_point(|p| p.slack <= head.idle + gap);
            let left = head.entries[skip].free - head.spent;
            if left < bits {
                return Err(left);
            }
            skip
        } else if slack <= 0 {
            *limits = None;
            return Ok(());
        } else {
            0
        };

        let pages = Arc::make_mut(limits.get_or_insert_default());
        pages.drain(..first);
        if skip != 0 {
            pages[0].entries = Arc::from(&pages[0].entries[skip..]);
        }
        for page in pages.iter_mut() {
            page.spent += bits;
            page.idle += gap;
        }
        // Every survivor has less free space than the new limit. The
        // largest remaining slack suffices to check for dominance.
        if slack > pages.last().map_or(0, Page::last_slack) {
            let full = pages.iter().map(|p| p.entries.len()).sum::<usize>() == MAX_LIMITS;
            *incomplete |= full;
            let next = Limit { free, slack };
            if let Some(tail) = pages.last_mut()
                && (full || tail.entries.len() < PAGE_LIMITS)
            {
                // On exhaustion retain the earliest limits and the newest.
                let keep = tail.entries.len() - usize::from(full);
                let prior = tail.entries[..keep].iter().map(|&p| tail.remaining(p));
                *tail = Page::new(prior, next);
            } else {
                pages.reserve_exact(1);
                pages.push(Page::new([], next));
            }
        }
        Ok(())
    }
}

// Hold counters only. The HSS never retains access units or parameter sets.
#[derive(Clone, Debug)]
pub(super) struct Schedule {
    arrival: Arrival,
    // The caller observes ticks relative to AU 0's *actual* removal.
    pub(super) first_late: u64,
}

impl Schedule {
    pub(super) fn start<T>(
        mut arrival: Arrival,
        units: &[(VvcNalUnit, T)],
        crossing: &mut Option<usize>,
    ) -> VvcCodecResult<Self> {
        let first_late = arrival.receive(0, units, crossing)?;
        Ok(Self {
            arrival,
            first_late,
        })
    }

    pub(super) fn occupancy_complete(&self) -> bool {
        self.arrival.occupancy_complete()
    }

    pub(super) fn advance<T>(
        &mut self,
        current: Arrival,
        units: &[(VvcNalUnit, T)],
        crossing: &mut Option<usize>,
        nominal: u64,
        delta: u64,
    ) -> VvcCodecResult<u64> {
        if !self.arrival.same_schedule(&current) {
            return Err(VvcCodecError::unsupported(
                "changed low-delay VVC HRD schedule",
            ));
        }
        let late = self.arrival.receive(delta, units, crossing)?;
        // (1608) does not feed back into the next nominal time.
        self.relative(nominal, late)
    }

    pub(super) fn nominal_gap(&self, nominal: u64, previous: u64) -> u64 {
        nominal
            .saturating_sub(self.first_late)
            .saturating_sub(previous)
    }

    fn relative(&self, nominal: u64, late: u64) -> VvcCodecResult<u64> {
        (u128::from(nominal) + u128::from(late))
            .checked_sub(u128::from(self.first_late))
            .ok_or_else(|| VvcCodecError::picture("VVC removal precedes initial removal"))?
            .try_into()
            .map_err(|_| clock_overflow())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    Nals,
    ByteStream,
}

/// §C.1: test the two conformance points in parallel when both are
/// signalled. A missing original byte count cannot invalidate the VCL
/// proof and cannot be replaced by a re-encoding.
#[derive(Clone, Debug)]
pub(super) struct Ordinary {
    vcl: Option<Arrival>,
    nal: Option<(Format, Arrival)>,
    complete: bool,
}

// One nominal removal interval shared by the two conformance points.
// Only an unbroken prefix proves occupancy at every previous removal.
struct Interval<'a> {
    general: &'a VvcGeneralTimingHrd,
    start: bool,
    delta: Option<u64>,
    complete: bool,
}

impl Interval<'_> {
    fn check(
        &mut self,
        prior: Option<&Arrival>,
        initial: Option<Initial>,
        table: &[VvcCpbSchedule],
        bytes: u64,
        at: impl FnOnce(u64),
    ) -> VvcCodecResult<Option<Arrival>> {
        let (Some(initial), [cpb]) = (initial, table) else {
            return Ok(None);
        };
        let Some((rate, capacity)) = cpb.au_limits(self.general) else {
            return Ok(None);
        };
        let next = Arrival::bounded(initial, self.general, rate, capacity, cpb.cbr_flag);
        let (mut state, elapsed, removal) = match (prior, self.delta) {
            (Some(prior), Some(delta)) if prior.same_schedule(&next) => {
                let mut state = prior.clone();
                let removal = if self.start {
                    state.subsequent(
                        &next,
                        initial,
                        delta,
                        i128::from(rate) * i128::from(self.general.time_scale),
                    )?
                } else {
                    Removal::Nominal
                };
                (state, delta, removal)
            }
            _ if self.start => {
                // A BP can establish a new schedule, but it cannot restore
                // evidence for arrivals before it.
                self.complete &= self.delta.is_none();
                (next, 0, Removal::Nominal)
            }
            _ => return Ok(None),
        };
        state.advance_tracked(elapsed, bytes, removal, at)?;
        Ok(Some(state))
    }
}

impl Ordinary {
    pub(super) fn receive<T>(
        unit: &VvcAccessUnit<T>,
        period: &Period,
        start: bool,
        old: Option<&Self>,
        delta: Option<u64>,
        crossing: &mut Option<usize>,
    ) -> VvcCodecResult<Option<Self>> {
        let sps = unit.config().sequence();
        let Some(initials) = period.initial else {
            return Ok(None);
        };
        let Some(hrd) = &sps.timing_hrd else {
            return Ok(None);
        };
        let general = &hrd.general;
        if sps.prefix.sps_max_sublayers_minus1 != 0
            || !period.covers(0)
            || general.tick_divisor_minus2.is_some()
            || general.num_units_in_tick == 0
            || general.time_scale == 0
            || (!start && old.is_none())
        {
            return Ok(None);
        }
        let Some(row) = hrd.sublayers.first() else {
            return Ok(None);
        };
        let mut interval = Interval {
            general,
            start,
            delta,
            complete: match old {
                None => delta.is_none(),
                Some(s) => {
                    s.complete
                        && s.vcl.is_some() == general.general_vcl_hrd_params_present_flag
                        && s.nal.is_some() == general.general_nal_hrd_params_present_flag
                }
            },
        };

        let mut first = None;
        let vcl = if general.general_vcl_hrd_params_present_flag {
            interval.check(
                old.and_then(|s| s.vcl.as_ref()),
                initials.vcl,
                &row.vcl_schedules,
                type_i_len(unit.units())?,
                |limit| first = AuByteLimit::type_i(limit).excess(unit.units()),
            )
        } else {
            Ok(None)
        };
        let mut second = None;
        let nal = if general.general_nal_hrd_params_present_flag
            && let Some(size) = unit.type_ii_bytes()
        {
            let (format, bytes) = match size {
                VvcTypeIIBytes::NalUnitStream(bytes) => (Format::Nals, bytes),
                VvcTypeIIBytes::AnnexB(bytes) => (Format::ByteStream, bytes),
            };
            let prior = old
                .and_then(|s| s.nal.as_ref())
                .filter(|(f, _)| *f == format)
                .map(|(_, state)| state);
            interval
                .check(prior, initials.nal, &row.nal_schedules, bytes, |limit| {
                    second = unit.type_ii_excess(limit)
                })
                .map(|state| state.map(|s| (format, s)))
        } else {
            Ok(None)
        };
        // Report the first crossing in physical order even when both
        // conformance points fail on the same input.
        let (vcl, nal) = match (vcl, nal) {
            (Ok(vcl), Ok(nal)) => (vcl, nal),
            (Err(_), Err(e)) if matches!((first, second), (Some(a), Some(b)) if b < a) => {
                *crossing = second;
                return Err(e);
            }
            (Err(e), _) => {
                *crossing = first;
                return Err(e);
            }
            (_, Err(e)) => {
                *crossing = second;
                return Err(e);
            }
        };
        let complete = interval.complete
            && (!general.general_vcl_hrd_params_present_flag
                || vcl.as_ref().is_some_and(Arrival::occupancy_complete))
            && (!general.general_nal_hrd_params_present_flag
                || nal.as_ref().is_some_and(|(_, a)| a.occupancy_complete()));
        Ok(Some(Self { vcl, nal, complete }))
    }
}

#[derive(Clone, Debug)]
pub(super) enum State {
    LowDelay(Schedule),
    Ordinary(Ordinary),
}

impl State {
    pub(super) fn occupancy_complete(&self) -> bool {
        match self {
            Self::LowDelay(s) => s.occupancy_complete(),
            Self::Ordinary(s) => s.complete,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_h26x::{Sei, VvcSei};
    use wire_codec::ByteReader;

    impl Arrival {
        fn advance(&mut self, delta: u64, bytes: u64) -> VvcCodecResult<u64> {
            self.advance_tracked(delta, bytes, Removal::LowDelay, |_| {})
        }
    }

    fn schedule() -> (VvcGeneralTimingHrd, VvcHrdSublayer) {
        let general = VvcGeneralTimingHrd {
            num_units_in_tick: 45_000,
            time_scale: 27_000_000,
            general_nal_hrd_params_present_flag: false,
            general_vcl_hrd_params_present_flag: true,
            general_same_pic_timing_in_all_ols_flag: Some(true),
            tick_divisor_minus2: None,
            bit_rate_scale: Some(0),
            cpb_size_scale: Some(5),
            cpb_size_du_scale: None,
        };
        let row = VvcHrdSublayer {
            fixed_pic_rate_general_flag: false,
            fixed_pic_rate_within_cvs_flag: Some(false),
            elemental_duration_in_tc_minus1: None,
            low_delay_hrd_flag: Some(true),
            nal_schedules: vec![],
            vcl_schedules: vec![VvcCpbSchedule {
                bit_rate_value_minus1: 1999,
                cpb_size_value_minus1: 249,
                cpb_size_du_value_minus1: None,
                bit_rate_du_value_minus1: None,
                cbr_flag: false,
            }],
        };
        (general, row)
    }

    fn arrival(delay: u32, offset: u32, cbr: bool) -> Arrival {
        let (general, mut row) = schedule();
        row.vcl_schedules[0].cbr_flag = cbr;
        Arrival::new(Initial { delay, offset }, &general, &row).unwrap()
    }

    #[test]
    fn ordinary_underflow_does_not_need_a_representable_late_removal() {
        let (mut general, _) = schedule();
        general.num_units_in_tick = 1;
        general.time_scale = u32::MAX;
        let mut state = Arrival::bounded(
            Initial {
                delay: 90_000,
                offset: 0,
            },
            &general,
            64,
            1 << 44,
            true,
        );
        let mut limit = None;
        assert!(matches!(
            state.advance_tracked(0, 1 << 40, Removal::Nominal, |n| limit = Some(n)),
            Err(VvcCodecError::InvalidPicture {
                reason: "VVC coded picture buffer underflow"
            })
        ));
        assert_eq!(limit, Some(8));
    }

    #[test]
    fn subsequent_period_rounds_only_the_annex_c_delay_bounds() {
        // One byte at 128 kbit/s spans 5.625 BP units. Removing 80 bytes
        // leaves exactly 900 BP units until the next nominal removal;
        // removing 79 leaves 905.625. CBR checks both bounds, VBR the upper.
        for cbr in [false, true] {
            for (bytes, floor, ceil) in [(80, 900, 900), (79, 905, 906)] {
                let mut prior = arrival(900, 0, cbr);
                prior.advance(0, bytes).unwrap();
                for delay in floor - 1..=ceil + 1 {
                    let mut state = prior.clone();
                    let next = arrival(delay, 0, cbr);
                    let bp_tick = 128_000 * i128::from(next.scale);
                    let result = state.subsequent(&next, Initial { delay, offset: 0 }, 3, bp_tick);
                    assert_eq!(
                        result.is_ok(),
                        delay <= ceil && (!cbr || delay >= floor),
                        "cbr={cbr}, bytes={bytes}, delay={delay}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_new_vbr_period_uses_the_offset_only_after_its_first_au() {
        let mut prior = arrival(450, 0, false);
        prior.advance(0, 80).unwrap();
        let next = arrival(450, 225, false);
        let bp_tick = 128_000 * i128::from(next.scale);
        let mut state = prior.clone();
        let first = state
            .subsequent(
                &next,
                Initial {
                    delay: 450,
                    offset: 225,
                },
                6,
                bp_tick,
            )
            .unwrap();
        // (1602) 450/90000 permits exactly 80 bytes at the BP.
        assert!(
            state
                .advance_tracked(6, 81, first, |v| assert_eq!(v, 80))
                .is_err()
        );
        let first = prior
            .subsequent(
                &next,
                Initial {
                    delay: 450,
                    offset: 225,
                },
                6,
                bp_tick,
            )
            .unwrap();
        prior
            .advance_tracked(6, 80, first, |_| unreachable!())
            .unwrap();
        // (1601) 675/90000 permits 120 bytes on the next AU.
        assert!(
            prior
                .clone()
                .advance_tracked(6, 121, Removal::Nominal, |v| assert_eq!(v, 120))
                .is_err()
        );
        prior
            .advance_tracked(6, 120, Removal::Nominal, |_| unreachable!())
            .unwrap();
    }

    #[test]
    fn only_one_t0_vcl_schedule_can_supply_an_initial_pair() {
        // VTM 24 traced BP, 900/90000 s initial delay, no offset.
        let ebsp = [0, 8, 0x5e, 0x52, 0x80, 4, 0x0e, 0x10, 0, 1, 0x80];
        let messages = VvcSei::Prefix
            .read(
                &mut ByteReader::from_slice(&ebsp),
                Sei::<()>::F.payload_bytes,
            )
            .unwrap();
        let mut bp = messages
            .timing_groups()
            .next()
            .unwrap()
            .buffering_period
            .unwrap()
            .clone();
        let pair = Initials::from_bp(&bp).unwrap().vcl.unwrap();
        assert_eq!(
            pair,
            Initial {
                delay: 900,
                offset: 0
            }
        );
        bp.bp_max_sublayers_minus1 = 1;
        assert_eq!(Initials::from_bp(&bp), None);
        bp.bp_max_sublayers_minus1 = 0;
        bp.bp_use_alt_cpb_params_flag = Some(false);
        assert_eq!(Initials::from_bp(&bp), None);
        bp.bp_use_alt_cpb_params_flag = None;
        bp.sublayers[0][0].bp_nal_initial_cpb_removal_delay = Some(900);
        assert_eq!(Initials::from_bp(&bp), None);

        let (mut g, mut row) = schedule();
        g.tick_divisor_minus2 = Some(0);
        assert!(Arrival::new(pair, &g, &row).is_err());
        g.tick_divisor_minus2 = None;
        row.vcl_schedules.push(row.vcl_schedules[0].clone());
        assert!(Arrival::new(pair, &g, &row).is_err());
        row.vcl_schedules.pop();
        row.low_delay_hrd_flag = None;
        assert!(Arrival::new(pair, &g, &row).is_err());
    }

    #[test]
    fn a_late_au_does_not_move_the_nominal_clock() {
        // 128000 bit/s. One byte past 0.1 s defers AU 0 by a whole
        // ClockTick. The offset has no effect on the very first arrival.
        for (delay, bytes, late) in [(9000, 1600, 0), (9000, 1601, 1), (8999, 1600, 1)] {
            let mut hss = arrival(delay, 500, false);
            assert_eq!(hss.advance(0, bytes).unwrap(), late);
            assert_eq!(hss.advance(3, 37).unwrap(), 0);
        }
        // At AU 1 exactly 240 bytes have arrived by nominal removal.
        for (bytes, late) in [(134, 0), (135, 1)] {
            let mut hss = arrival(900, 0, false);
            assert_eq!(hss.advance(0, 106).unwrap(), 0);
            assert_eq!(hss.advance(3, bytes).unwrap(), late);
            assert_eq!(hss.advance(3, 23).unwrap(), 0);
        }
    }

    #[test]
    fn vbr_uses_the_later_start_cbr_stays_continuous() {
        // One byte spans 5.625 BP ticks, so offset 5 is insufficient.
        for (cbr, offset, late) in [(false, 5, 1), (false, 6, 0), (true, 0, 0)] {
            let mut hss = arrival(900, offset, cbr);
            assert_eq!(hss.advance(0, 106).unwrap(), 0);
            assert_eq!(hss.advance(8, 161).unwrap(), late);
        }
    }

    #[test]
    fn rounding_stays_local_to_removal_and_survives_long_gaps() {
        for cbr in [false, true] {
            let mut hss = arrival(900, 0, cbr);
            assert_eq!(hss.advance(0, 160).unwrap(), 0);
            for _ in 0..1000 {
                for (bytes, late) in [(81, 1), (81, 1), (78, 0)] {
                    assert_eq!(hss.advance(3, bytes).unwrap(), late);
                }
            }
            assert_eq!(hss.advance(u64::MAX, 161).unwrap(), u64::from(!cbr));
        }
    }

    #[test]
    fn oversized_units_and_unrepresentable_delays_do_not_advance_the_hss() {
        let (mut g, mut row) = schedule();
        g.num_units_in_tick = 1;
        g.time_scale = u32::MAX;
        g.cpb_size_scale = Some(15);
        row.vcl_schedules[0].bit_rate_value_minus1 = 0;
        row.vcl_schedules[0].cpb_size_value_minus1 = u32::MAX - 1;
        let mut hss = Arrival::new(
            Initial {
                delay: 1,
                offset: u32::MAX,
            },
            &g,
            &row,
        )
        .unwrap();
        assert!(matches!(
            hss.advance(0, u64::MAX),
            Err(VvcCodecError::InvalidPicture { .. })
        ));
        assert!(matches!(
            hss.advance(0, 1 << 40),
            Err(VvcCodecError::Unsupported { .. })
        ));
        let expected = (u64::from(u32::MAX) * (90_000 - 8)).div_ceil(8 * 90_000);
        assert_eq!(hss.advance(0, 1).unwrap(), expected);
    }

    fn small_cpb(delay: u32, offset: u32, bytes: u32, cbr: bool) -> Arrival {
        let (general, mut row) = schedule();
        let cpb = &mut row.vcl_schedules[0];
        cpb.cpb_size_value_minus1 = bytes / 64 - 1;
        cpb.cbr_flag = cbr;
        Arrival::new(Initial { delay, offset }, &general, &row).unwrap()
    }

    fn pages(hss: &Arrival) -> &[Page] {
        let Supply::Variable { limits, .. } = &hss.supply else {
            panic!()
        };
        limits.as_deref().map(Vec::as_slice).unwrap_or_default()
    }

    fn depth(hss: &Arrival) -> usize {
        pages(hss).iter().map(|p| p.entries.len()).sum()
    }

    #[test]
    fn cbr_requires_an_actual_crossing_and_vbr_idle_time_can_prevent_it() {
        // VTM 24 Type I counts. The continuous prefix leaves 256 bytes
        // before AU 2 removal iff the entire input contains 399 bytes.
        for cbr in [true, false] {
            let mut hss = small_cpb(1440, 0, 256, cbr);
            for (i, size) in [106, 37, 23, 25, 21, 57].into_iter().enumerate() {
                assert_eq!(hss.advance(if i == 0 { 0 } else { 3 }, size).unwrap(), 0);
            }
            assert_eq!(hss.advance(3, 131).is_err(), cbr);
            assert!(hss.occupancy_complete());
            if cbr {
                // A failed AU must not spend the remaining 130 bytes.
                assert_eq!(hss.advance(3, 130).unwrap(), 0);
                assert!(hss.advance(3, 1).is_err());
            } else {
                assert!(pages(&hss).is_empty());
            }
        }
    }

    #[test]
    fn fractional_arrival_before_a_late_removal_counts() {
        // AU 1 leaves 16 bytes free. Offset 95 fills exactly by its
        // delayed removal, offset 96 adds 128000 / 90000 bits.
        for offset in [95, 96] {
            let mut hss = small_cpb(895, offset, 256, false);
            assert_eq!(hss.advance(0, 106).unwrap(), 0);
            assert_eq!(hss.advance(3, 240).unwrap(), 5);
            assert_eq!(hss.advance(11, 23).is_err(), offset == 96);
            if offset == 96 {
                assert_eq!(hss.advance(12, 23).unwrap(), 0);
            }
        }
    }

    #[test]
    fn the_middle_vbr_limit_can_survive_an_idle_gap() {
        // Same 346 bytes and arrival time through AU 4. Swapping two sizes
        // changes the bits that have already been removed at the AU 3 limit.
        for (first, second) in [(60, 75), (75, 60)] {
            let mut hss = small_cpb(1440, 180, 256, false);
            hss.advance(0, 106).unwrap();
            for size in [37, first, second, 68] {
                hss.advance(3, size).unwrap();
            }
            assert_eq!(depth(&hss), 3);
            let mut early = hss.clone();
            assert!(early.advance(2, 57).is_err()); // AU 2 is decisive.
            hss.advance(3, 80).unwrap();
            assert_eq!(hss.advance(3, 39).is_err(), first == 60);
            assert!(hss.occupancy_complete());
        }
    }

    #[test]
    fn every_one_of_nine_vbr_limits_can_be_decisive() {
        // Type I sizes from VTM 24, T0, 64x64, 128 kbit/s. The same ten
        // 70-byte AU prefix leaves 10 more byte-times of slack per limit.
        let mut prefix = small_cpb(5760, 900, 1024, false);
        prefix.advance(0, 70).unwrap();
        for i in 1..10 {
            assert_eq!(prefix.advance(3, 70).unwrap(), 0);
            assert_eq!(depth(&prefix), i);
            assert!(prefix.occupancy_complete());
        }
        // (penultimate AU bytes, last nominal delta, exact fill bytes).
        // In order, each gap selects a different removal from AU 1 to 9.
        for (middle, delta, fill) in [
            (41, 4, 353),
            (31, 4, 433),
            (48, 5, 486),
            (38, 5, 566),
            (55, 6, 619),
            (45, 6, 699),
            (35, 6, 779),
            (51, 7, 833),
            (41, 7, 913),
        ] {
            let mut hss = prefix.clone();
            assert_eq!(hss.advance(3, middle).unwrap(), 0);
            assert!(hss.advance(delta, fill + 1).is_err(), "middle={middle}");
            assert_eq!(hss.advance(delta, fill).unwrap(), 0);
            assert!(hss.occupancy_complete());
        }
        // A single 73 1/3 byte-time gap selects AU 8 as well.
        assert!(prefix.advance(8, 885).is_err());
        assert_eq!(prefix.advance(8, 884).unwrap(), 0);
    }

    #[test]
    fn exhaustion_is_sticky_and_does_not_disable_proven_overflow() {
        // As in the nine-limit example, ten more byte-times per AU. Grow
        // the CPB and the BP offset so the entire prefix is continuous.
        let n = MAX_LIMITS as u32;
        let capacity = 128 * n;
        let mut hss = small_cpb(720 * n, 450 * n, capacity, false);
        hss.advance(0, 70).unwrap();
        for _ in 0..MAX_LIMITS {
            hss.advance(3, 70).unwrap();
        }
        assert_eq!(depth(&hss), MAX_LIMITS);
        assert!(hss.occupancy_complete());
        let mut snapshot = hss.clone();
        let room = u64::from(capacity - 70 * n);
        assert!(snapshot.advance(3, room + 1).is_err());
        assert!(snapshot.occupancy_complete());

        hss.advance(3, 70).unwrap();
        assert_eq!(depth(&hss), MAX_LIMITS);
        assert!(!hss.occupancy_complete());
        assert!(Arc::ptr_eq(
            &pages(&snapshot)[0].entries,
            &pages(&hss)[0].entries
        ));
        let delta = u64::from(3 * n + 2);
        assert_eq!(
            snapshot.advance(delta, u64::from(capacity - 140)).unwrap(),
            0
        );
        assert!(snapshot.occupancy_complete());

        // The gap is 10*n - 6 2/3 byte-times, leaving just the evicted
        // limit and the newest one. The latter still proves a crossing.
        let mut proof = hss.clone();
        assert_eq!(hss.advance(delta, u64::from(capacity - 139)).unwrap(), 0);
        assert!(!hss.occupancy_complete());
        assert!(proof.advance(delta, u64::from(capacity - 69)).is_err());
        assert_eq!(proof.advance(delta, u64::from(capacity - 70)).unwrap(), 0);
        assert!(!proof.occupancy_complete());
        hss.advance(u64::MAX, 70).unwrap();
        assert_eq!(depth(&hss), 1);
        assert!(!hss.occupancy_complete());
    }
}
