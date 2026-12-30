//! H.266 §§C.2.3, C.3.3 and D.4.2. A clock for a continuous sequence of
//! whole AUs, measured from the first removal. No transport or wall clock.
#[cfg(test)]
mod conformance;
mod hss;

use super::VvcHrdSublayer;
use crate::{
    VvcAccessUnit, VvcAssemblyPosition, VvcCodecError, VvcCodecResult, VvcConfig, VvcLayerId,
    VvcNalUnit,
    access::constraints::level::{AuByteLimit, InitialDelay, RemovalRate, nal_bytes},
    params::MAX_TEMPORAL_ID,
};
use codec_h26x::{VvcPtSublayer, VvcSeiIssue, VvcSeiTimingGroup};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Period {
    initial: Option<hss::Initials>,
    width: u8,
    increment_minus1: u32,
    highest: u8,
    selected: u8,
    concatenation: bool,
    alternative: bool,
    // (1634) infers zero at the highest sublayer and for an absent offset.
    offset: u64,
    deltas: Option<Arc<[u32]>>,
}

impl Period {
    fn covers(&self, htid: u8) -> bool {
        self.selected == htid && htid <= self.highest
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Delays {
    source: (usize, u32),
    nal_hrd: bool,
    removal_minus1: u32,
    output: u32,
    // PT syntax begins at the SEI NAL's TemporalId. Retain only the rows
    // from Htid up to but excluding bp_max_sublayers_minus1, in that order.
    lower: Box<[Option<VvcPtSublayer>]>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
enum Binding<T, E> {
    #[default]
    Absent,
    Unresolved(E),
    Bound(T),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimingIssue {
    UnknownLayout,
    Missing,
}

const MISSING_PT: &str = "missing PT in an active buffering period";

// Retain only the chosen OLS's complete-picture evidence, never a subpicture
// layout or an unparsed payload. A present PT without a BP is not an absent PT.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(in crate::access) struct Signal {
    bp: Binding<Period, Option<(usize, u32, VvcSeiIssue)>>,
    pt: Binding<Delays, TimingIssue>,
    rate: Option<RemovalRate>,
}

impl Signal {
    // Keep the selected level, including the distinction between a
    // signalled OPI and an external Htid. Return a rate for AU 0 only
    // when this AU actually carries an applicable whole-picture BP.
    pub(in crate::access) fn bind_level<T>(
        &mut self,
        config: &VvcConfig,
        htid: u8,
        external_htid: bool,
        units: &[(VvcNalUnit, T)],
        crossing: &mut Option<usize>,
    ) -> VvcCodecResult<Option<(RemovalRate, InitialDelay)>> {
        let bp = match &self.bp {
            Binding::Bound(period) if period.covers(htid) => Some(period),
            _ => None,
        };
        if bp.is_some() || matches!(self.pt, Binding::Bound(_)) {
            self.rate = RemovalRate::bind(config, htid, external_htid);
        }
        let (Some(period), Some(rate)) = (bp, self.rate) else {
            return Ok(None);
        };
        let sps = config.sequence();
        let hrd = sps.timing_hrd.as_ref().expect("bound HRD rate");
        let row =
            VvcHrdSublayer::for_tid(&hrd.sublayers, sps.prefix.sps_max_sublayers_minus1, htid)
                .expect("bound HRD sublayer");
        let delay = if row.low_delay_hrd_flag == Some(true) {
            // This independent AU-0 test does not mutate a running clock.
            let mut arrival = match period.arrival(config) {
                Ok(arrival) => arrival,
                Err(VvcCodecError::Unsupported { .. }) => return Ok(None),
                Err(error) => return Err(error),
            };
            InitialDelay::new(
                arrival.receive(0, units, crossing)?,
                hrd.general.num_units_in_tick,
                hrd.general.time_scale,
            )
        } else {
            InitialDelay::ZERO
        };
        Ok(Some((rate, delay)))
    }

    pub(in crate::access) fn require_pt(&mut self) {
        if matches!(self.pt, Binding::Absent) {
            self.pt = Binding::Unresolved(TimingIssue::Missing);
        }
    }

    pub(in crate::access) fn note(
        &mut self,
        nal: usize,
        group: &VvcSeiTimingGroup<'_>,
        selected: u8,
    ) {
        let timing = group.timing;
        if timing.has_buffering_period() {
            let issue = group
                .buffering_period_issue
                .map(|(at, problem)| (nal, at, problem));
            self.bp = group
                .buffering_period
                .map_or(Binding::Unresolved(issue), |bp| {
                    let table = &bp.bp_cpb_removal_delay_delta_val;
                    Binding::Bound(Period {
                        initial: hss::Initials::from_bp(bp),
                        width: bp.bp_cpb_removal_delay_length_minus1 + 1,
                        increment_minus1: bp.bp_cpb_removal_delay_delta_minus1,
                        highest: bp.bp_max_sublayers_minus1,
                        selected,
                        concatenation: bp.bp_concatenation_flag,
                        alternative: bp.bp_use_alt_cpb_params_flag == Some(true),
                        offset: bp
                            .bp_dpb_output_tid_offset
                            .get(usize::from(selected))
                            .copied()
                            .unwrap_or(0),
                        deltas: (selected < bp.bp_max_sublayers_minus1 && !table.is_empty())
                            .then(|| Arc::from(table.as_slice())),
                    })
                });
        }
        if timing.has_picture_timing() && matches!(self.pt, Binding::Absent) {
            self.pt = Binding::Unresolved(TimingIssue::UnknownLayout);
        }
    }

    pub(in crate::access) fn bind(
        &mut self,
        source: (usize, u32),
        nal_hrd: bool,
        removal_minus1: u32,
        output: u32,
        lower: &[Option<VvcPtSublayer>],
    ) {
        // Repeated copies are already checked for byte equality.
        if matches!(self.pt, Binding::Bound(_)) {
            return;
        }
        self.pt = Binding::Bound(Delays {
            source,
            nal_hrd,
            removal_minus1,
            output,
            lower: lower.into(),
        });
    }

    pub(in crate::access) fn retained_heap_bytes(&self) -> usize {
        let table = match &self.bp {
            Binding::Bound(period) => period.deltas.as_deref().map_or(0, std::mem::size_of_val),
            _ => 0,
        };
        table
            + match &self.pt {
                Binding::Bound(pt) => std::mem::size_of_val(&*pt.lower),
                _ => 0,
            }
    }
}

impl<T> VvcAccessUnit<T> {
    /// Invalid whole-AU BP for the selected OLS. The location is the
    /// retained NAL index and the payload byte within its RBSP.
    pub fn buffering_period_issue(&self) -> Option<(usize, u32, VvcSeiIssue)> {
        match self.hrd_signal().0.bp {
            Binding::Unresolved(issue) => issue,
            _ => None,
        }
    }

    pub(crate) fn missing_picture_timing(&self) -> Option<&'static str> {
        matches!(
            self.hrd_signal().0.pt,
            Binding::Unresolved(TimingIssue::Missing)
        )
        .then_some(MISSING_PT)
    }

    /// First applicable whole-OLS picture timing payload, as a retained
    /// NAL index and byte offset in its unescaped RBSP.
    pub fn picture_timing_source(&self) -> Option<(usize, u32)> {
        match &self.hrd_signal().0.pt {
            Binding::Bound(delays) => Some(delays.source),
            _ => None,
        }
    }

    /// Whole-AU PT resolved against an in-band NAL BP for the selected
    /// operating point. Under H.266 §§D.3.2–3, IRAP and GDR must carry
    /// their own BP. This checks message presence, not buffer occupancy.
    pub fn has_nal_hrd_timing(&self) -> bool {
        let (signal, _) = self.hrd_signal();
        matches!(&signal.pt, Binding::Bound(delays) if delays.nal_hrd)
            && (self.random_access() == crate::VvcRandomAccess::None
                || matches!(signal.bp, Binding::Bound(_)))
    }
}

/// CPB removal and display times in units of one HRD ClockTick.
/// Relative to the first removal on the selected timeline. Initial BP
/// filling occurs before removal and is not a composition offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcHrdTime {
    pub num_units_in_tick: u32,
    pub time_scale: u32,
    pub removal: u64,
    pub output: u64,
}

impl VvcHrdTime {
    pub(crate) fn output_issue(self) -> Option<&'static str> {
        (self.output < self.removal).then_some("VVC output precedes CPB removal")
    }
}

#[derive(Clone, Copy, Debug)]
struct Counter {
    msb: u64,
    minus1: u32,
    reset: bool,
}

impl Counter {
    // (1632) compares the new delay with the previous *minus-one*
    // syntax value. Only the preceding non-discardable AU is the predictor.
    fn next(self, minus1: u32, width: u8, reset: bool) -> VvcCodecResult<(Self, u64)> {
        let low = u64::from(minus1) + 1;
        let msb = if self.reset {
            0
        } else if low < u64::from(self.minus1) {
            self.msb + (1u64 << width)
        } else {
            self.msb
        };
        let value = msb + low;
        if value > 1u64 << 32 {
            return Err(VvcCodecError::picture("CPB removal delay exceeds 2^32"));
        }
        Ok((Self { msb, minus1, reset }, value))
    }
}

const SUBLAYERS: usize = MAX_TEMPORAL_ID as usize + 1;

#[derive(Clone, Copy, Debug)]
struct Predictors([Option<Counter>; SUBLAYERS]);

impl Predictors {
    // Immediately after a BP, (1632) resets the MSB without looking at the
    // previous syntax. This also covers an absent lower row on the first AU.
    const RESET: Self = Self(
        [Some(Counter {
            msb: 0,
            minus1: 0,
            reset: true,
        }); SUBLAYERS],
    );

    fn advance(
        self,
        period: &Period,
        pt: &Delays,
        reset: bool,
    ) -> VvcCodecResult<(Self, u64, u64)> {
        let top = usize::from(period.highest);
        let first = usize::from(period.selected);
        if pt.lower.len() != top - first {
            return Err(VvcCodecError::picture("inconsistent PT sublayer count"));
        }
        // D.3.2 constrains the low delay at the start of a later
        // non-concatenated BP, before (1632) extends it. Use the last
        // eligible AU, not the preceding coded picture. A delta-coded
        // sublayer below has the same effective low value as in (1632).
        let advance = |prev: Counter, minus1: u32| {
            if reset {
                let prior = if prev.reset {
                    0
                } else {
                    u64::from(prev.minus1) + 1
                };
                if prior + u64::from(period.increment_minus1) != u64::from(minus1) {
                    return Err(VvcCodecError::picture(
                        "BP increment disagrees with PT removal delay",
                    ));
                }
            }
            prev.next(minus1, period.width, reset)
        };
        let mut next = Self([None; SUBLAYERS]);
        let (counter, highest) = advance(
            self.0[top].ok_or_else(missing_predictor)?,
            pt.removal_minus1,
        )?;
        next.0[top] = Some(counter);
        let mut value = Some(highest);
        for (i, entry) in pt.lower.iter().enumerate().rev() {
            let Some(row) = entry else {
                // (1633) inherits the next higher value for this AU only.
                // It does not declare a new minus-one syntax element.
                continue;
            };
            let index = first + i;
            let minus1 = match row.pt_cpb_removal_delay_minus1 {
                Some(direct) => direct,
                None => {
                    let slot = row.pt_cpb_removal_delay_delta_idx.unwrap_or(0);
                    let delta = period
                        .deltas
                        .as_deref()
                        .and_then(|t| t.get(usize::from(slot)))
                        .ok_or_else(|| {
                            VvcCodecError::picture("PT delta has no matching BP entry")
                        })?;
                    pt.removal_minus1
                        .checked_add(*delta)
                        .ok_or_else(|| VvcCodecError::picture("CPB removal delay exceeds 2^32"))?
                }
            };
            value = self.0[index]
                .map(|prev| {
                    let (counter, delay) = advance(prev, minus1)?;
                    next.0[index] = Some(counter);
                    Ok::<_, VvcCodecError>(delay)
                })
                .transpose()?;
        }
        Ok((
            if reset { Self::RESET } else { next },
            value.ok_or_else(missing_predictor)?,
            highest,
        ))
    }
}

fn missing_predictor() -> VvcCodecError {
    VvcCodecError::unsupported("missing VVC CPB delay predictor for temporal sublayer")
}

// Only adjacent AUs on one clock can certify an output interval. Keep
// the actual first position, not a POC or a BP identifier that can recur.
#[derive(Clone, Debug)]
pub(crate) struct OutputTime {
    pub(crate) origin: VvcAssemblyPosition,
    pub(crate) witnessed: bool,
    pub(crate) nal: usize,
    pub(crate) stamp: VvcHrdTime,
    rate: Option<RemovalRate>,
}

impl OutputTime {
    pub(crate) fn issue_after(&self, previous: &Self) -> Option<&'static str> {
        if !self.origin.same_as(&previous.origin) {
            return None;
        }
        // §C.3.3 (1611), §C.4 item 11. Hidden and discarded pictures
        // never enter the ordered output history.
        let Some(ticks) = self.stamp.output.checked_sub(previous.stamp.output) else {
            return Some("VVC DPB output time moves backwards");
        };
        previous.rate?.output_issue(
            self.rate?,
            ticks,
            self.stamp.num_units_in_tick,
            self.stamp.time_scale,
        )
    }
}

#[derive(Clone, Debug)]
struct Active {
    origin: VvcAssemblyPosition,
    previous: VvcAssemblyPosition,
    layer: VvcLayerId,
    ols: u16,
    witnessed: bool,
    rate: Option<RemovalRate>,
    time: VvcHrdTime,
    nominal: u64,
    supply: Option<Box<hss::State>>,
    period: Period,
    base: u64,
    predictor: Predictors,
}

impl Active {
    fn low_delay(&self) -> Option<&hss::Schedule> {
        match self.supply.as_deref()? {
            hss::State::LowDelay(s) => Some(s),
            hss::State::Ordinary(_) => None,
        }
    }

    fn ordinary(&self) -> Option<&hss::Ordinary> {
        match self.supply.as_deref()? {
            hss::State::Ordinary(s) => Some(s),
            hss::State::LowDelay(_) => None,
        }
    }
}

/// Derives the AU-level timestamps of an independent layer in delivery order.
/// Checks §A.4.2 a/d/h/j on adjacent removals with known finite levels,
/// starting at the first interval that witnesses the selected Htid.
/// A new assembler may join with an applicable whole-AU BP, without
/// certifying the interval across the join. Use a fresh clock at a timeline
/// discontinuity. Unbound messages and schedules requiring external
/// arrival times fail without advancing.
/// Normal-delay T0 checks both signalled CPBs when their input sizes are
/// known, including original framing for a Type II Annex B byte stream.
/// Low delay requires one uninterrupted T0 VCL schedule. Its input is
/// modelled by the HSS, independent of actual transport arrival times.
#[derive(Clone, Default, Debug)]
pub struct VvcHrdClock(Option<Active>);

impl VvcHrdClock {
    /// True when the Annex C CPB overflow check covers the whole observed
    /// prefix. A VBR proof that exhausts the retained limit budget still
    /// detects proven overflows and preserves the exact removal timeline.
    pub fn cpb_occupancy_complete(&self) -> bool {
        self.0
            .as_ref()
            .and_then(|a| a.supply.as_deref())
            .is_some_and(|s| s.occupancy_complete())
    }

    /// Most recently committed times relative to the first *nominal*
    /// removal. On a low-delay schedule, keep the signalled output delay
    /// but omit (1608)'s late-arrival adjustment on both timestamps.
    /// H.222.0 §2.4.3.7 uses this pair for PES. The decoding process
    /// uses the actual times returned by [Self::observe] (§2.23.1 note 4).
    pub fn nominal_time(&self) -> Option<VvcHrdTime> {
        let a = self.0.as_ref()?;
        let mut time = a.time;
        if a.low_delay().is_some() {
            let delay = time.output - time.removal;
            time.removal = a.nominal;
            time.output = a.nominal + delay;
        }
        Some(time)
    }

    /// Offset of the first actual removal from the first nominal removal,
    /// in ClockTicks. Zero without a bound low-delay schedule.
    pub fn initial_lateness(&self) -> u64 {
        self.0
            .as_ref()
            .and_then(|a| a.low_delay())
            .map_or(0, |s| s.first_late)
    }

    // Output ordering can continue without a usable HRD clock. Never
    // bridge a gap using a prior counter or synthesize a time from POC.
    pub(crate) fn output_time<T>(
        &mut self,
        unit: &VvcAccessUnit<T>,
        nal: usize,
    ) -> Result<Option<OutputTime>, (VvcCodecError, Option<usize>)> {
        let mut crossing = None;
        let mut read = |this: &Self| this.candidate(unit, &mut crossing);
        let mut result = read(self);
        if matches!(result, Err(VvcCodecError::Unsupported { .. }))
            && let Some(previous) = self.0.take()
            && previous.low_delay().is_none()
        {
            // A new BP may independently establish a supported schedule.
            result = read(self);
        }
        match result {
            Ok(Some(active)) => {
                let stamp = OutputTime {
                    origin: active.origin.clone(),
                    witnessed: active.witnessed,
                    nal,
                    stamp: active.time,
                    rate: active.rate,
                };
                self.0 = Some(active);
                Ok(Some(stamp))
            }
            Ok(None) | Err(VvcCodecError::Unsupported { .. }) => Ok(None),
            Err(error) => Err((error, crossing)),
        }
    }

    /// Returns `None` when the input has no applicable BP or PT. The caller
    /// may then supply its own clock. Do not skip AUs between calls.
    pub fn observe<T>(&mut self, unit: &VvcAccessUnit<T>) -> VvcCodecResult<Option<VvcHrdTime>> {
        self.observe_tracked(unit, |_| {})
    }

    /// As [Self::observe], reporting the first NAL that crosses the
    /// interval or CPB byte limit. A rejected AU does not advance the clock.
    pub fn observe_tracked<T>(
        &mut self,
        unit: &VvcAccessUnit<T>,
        at: impl FnOnce(&T),
    ) -> VvcCodecResult<Option<VvcHrdTime>> {
        let mut crossing = None;
        let Some(next) = self.candidate(unit, &mut crossing).inspect_err(|_| {
            if let Some(index) = crossing {
                at(&unit.units()[index].1);
            }
        })?
        else {
            return Ok(None);
        };
        let time = next.time;
        if let Some(reason) = time.output_issue() {
            return Err(VvcCodecError::picture(reason));
        }
        self.0 = Some(next);
        Ok(Some(time))
    }

    fn candidate<T>(
        &self,
        unit: &VvcAccessUnit<T>,
        crossing: &mut Option<usize>,
    ) -> VvcCodecResult<Option<Active>> {
        let (signal, reference) = unit.hrd_signal();
        let active = self.0.as_ref();
        let period = match &signal.bp {
            Binding::Absent => active.map(|a| &a.period),
            Binding::Bound(bp) => Some(bp),
            Binding::Unresolved(_) => {
                return Err(VvcCodecError::unsupported(
                    "unresolved VVC buffering period",
                ));
            }
        };
        let pt = match &signal.pt {
            Binding::Absent if period.is_none() => return Ok(None),
            Binding::Absent | Binding::Unresolved(TimingIssue::Missing) => {
                return Err(VvcCodecError::picture(MISSING_PT));
            }
            Binding::Unresolved(TimingIssue::UnknownLayout) => {
                return Err(VvcCodecError::unsupported("PT without an applicable BP"));
            }
            Binding::Bound(pt) => pt,
        };
        let period =
            period.ok_or_else(|| VvcCodecError::unsupported("VVC clock requires initial BP"))?;
        let start = matches!(signal.bp, Binding::Bound(_));
        let htid = unit.operating_point().highest_tid();
        let sps = unit.config().sequence();
        let hrd = sps
            .timing_hrd
            .as_ref()
            .ok_or_else(|| VvcCodecError::unsupported("no SPS clock for VVC picture timing"))?;
        let row =
            VvcHrdSublayer::for_tid(&hrd.sublayers, sps.prefix.sps_max_sublayers_minus1, htid)
                .ok_or_else(|| VvcCodecError::picture("missing VVC HRD sublayer"))?;
        // (1605), (1608), (1610). AU-level operation is possible even
        // when DU information is present. Never substitute DU sub-ticks.
        if !unit.config().is_independent_layer()
            || !period.covers(htid)
            || period.alternative
            || (active.is_some() && start && period.concatenation)
        {
            return Err(VvcCodecError::unsupported(
                "unsupported VVC AU timing operation",
            ));
        }
        let num_units_in_tick = hrd.general.num_units_in_tick;
        let time_scale = hrd.general.time_scale;
        let (nominal, top_removal, base, predictor) = if let Some(active) = active {
            // (1632) predicts each sublayer independently. A new BP can
            // change the selected Htid without breaking assembly order.
            // A new BP supplies this AU's timing layout even if the
            // picture still needs an earlier decoder reference. On a
            // continuous timeline the preceding predictor still
            // governs this interval, including D.3.2 at the join.
            if !(start || unit.follows(&active.previous))
                || period.highest != active.period.highest
                || htid != active.period.selected
                || time_scale != active.time.time_scale
                || num_units_in_tick != active.time.num_units_in_tick
            {
                return Err(VvcCodecError::unsupported("discontinuous VVC HRD clock"));
            }
            let (counter, delay, highest) = active.predictor.advance(period, pt, start)?;
            let removal = active.base.checked_add(delay).ok_or_else(clock_overflow)?;
            if removal <= active.nominal {
                return Err(VvcCodecError::picture(
                    "VVC nominal removal time does not advance",
                ));
            }
            (
                removal,
                active
                    .base
                    .checked_add(highest)
                    .ok_or_else(clock_overflow)?,
                if start { removal } else { active.base },
                if reference { counter } else { active.predictor },
            )
        } else {
            if !reference {
                return Err(VvcCodecError::unsupported(
                    "VVC HRD requires a non-discardable start",
                ));
            }
            (0, 0, 0, Predictors::RESET)
        };
        let ols = unit.operating_point().ols_index();
        let layer = unit.layer_id();
        let adjacent =
            active.filter(|a| unit.follows(&a.previous) && a.ols == ols && a.layer == layer);
        let (removal, output_base, low_delay) = if row.low_delay_hrd_flag == Some(true) {
            let arrival = period.arrival(unit.config())?;
            if let Some(a) = active {
                let Some(mut schedule) = a
                    .low_delay()
                    .cloned()
                    .filter(|_| !start && adjacent.is_some())
                else {
                    return Err(VvcCodecError::unsupported(
                        "discontinuous low-delay VVC HRD schedule",
                    ));
                };
                let actual = schedule.advance(
                    arrival,
                    unit.units(),
                    crossing,
                    nominal,
                    nominal - a.nominal,
                )?;
                if actual <= a.time.removal {
                    return Err(VvcCodecError::picture(
                        "VVC CPB removal time does not advance",
                    ));
                }
                (actual, actual, Some(schedule))
            } else {
                (
                    0,
                    0,
                    Some(hss::Schedule::start(arrival, unit.units(), crossing)?),
                )
            }
        } else {
            if active.is_some_and(|a| a.low_delay().is_some()) {
                return Err(VvcCodecError::unsupported("changed VVC low-delay flag"));
            }
            (nominal, top_removal, None)
        };
        let time = VvcHrdTime {
            num_units_in_tick,
            time_scale,
            removal,
            // (1610), (1634) cancel CpbRemovalDelayVal[Htid]. Use
            // the old BP base for both delays, even on the next BP's AU.
            output: output_base
                .checked_add(u64::from(pt.output))
                .and_then(|v| v.checked_add(period.offset))
                .ok_or_else(clock_overflow)?,
        };
        // The nominal origin can precede the actual one. Check both
        // timelines before committing even at the last representable tick.
        if low_delay.is_some() {
            nominal
                .checked_add(time.output - removal)
                .ok_or_else(clock_overflow)?;
        }
        // Annex C requires an actual VCL at the selected opTid. An
        // assembler can restart at a BP, but its predecessor is then
        // unknown. Keep the clock's BP join semantics without inferring
        // adjacency from the counter values or POC alone.
        let witnessed = unit.temporal_id() == htid || adjacent.is_some_and(|a| a.witnessed);
        let rate = signal.rate;
        if witnessed
            && let Some(a) = adjacent
            && let Some(current) = rate
        {
            let ticks = removal - a.time.removal;
            if let Some(previous) = a.rate {
                current.check_interval(
                    previous,
                    (
                        low_delay
                            .as_ref()
                            .map_or(ticks, |s| s.nominal_gap(nominal, a.time.removal)),
                        ticks,
                    ),
                    num_units_in_tick,
                    time_scale,
                    unit.config().picture().tile_count(),
                    unit.slices().len(),
                )?;
            }
            // §C.1 Note 8. A subsequent BP can start a separate test,
            // but does not interrupt this clock's removal interval.
            if let Some(source) = current
                .interval_bytes(ticks, num_units_in_tick, time_scale)
                .excess(unit.units())
            {
                *crossing = Some(source);
                return Err(VvcCodecError::picture(
                    "VVC AU exceeds the HRD removal interval byte limit",
                ));
            }
        }
        let supply = if let Some(schedule) = low_delay {
            Some(hss::State::LowDelay(schedule))
        } else {
            let prior = adjacent.and_then(Active::ordinary);
            let delta = active.map(|a| nominal - a.nominal);
            hss::Ordinary::receive(unit, period, start, prior, delta, crossing)?
                .map(hss::State::Ordinary)
        };
        Ok(Some(Active {
            origin: adjacent.map_or_else(|| unit.position(), |a| a.origin.clone()),
            previous: unit.position(),
            layer,
            ols,
            witnessed,
            rate,
            time,
            nominal,
            supply: supply.map(Box::new),
            period: period.clone(),
            base,
            predictor,
        }))
    }
}

fn clock_overflow() -> VvcCodecError {
    VvcCodecError::unsupported("VVC HRD timeline exceeds u64 ticks")
}

#[cfg(test)]
#[path = "../../../tests/support/hrd.rs"]
mod hrd;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcAccessUnitAssembler, VvcAnnexB};
    use wire_codec::WireDecode;

    #[test]
    fn previous_minus_one_comparison_reset_and_inclusive_32_bit_bound() {
        let prev = Counter {
            msb: 64,
            minus1: 7,
            reset: false,
        };
        // (1632) uses a strict comparison against 7, not 8.
        assert_eq!(prev.next(6, 6, false).unwrap().1, 71);
        let (bp, ticks) = prev.next(5, 6, true).unwrap();
        assert_eq!(ticks, 134);
        assert_eq!(bp.next(0, 6, false).unwrap().1, 1);
        let init = Counter {
            msb: 0,
            minus1: 0,
            reset: true,
        };
        let (max, ticks) = init.next(u32::MAX, 32, false).unwrap();
        assert_eq!(ticks, 1_u64 << 32);
        assert!(max.next(0, 32, false).is_err());
    }

    // VTM 24.0 Main 10, one whole-picture PT per AU, with explicit
    // two-tick removal intervals at 600 Hz. The byte edits below change
    // a single PT output delay without touching any coded sample.
    const P_SPACING: &[u8] = include_bytes!("../../../tests/vtm-pt-spacing-p.vvc");
    const B_SPACING: &[u8] = include_bytes!("../../../tests/vtm-pt-spacing-b.vvc");
    const HIDDEN_SPACING: &[u8] = include_bytes!("../../../tests/vtm-pt-spacing-hidden.vvc");

    fn check_spacing(data: &[u8], failure: Option<(usize, &'static str)>) {
        use crate::output::{VvcOrderSignal, VvcOutputOrder};
        let units = assemble(data, None);
        let mut order = VvcOutputOrder::default();
        let mut at = None;
        let mut error = None;
        for (id, au) in units.iter().enumerate() {
            if let Err(e) =
                order.observe_tracked(au, id, |source, signal| at = Some((source, signal)))
            {
                error = Some(e);
                break;
            }
        }
        let Some((source, expected)) = failure else {
            assert!(error.is_none(), "{error:?}");
            assert!(at.is_none());
            return;
        };
        // All second endpoints are in non-initial AUs. The first NAL
        // in each of these is its prefix PT SEI.
        assert_eq!(at, Some((source, VvcOrderSignal::PictureTiming(0))));
        assert!(
            matches!(error, Some(VvcCodecError::InvalidPicture { reason }) if reason == expected),
            "{error:?}"
        );
        for (id, au) in assemble(P_SPACING, None).iter().enumerate() {
            order.observe(au, id).unwrap();
        }
    }

    const FR: &str = "VVC output interval violates FrVal";

    #[test]
    fn output_intervals_follow_actual_bumps_with_exact_area_and_frequency_limits() {
        check_spacing(P_SPACING, None);
        let mut tail = P_SPACING.to_vec();
        tail[931] ^= 0x10; // last output one tick later, no following picture
        check_spacing(&tail, None);
        let mut short = P_SPACING.to_vec();
        short[801] ^= 0x10;
        check_spacing(&short, Some((6, FR)));
        // Level 1, 4096 / 552960 = 2/270 seconds, stricter than 1/300.
        let mut area = P_SPACING.to_vec();
        area[9] = 16;
        area[117..120].copy_from_slice(&[6, 0x1a, 0x80]);
        check_spacing(&area, None);
        area[183] ^= 0x10;
        check_spacing(&area, Some((1, "VVC output interval violates MaxLumaSr")));
    }

    #[test]
    fn hidden_picture_neither_limits_nor_interrupts_the_output_interval() {
        // POC 1 has ph_pic_output_flag = 0. The first two displayed
        // pictures are POC 0 and 2 at ticks 2 and 4.
        check_spacing(HIDDEN_SPACING, None);
        let mut data = HIDDEN_SPACING.to_vec();
        data[183] ^= 0x30;
        check_spacing(&data, None);
        data[403] ^= 0x10;
        check_spacing(&data, None);
        data[403] ^= 0x10;
        data[183] ^= 0x20;
        check_spacing(&data, Some((2, FR)));
    }

    #[test]
    fn reordered_pt_error_belongs_to_the_later_output_and_needs_a_proven_bump() {
        use crate::output::VvcOutputOrder;
        // POC order corresponds to AU indices 0,3,2,4,1,5. A decode-order
        // comparison would reject even the original stream.
        check_spacing(B_SPACING, None);
        let mut b = B_SPACING.to_vec();
        b[609] ^= 0x10;
        check_spacing(&b, Some((5, FR)));
        b[609] ^= 0x10;
        b[928] ^= 0x10;
        check_spacing(&b, Some((2, FR)));
        assert_eq!(&b[b.len() - 5..], &[0, 0, 1, 0, 0xb1]);
        b.truncate(b.len() - 5);
        check_spacing(&b, None);
        let units = assemble(&b, None);
        let mut order = VvcOutputOrder::default();
        for (id, au) in units[..5].iter().enumerate() {
            order.observe(au, id).unwrap();
        }
        assert!(matches!(
            order.observe_final(&units[5], 5),
            Err(VvcCodecError::InvalidPicture { reason: FR })
        ));
    }

    // VTM 24, Main 10 T0 with a single 128 kbit/s VCL CPB, 900 ticks
    // at 90 kHz initial delay and 600 Hz removal clock. Added FD makes
    // AU 1 one byte too large for its nominal time. Only PT on AU 2
    // has a non-zero output delay. All seven original DPHs are retained.
    const LOW_DELAY: &[u8] = include_bytes!("../../../tests/vtm-hrd-low-delay.vvc");

    fn low_delay_times(data: &[u8], first_late: u64) -> Vec<(u64, u64)> {
        let units = assemble(data, None);
        let mut clock = VvcHrdClock::default();
        assert!(!clock.cpb_occupancy_complete());
        assert_eq!(clock.nominal_time(), None);
        assert_eq!(clock.initial_lateness(), 0);
        let mut times = Vec::new();
        for (i, au) in units.iter().enumerate() {
            if i == 1 {
                let before = clock.nominal_time();
                assert!(clock.observe(&units[2]).is_err());
                assert_eq!(clock.nominal_time(), before);
            }
            let time = clock.observe(au).unwrap().unwrap();
            assert_eq!(
                u64::from(time.num_units_in_tick) * 600,
                u64::from(time.time_scale)
            );
            assert!(clock.cpb_occupancy_complete());
            let nominal = clock.nominal_time().unwrap();
            assert_eq!(nominal.removal, i as u64 * 3);
            assert_eq!(nominal.output, nominal.removal + u64::from(i == 2));
            assert_eq!(clock.initial_lateness(), first_late);
            times.push((time.removal, time.output));
        }
        times
    }

    #[test]
    fn late_vcl_removal_adjusts_only_the_present_au() {
        let expected = [(0, 0), (4, 4), (6, 7), (9, 9), (12, 12), (15, 15), (18, 18)];
        assert_eq!(low_delay_times(LOW_DELAY, 0), expected);
        check_spacing(LOW_DELAY, None);

        // Exactly 240 Type I bytes have arrived by tick 3. Removing one
        // byte of filler brings AU 1 back to the nominal timeline.
        let mut exact = LOW_DELAY.to_vec();
        assert_eq!(exact.remove(442), 0xff);
        let mut nominal = expected;
        nominal[1] = (3, 3);
        assert_eq!(low_delay_times(&exact, 0), nominal);

        // Move a 55-byte FD to AU 0, bringing it to 161 bytes. One late
        // tick at the origin shortens every subsequent relative timestamp.
        let mut first = LOW_DELAY.to_vec();
        let mut filler: Vec<_> = first.drain(437..538).collect();
        filler.drain(5..48);
        first.splice(327..327, filler);
        assert_eq!(
            low_delay_times(&first, 1),
            [(0, 0), (2, 2), (5, 6), (8, 8), (11, 11), (14, 14), (17, 17)]
        );
    }

    #[test]
    fn low_delay_partitions_removal_and_display_intervals_use_distinct_endpoints() {
        // §A.4.2 b. Display at tick 6 leaves one tick before AU 2.
        let mut data = LOW_DELAY.to_vec();
        data[394] ^= 0x20;
        check_spacing(&data, Some((2, FR)));
        data.remove(442);
        check_spacing(&data, None);

        // §A.4.2 a. Nominal removal at tick 5 is only one tick after
        // actual removal at 4, despite two ticks between nominal times.
        let mut data = LOW_DELAY.to_vec();
        data[604] ^= 4;
        let units = assemble(&data, None);
        let mut clock = VvcHrdClock::default();
        clock.observe(&units[0]).unwrap();
        clock.observe(&units[1]).unwrap();
        for _ in 0..2 {
            assert!(matches!(
                clock.observe(&units[2]),
                Err(VvcCodecError::InvalidPicture {
                    reason: "VVC removal interval violates FrVal"
                })
            ));
        }
        data.remove(442);
        check_spacing(&data, None);
    }

    fn sample(skip: Option<usize>) -> Vec<VvcAccessUnit<()>> {
        let data = include_bytes!("../../../tests/vtm-hrd-6.vvc");
        let units = assemble(data, skip);
        assert_eq!(units.len(), 6);
        units
    }

    fn assemble(data: &[u8], skip: Option<usize>) -> Vec<VvcAccessUnit<()>> {
        let annex = VvcAnnexB::decode_exact(data).unwrap();
        let mut parser = VvcAccessUnitAssembler::default();
        let mut units = Vec::new();
        for item in annex.units() {
            if Some(item.nal_range.start) != skip {
                units.extend(parser.push(item.nal.clone(), ()).unwrap());
            }
        }
        units.extend(parser.finish().unwrap());
        units
    }

    // Both VTM outputs put time_scale at SPS RBSP bit 1006, with no
    // preceding EPBs. AU 3 first witnesses the selected Htid in each.
    fn with_time_scale(source: &[u8], scale: u32) -> Vec<u8> {
        use wire_codec::{BitWrite, MsbBitWriter};
        let mut data = source.to_vec();
        let mut w = MsbBitWriter::new();
        w.write_bits(6, 32).unwrap();
        w.write_bits(32, scale.into()).unwrap();
        w.write_bits(2, 3).unwrap();
        let slot = w.into_ebsp_bytes();
        for item in VvcAnnexB::decode_exact(source).unwrap().units() {
            if item.nal.header().nal_unit_type == crate::VvcNaluType::SpsNut {
                let start = item.nal_range.start + 2 + 125;
                assert_eq!(&data[start..start + 5], &[0x80, 6, 0x6f, 0xf3, 3]);
                data[start..start + 5].copy_from_slice(&slot);
            }
        }
        data
    }

    fn tier_boundary(source: &[u8], step: u32) {
        for increment in [0, 1] {
            let scale = 300 * 900_000 * step + increment;
            let data = with_time_scale(source, scale);
            let mut clock = VvcHrdClock::default();
            for (index, unit) in assemble(&data, None).iter().enumerate() {
                let result = clock.observe(unit);
                if increment == 1 && index == 3 {
                    assert_eq!(unit.temporal_id(), unit.operating_point().highest_tid());
                    assert!(matches!(
                        result,
                        Err(VvcCodecError::InvalidPicture {
                            reason: "VVC removal interval violates FrVal"
                        })
                    ));
                    assert_eq!(clock.0.as_ref().unwrap().time.removal, 2 * u64::from(step));
                    break;
                }
                let time = result.unwrap().unwrap();
                assert_eq!(time.time_scale, scale);
                assert_eq!(time.removal, index as u64 * u64::from(step));
            }
        }
    }

    #[test]
    fn only_external_htid_selects_the_sps_sublayer_level_for_the_clock() {
        use crate::{VvcNalUnit, access::VvcOperatingPoint};
        use wire_codec::ebsp::{rbsp_vec_to_ebsp_bytes, unescape_ebsp_to_rbsp};
        let data = with_time_scale(hrd::VTM_T2, 300 * 900_000 * 4 + 1);
        let stream = VvcAnnexB::decode_exact(data.as_slice()).unwrap();
        for external in [false, true] {
            let mut reader = VvcAccessUnitAssembler::default();
            if external {
                reader = reader.with_operating_point(VvcOperatingPoint::try_new(0, 2).unwrap());
            }
            let mut clock = VvcHrdClock::default();
            let mut count = 0;
            for item in stream.units() {
                let mut nal = item.nal.clone();
                if nal.header().nal_unit_type == crate::VvcNaluType::SpsNut {
                    // General L15.5 and an explicit L3 only at T2.
                    let mut rbsp = unescape_ebsp_to_rbsp(nal.payload()).into_owned();
                    assert_eq!(&rbsp[3..7], &[48, 0x80, 0, 0]);
                    rbsp[3] = 255;
                    rbsp[5] = 0x40;
                    rbsp.insert(6, 48);
                    nal = VvcNalUnit::try_new(nal.header(), rbsp_vec_to_ebsp_bytes(rbsp)).unwrap();
                }
                if let Some(au) = reader.push(nal, ()).unwrap() {
                    assert_eq!(au.operating_point().highest_tid(), 2);
                    let result = clock.observe(&au);
                    if count == 3 {
                        assert_eq!(result.is_err(), external);
                        break;
                    }
                    result.unwrap().unwrap();
                    count += 1;
                }
            }
            assert_eq!(count, 3);
        }
    }

    #[test]
    fn selected_sublayer_changes_both_clocks_and_uses_its_own_period_base() {
        // VTM 24.0 with OPI Htid=2, extracted from a stream with BP maximum 4.
        // A 30 Hz clock, four ticks per T2 picture, dpb_output_tid_offset[2]=4.
        // The source PTs after the second IDR at tick 20 give three extra
        // output ticks. Expose them exactly so callers can check cadence.
        let data = hrd::VTM_T2;
        // The second BP starts at AU 5 of this projection. VTM signals
        // delta_minus1 = 0 even though the prior eligible AU (POC 16)
        // used 0/3/7 at T4/T2/T1 and this one uses 16/19/23.
        let original = assemble(data, None);
        let mut before = VvcHrdClock::default();
        for unit in &original[..5] {
            before.observe(unit).unwrap().unwrap();
        }
        assert!(matches!(
            before.observe(&original[5]),
            Err(VvcCodecError::InvalidPicture {
                reason: "BP increment disagrees with PT removal delay"
            })
        ));
        assert_eq!(before.0.as_ref().unwrap().time.removal, 16);
        let data = hrd::corrected_t2();
        tier_boundary(&data, 4);
        let pictures = assemble(&data, None);
        let expected = [8, 24, 16, 12, 20, 40, 35, 31, 39, 47];
        assert_eq!(pictures.len(), expected.len());
        let mut clock = VvcHrdClock::default();
        for (i, (picture, output)) in pictures.iter().zip(expected).enumerate() {
            assert_eq!(picture.operating_point().highest_tid(), 2);
            let time = clock.observe(picture).unwrap().unwrap();
            assert_eq!((time.removal, time.output), (4 * i as u64, output));
        }
    }

    #[test]
    fn a_missing_row_inherits_the_next_value_and_a_delta_may_have_an_implicit_index() {
        let mut period = Period {
            initial: None,
            width: 6,
            increment_minus1: 0,
            highest: 2,
            selected: 0,
            concatenation: false,
            alternative: false,
            offset: 0,
            deltas: Some(Arc::from([3])),
        };
        let mut pt = Delays {
            source: (0, 0),
            nal_hrd: true,
            removal_minus1: 1,
            output: 0,
            lower: Box::new([
                None,
                Some(VvcPtSublayer {
                    pt_cpb_removal_delay_delta_enabled_flag: Some(false),
                    pt_cpb_removal_delay_delta_idx: None,
                    pt_cpb_removal_delay_minus1: Some(5),
                }),
            ]),
        };
        let (old, selected, top) = Predictors::RESET.advance(&period, &pt, false).unwrap();
        assert_eq!((selected, top), (6, 2));
        pt.removal_minus1 = 0;
        pt.lower[1] = Some(VvcPtSublayer {
            pt_cpb_removal_delay_delta_enabled_flag: Some(true),
            pt_cpb_removal_delay_delta_idx: None,
            pt_cpb_removal_delay_minus1: None,
        });
        // Only sublayer 1 wraps. Htid 0 inherits its full value, including the MSB.
        let (_, selected, top) = old.advance(&period, &pt, false).unwrap();
        assert_eq!((selected, top), (68, 1));
        pt.lower[0] = Some(VvcPtSublayer {
            pt_cpb_removal_delay_delta_enabled_flag: Some(false),
            pt_cpb_removal_delay_delta_idx: None,
            pt_cpb_removal_delay_minus1: Some(9),
        });
        // Inheritance alone cannot supply a previous minus-one predictor.
        assert!(old.advance(&period, &pt, false).is_err());
        // T2 agrees with the BP but the explicit T0 delay does not.
        let mut reset = pt.clone();
        reset.lower[1] = None;
        assert!(Predictors::RESET.advance(&period, &reset, true).is_err());
        reset.lower[0] = None;
        let (new, _, _) = Predictors::RESET.advance(&period, &reset, true).unwrap();
        let (_, selected, top) = new.advance(&period, &pt, false).unwrap();
        assert_eq!((selected, top), (10, 1));
        pt.removal_minus1 = u32::MAX;
        period.width = 32;
        assert!(new.advance(&period, &pt, false).is_err());
        pt.removal_minus1 -= 3;
        let (_, _, top) = new.advance(&period, &pt, false).unwrap();
        assert_eq!(top, (1 << 32) - 3);
    }

    #[test]
    fn new_buffering_period_cannot_reuse_a_different_sublayer_counter() {
        let mut data = include_bytes!("../../../tests/vtm-hrd-6.vvc").to_vec();
        // A legal six-tick interval across the second IDR.
        assert_eq!(&data[255..258], &[1, 7, 2]);
        data[257] |= 5 << 2;
        let detached = assemble(&data, None);
        assert_eq!(&data[229..231], &[0x80, 0x24]);
        data[229..231].copy_from_slice(&[0x81, 0x64]); // delta_minus1 = 5
        let units = assemble(&data.repeat(2), None);
        let mut clock = VvcHrdClock::default();
        for unit in &units[..6] {
            clock.observe(unit).unwrap().unwrap();
        }
        // The new assembler has no parameter-set provenance in common
        // with the old one. It still cannot erase the six-tick seam.
        assert!(matches!(
            clock.observe(&detached[0]),
            Err(VvcCodecError::InvalidPicture {
                reason: "BP increment disagrees with PT removal delay"
            })
        ));
        let mut joined = clock.clone();
        for (index, unit) in assemble(&data, None).iter().enumerate() {
            assert_eq!(
                joined.observe(unit).unwrap().unwrap().removal,
                6 + index as u64
            );
        }
        // Model an earlier selection at another Htid. A fresh BP can
        // supply this AU's syntax, but cannot recover the old predictor i.
        let previous = clock.0.as_ref().unwrap().period.selected;
        clock.0.as_mut().unwrap().period.selected = if previous == 0 { 1 } else { 0 };
        assert!(clock.observe(&units[6]).is_err());
        clock.0.as_mut().unwrap().period.selected = previous;
        assert_eq!(clock.observe(&units[6]).unwrap().unwrap().removal, 6);
    }

    #[test]
    fn assembly_order_and_active_period_are_required_without_consuming_a_failed_au() {
        tier_boundary(include_bytes!("../../../tests/vtm-hrd-6.vvc"), 1);
        let pictures = sample(None);
        let mut clock = VvcHrdClock::default();
        assert!(clock.observe(&pictures[1]).is_err());
        for (i, output) in [4, 8, 6, 5, 7, 9].into_iter().enumerate() {
            if i == 1 {
                assert!(clock.observe(&pictures[2]).is_err());
                assert!(clock.observe(&sample(None)[1]).is_err());
            }
            assert_eq!(
                clock.observe(&pictures[i]).unwrap(),
                Some(VvcHrdTime {
                    num_units_in_tick: 900_000,
                    time_scale: 27_000_000,
                    removal: i as u64,
                    output,
                })
            );
        }
        // Remove the final complete prefix PT, leaving all VCL NALs intact.
        let last_missing = sample(Some(1159));
        let mut clock = VvcHrdClock::default();
        for unit in &last_missing[..5] {
            assert!(clock.observe(unit).unwrap().is_some());
        }
        assert!(clock.observe(&last_missing[5]).is_err());
    }
}
