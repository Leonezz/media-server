//! H.222.0 V9 §§2.6.130, 2.23.1 and 2.23.3. A PID carries complete
//! access units. Each prefix of the hierarchy is a separate representation.

use std::{collections::VecDeque, fmt, sync::Arc};

use bytes::{Bytes, BytesMut};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcConfig, VvcDci, VvcLayerId, VvcNaluType,
    VvcProfileTierLevel, VvcSyntax, access::VvcNalHrdLimits,
};
use mpeg2_formats::{HALF_MODULO_33, nonnegative_ticks_to_ns, signed_mod33_diff};
use mpegts_formats::{
    AdaptationField, PCR_EXTENSION_MOD, PCR_TICKS_27MHZ_MOD, Pcr, PesHeader, Pid, PmtStream,
    TS_HEADER_LEN, TS_MAX_PAYLOAD_LEN, TS_PACKET_LEN, Timestamp33, TsPacket, VvcHdrWcg,
    VvcVideoDescriptor, VvcVideoProperties, psi::VvcTemporalPlan,
};
use wire_codec::{ByteWriter, WireEncode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    PCR_TIMESCALE,
    errors::{MpegTsAdapterError as Error, MpegTsAdapterResult as Result},
};

// The assembler at k sees exactly the NALs on PIDs 0..=k. It retains
// bounded parameter slots and sequence state, never an uncompleted AU.
// A transaction shares untouched branches, including during audio writes.
#[derive(Clone, Default)]
struct Representation {
    assembler: Arc<VvcAccessUnitAssembler>,
    next_cc: u8,
    transport: TransportBuffer,
}

#[derive(Clone)]
pub(super) struct TemporalMux {
    plan: Arc<VvcTemporalPlan>,
    representations: Arc<[Representation]>,
    declarations: Arc<[PmtStream]>,
    layer: Option<VvcLayerId>,
    dci: Option<Arc<(Bytes, VvcDci)>>,
    limits: Arc<[VvcNalHrdLimits]>,
    interval: i128,
    last_dts: Option<(u64, Timestamp33, i128)>,
    anchor: ClockAnchor,
    pending: Arc<VecDeque<BufferedAu>>,
}

impl fmt::Debug for TemporalMux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemporalMux")
            .field("plan", &self.plan)
            .field("layer", &self.layer)
            .field("last_dts", &self.last_dts)
            .finish_non_exhaustive()
    }
}

fn unsupported(pid: Pid, reason: &'static str) -> Error {
    Error::UnsupportedVvc {
        pid: pid.get(),
        reason,
    }
}

// H.222.0 V9 §§2.4.2.3, 2.7.2 and 2.23.3. Work in extended 27 MHz
// ticks until serialization, including when the first PCR precedes zero.
const SECOND: i128 = PCR_TIMESCALE as i128;
const PCR_MAX_INTERVAL: i128 = SECOND / 10;
const STD_MAX_DELAY: i128 = 10 * SECOND;
const TB_BYTES: i128 = 512;
const BYTE_WORK: i128 = 8 * SECOND;
// Last bit of PCR_base, counting the sync byte as byte zero. The two
// adaptation field bytes precede the five bytes containing the 33 bits.
const PCR_OFFSET: usize = TS_HEADER_LEN + 2 + 33_usize.div_ceil(8) - 1;
// A single input must not generate unbounded clock-only padding. Covers
// the entire normal STD delay at the default 40 ms clock interval.
const MAX_CLOCK_PACKETS: usize = 256;
// Bound bookkeeping even for malformed timestamps. This covers ten
// seconds at the highest removal frequency in H.266 V4 §A.4.2 a).
const MAX_BUFFERED_AUS: usize = 10 * 960;

pub(super) fn clock_interval(ns: u64) -> i128 {
    if ns == 0 {
        PCR_MAX_INTERVAL
    } else {
        (i128::from(ns) * SECOND / 1_000_000_000).min(PCR_MAX_INTERVAL)
    }
}

#[derive(Clone, Copy)]
enum ClockAnchor {
    Initial,
    Audio {
        ns: u64,
        clock: Pcr,
    },
    Video {
        ticks: i128,
        other: usize,
        segment_start: bool,
    },
}

#[derive(Clone, Copy)]
struct BufferedAu {
    pid_index: usize,
    bytes: usize,
    decode: i128,
}

#[derive(Clone, Default)]
struct TransportBuffer {
    /// Time by which all previously arrived bytes will have left TB.
    free: Option<i128>,
    busy_since: Option<i128>,
}

impl TransportBuffer {
    // For a contiguous run at constant input rate, the queue and the
    // completion time are bounded by the first and last byte recurrences.
    // Round arrivals outwards and service upwards, never per TS packet.
    fn feed(&mut self, pid: Pid, rate: u64, first: i128, last: i128, bytes: usize) -> Result<()> {
        let rate = i128::from(rate);
        let prior = self.free.unwrap_or(first);
        let queued = (prior - first).max(0) * rate + BYTE_WORK;
        let continuous = prior.max(first + 1) * rate + bytes as i128 * BYTE_WORK;
        let empty = (last + 1) * rate + BYTE_WORK;
        let finish = continuous.max(empty);
        if queued.max(finish - last * rate) > TB_BYTES * BYTE_WORK {
            return Err(unsupported(pid, "VVC transport buffer would overflow"));
        }
        let free = -(-finish).div_euclid(rate);
        if prior <= first {
            self.busy_since = Some(first);
        }
        if self.busy_since.is_some_and(|start| free - start > SECOND) {
            return Err(unsupported(
                pid,
                "VVC transport buffer cannot drain within one second",
            ));
        }
        if continuous <= last * rate + BYTE_WORK {
            self.busy_since = Some(last);
        }
        self.free = Some(free);
        Ok(())
    }
}

/// The PCR packet after the last payload closes this AU's arrival
/// interval even at EOF. Intermediate clocks use the same base PID.
pub(super) struct ClockBatch {
    base: Pid,
    base_cc: Option<u8>,
    pub(super) opening: Option<Pcr>,
    markers: smallvec::SmallVec<[(usize, Pcr); 2]>,
    next: usize,
}

impl ClockBatch {
    // §2.4.3.3: no payload, no continuity increment. While emitting a
    // base PES the CC advances with each payload, not just at AU end.
    pub(super) fn write_due(&mut self, packets: usize, cc: u8, out: &mut BytesMut) -> Result<()> {
        while let Some(&(before, pcr)) = self.markers.get(self.next)
            && before == packets
        {
            let af = AdaptationField {
                pcr: Some(pcr),
                ..Default::default()
            };
            let counter = self.base_cc.unwrap_or(cc).wrapping_sub(1);
            let (packet, _) = TsPacket::pack_payload(self.base, false, counter, Some(af), &[])?;
            packet.encode(&mut ByteWriter::new(out))?;
            self.next += 1;
        }
        Ok(())
    }

    pub(super) fn complete(&self) -> bool {
        self.next == self.markers.len()
    }
}

fn pcr(ticks: i128) -> Pcr {
    Pcr::from_ticks_27mhz(ticks.rem_euclid(i128::from(PCR_TICKS_27MHZ_MOD)) as u64)
}

// A PCR interval contains the remainder of the starting clock packet,
// any audio and PSI packets, complete PES packets on one PID, and the
// leading bytes through PCR_base of the next clock packet.
struct Interval {
    start: i128,
    end: i128,
    other_packets: usize,
    pes_packets: usize,
}

impl Interval {
    fn bytes(&self) -> usize {
        (1 + self.other_packets + self.pes_packets) * TS_PACKET_LEN
    }

    fn arrival(&self, offset: usize) -> i128 {
        self.start + (self.end - self.start) * offset as i128 / self.bytes() as i128
    }
}

impl TemporalMux {
    pub(super) fn new(plan: Arc<VvcTemporalPlan>, interval_ns: u64) -> Self {
        Self {
            representations: vec![Representation::default(); plan.ranges().len()].into(),
            plan,
            declarations: Arc::default(),
            layer: None,
            dci: None,
            limits: Arc::default(),
            interval: clock_interval(interval_ns),
            last_dts: None,
            anchor: ClockAnchor::Initial,
            pending: Arc::default(),
        }
    }

    pub(super) fn start_segment(&mut self) {
        if let ClockAnchor::Video { segment_start, .. } = &mut self.anchor {
            *segment_start = true;
        }
        for member in Arc::make_mut(&mut self.representations) {
            member.assembler = Arc::default();
        }
    }

    pub(super) fn declarations(&self) -> &[PmtStream] {
        &self.declarations
    }

    fn highest_tid(&self) -> u8 {
        self.plan
            .ranges()
            .last()
            .expect("checked base PID")
            .1
            .temporal_id_max()
    }

    // The active SPS supplies the PTL for each independent OLS. If DCI
    // exists, signal one of its stream-wide PTLs, including its level.
    pub(super) fn configure(&mut self, config: &VvcConfig) -> Result<bool> {
        let pid = self.plan.base_pid();
        if !config.is_independent_layer()
            || self.layer.is_some_and(|layer| layer != config.layer_id())
        {
            return Err(unsupported(
                pid,
                "a VVC temporal plan requires one independent picture layer",
            ));
        }
        let sequence = config.sequence();
        if self.highest_tid() > sequence.prefix.sps_max_sublayers_minus1 {
            return Err(unsupported(pid, "VVC temporal plan exceeds the active SPS"));
        }
        let sps = sequence
            .prefix
            .profile_tier_level
            .as_deref()
            .ok_or_else(|| {
                unsupported(pid, "missing profile-tier-level for the VVC temporal plan")
            })?;
        let profile = if let Some(dci) = &self.dci {
            dci.1
                .profile_tier_levels
                .iter()
                .find(|ptl| {
                    ptl.general_profile_idc == sps.general_profile_idc
                        && (ptl.general_tier_flag || !sps.general_tier_flag)
                        && ptl.general_level_idc >= sps.general_level_idc
                        && !(ptl.ptl_frame_only_constraint_flag && sequence.sps_field_seq_flag)
                        && ptl
                            .general_sub_profile_idc
                            .iter()
                            .all(|id| sps.general_sub_profile_idc.contains(id))
                })
                .ok_or_else(|| unsupported(pid, "VVC DCI has no compatible profile-tier-level"))?
        } else {
            sps
        };
        let mut streams = Vec::with_capacity(self.plan.ranges().len());
        let mut limits = Vec::with_capacity(self.plan.ranges().len());
        for &(pid, range) in self.plan.ranges() {
            let descriptor = descriptor(config, profile, range.temporal_id_max())?;
            streams.push(self.plan.pmt_stream(pid, descriptor)?);
            // A DCI can describe a higher level than this CVS. The SPS
            // controls the actual transport rate and CPB, even then.
            let limit = sequence
                .nal_hrd_limits(range.temporal_id_max())
                .ctx(Error::EncodeVideoAccessUnit, |e| {
                    frame!("mpegts.mux.vvc.hrd", pid = pid.get()).with_reason(e.diagnostic())
                })?;
            if i128::from(limit.bit_rate()) * self.interval < TS_PACKET_LEN as i128 * BYTE_WORK {
                return Err(unsupported(
                    pid,
                    "VVC transport rate too low for PCR interval",
                ));
            }
            if limits
                .iter()
                .any(|prior: &VvcNalHrdLimits| prior.bit_rate() > limit.max_bit_rate())
            {
                return Err(unsupported(
                    pid,
                    "VVC representation leak rate below a contributing PID rate",
                ));
            }
            limits.push(limit);
        }
        self.limits = limits.into();
        self.layer = Some(config.layer_id());
        if streams == self.declarations.as_ref() {
            return Ok(false);
        }
        self.declarations = streams.into();
        Ok(true)
    }

    pub(super) fn select(&mut self, unit: &VvcAccessUnit) -> Result<(usize, Pid, bool)> {
        let base = self.plan.base_pid();
        let pid = self
            .plan
            .pid_for_temporal_id(unit.temporal_id())
            .ok_or_else(|| {
                unsupported(
                    base,
                    "VVC access unit is outside the planned temporal ranges",
                )
            })?;
        if self.highest_tid() > unit.operating_point().highest_tid() {
            return Err(unsupported(
                pid,
                "VVC temporal plan exceeds the selected operating point",
            ));
        }
        let index = self
            .plan
            .ranges()
            .iter()
            .position(|&(candidate, _)| candidate == pid)
            .expect("PID selected by this plan");
        let mut configure = self.declarations.is_empty();
        for (nal, ()) in unit.units() {
            if let VvcSyntax::Dci(dci) = nal.syntax() {
                if let Some(previous) = &self.dci {
                    if previous.0 != *nal.payload() {
                        return Err(unsupported(pid, "VVC DCI changed within a bitstream"));
                    }
                } else {
                    if nal.encoded_len() > VvcConfig::MAX_PARAMETER_BYTES {
                        return Err(unsupported(pid, "VVC DCI exceeds the parameter-set budget"));
                    }
                    self.dci = Some(Arc::new((
                        Bytes::copy_from_slice(nal.payload()),
                        dci.clone(),
                    )));
                    configure = true;
                }
            }
            // §2.23.1 requires every necessary VPS/SPS/PPS in the base ES.
            // A redundant copy of the already active PPS is harmless.
            if index != 0
                && matches!(
                    nal.header().nal_unit_type,
                    VvcNaluType::VpsNut | VvcNaluType::SpsNut | VvcNaluType::PpsNut
                )
                && nal != unit.config().pps()
            {
                return Err(unsupported(
                    pid,
                    "VVC subset cannot introduce a VPS, SPS or PPS",
                ));
            }
        }
        let changed = configure && self.configure(unit.config())?;
        Ok((index, pid, changed))
    }

    pub(super) fn check_representations(
        &mut self,
        index: usize,
        unit: &VvcAccessUnit,
    ) -> Result<()> {
        let pid = self.plan.ranges()[index].0;
        let highest_tid = self.highest_tid();
        for (member, &(target, _)) in Arc::make_mut(&mut self.representations)[index..]
            .iter_mut()
            .zip(&self.plan.ranges()[index..])
        {
            let assembler = Arc::make_mut(&mut member.assembler);
            for (nal, ()) in unit.units() {
                let prior =
                    assembler
                        .push(nal.clone(), ())
                        .ctx(Error::EncodeVideoAccessUnit, |e| {
                            frame!(
                                "mpegts.mux.vvc.temporal_nal",
                                pid = pid.get(),
                                target = target.get()
                            )
                            .with_reason(e.diagnostic())
                        })?;
                if prior.is_some() {
                    return Err(unsupported(
                        pid,
                        "VVC temporal PES contains more than one picture",
                    ));
                }
            }
            let bound = assembler
                .finish_access_unit()
                .ctx(Error::EncodeVideoAccessUnit, |e| {
                    frame!(
                        "mpegts.mux.vvc.temporal_au",
                        pid = pid.get(),
                        target = target.get()
                    )
                    .with_reason(e.diagnostic())
                })?
                .ok_or_else(|| unsupported(pid, "VVC temporal PES has no complete picture"))?;
            // An external OLS selection at the source need not be available
            // to a receiver that only sees the elementary streams.
            if bound.operating_point().highest_tid() < highest_tid {
                return Err(unsupported(
                    pid,
                    "in-band VVC operating point excludes a planned sublayer",
                ));
            }
            if !bound.config().same_base_sets(unit.config())
                || unit
                    .config()
                    .aps()
                    .iter()
                    .any(|set| unit.references_aps(set) && !bound.config().aps().contains(set))
            {
                return Err(unsupported(
                    pid,
                    "VVC representation depends on parameter sets from a higher PID",
                ));
            }
        }
        Ok(())
    }

    pub(super) fn advance_clock(
        &mut self,
        index: usize,
        dts_ns: u64,
        pts_ns: u64,
        dts: Timestamp33,
        pts: Timestamp33,
    ) -> Result<i128> {
        // §2.23.3 aggregates AUs in ascending DTS order. Test in the actual
        // PES timebase, where distinct nanosecond instants can coincide.
        let pid = self.plan.ranges()[index].0;
        let half =
            nonnegative_ticks_to_ns(HALF_MODULO_33).expect("33-bit timestamp fits nanoseconds");
        if let Some((last, last_ticks, _)) = self.last_dts
            && (dts_ns <= last
                || dts_ns - last > half
                || signed_mod33_diff(dts.get(), last_ticks.get()) <= 0)
        {
            return Err(unsupported(
                pid,
                "VVC temporal DTS must advance unambiguously at 90 kHz",
            ));
        }
        if pts_ns.abs_diff(dts_ns) > half
            || signed_mod33_diff(pts.get(), dts.get()) == -HALF_MODULO_33
        {
            return Err(unsupported(
                pid,
                "ambiguous VVC temporal presentation timestamp",
            ));
        }
        let decoded = self.last_dts.map_or_else(
            || i128::from(dts.get()),
            |(_, last, extended)| extended + signed_mod33_diff(dts.get(), last.get()),
        );
        self.last_dts = Some((dts_ns, dts, decoded));
        Ok(decoded * i128::from(PCR_EXTENSION_MOD))
    }

    pub(super) fn destination(&mut self, index: usize) -> (Pid, &mut u8) {
        (
            self.plan.ranges()[index].0,
            &mut Arc::make_mut(&mut self.representations)[index].next_cc,
        )
    }

    // Before video is announced the PMT can assign the clock to audio.
    // A segment boundary does not erase an already transmitted clock.
    pub(super) fn audio_clock(&mut self, ns: u64, clock: Pcr) {
        self.anchor = ClockAnchor::Audio { ns, clock };
    }

    // Output buffers can be cleared or replaced after every push. Count
    // only bytes committed by this muxer between consecutive video writes.
    pub(super) fn account_other(&mut self, bytes: usize) -> Result<()> {
        if let ClockAnchor::Video { other, .. } = &mut self.anchor {
            *other = other
                .checked_add(bytes / TS_PACKET_LEN)
                .filter(|&n| n <= usize::MAX / TS_PACKET_LEN / 2)
                .ok_or(Error::TimestampOutOfRange)?;
        }
        Ok(())
    }

    fn check_interval(&mut self, index: usize, interval: &Interval) -> Result<()> {
        let tail = TS_PACKET_LEN - 1 - PCR_OFFSET;
        let prior = tail + interval.other_packets * TS_PACKET_LEN;
        let body = interval.pes_packets * TS_PACKET_LEN;
        let mut feed = |i: usize, start: usize, bytes: usize| {
            Arc::make_mut(&mut self.representations)[i].transport.feed(
                self.plan.ranges()[i].0,
                self.limits[i].bit_rate(),
                interval.arrival(start),
                interval.arrival(start + bytes - 1),
                bytes,
            )
        };
        // Adjacent bytes on the base PID form a single linear run.
        // Splitting it at TS boundaries would round service repeatedly
        // and eventually make a queue draining at Rx appear busy.
        if index == 0 && interval.other_packets == 0 {
            return feed(0, 1, interval.bytes());
        }
        feed(0, 1, tail)?;
        if body != 0 {
            feed(index, prior + 1, body)?;
        }
        feed(0, prior + body + 1, PCR_OFFSET + 1)
    }

    fn check_capacity(
        &mut self,
        index: usize,
        bytes: usize,
        start: i128,
        decode: i128,
    ) -> Result<()> {
        if decode - start > STD_MAX_DELAY {
            return Err(unsupported(
                self.plan.ranges()[index].0,
                "VVC delivery exceeds the STD delay",
            ));
        }
        // Charge all ES bytes from the beginning of their arrival window
        // until their DTS, independently for each decodable PID prefix.
        let pending = Arc::make_mut(&mut self.pending);
        while pending.front().is_some_and(|old| old.decode <= start) {
            pending.pop_front();
        }
        if pending.len() >= MAX_BUFFERED_AUS {
            return Err(unsupported(
                self.plan.ranges()[index].0,
                "VVC buffered AU limit exceeded",
            ));
        }
        for (k, limit) in self.limits.iter().enumerate() {
            let retained = pending
                .iter()
                .filter(|au| au.pid_index <= k)
                .map(|au| au.bytes as u64)
                .sum::<u64>();
            let added = if index <= k { bytes as u64 } else { 0 };
            if retained + added > limit.cpb_size_bits() / 8 {
                return Err(unsupported(
                    self.plan.ranges()[k].0,
                    "VVC elementary stream buffer would overflow",
                ));
            }
        }
        pending.push_back(BufferedAu {
            pid_index: index,
            bytes,
            decode,
        });
        Ok(())
    }

    /// Schedule the actual PES packet count, including adaptation and
    /// stuffing. Nothing depends on a future frame or on a frame rate.
    pub(super) fn schedule(
        &mut self,
        index: usize,
        decode: i128,
        header: &PesHeader,
        payload_len: usize,
        random_access: bool,
    ) -> Result<ClockBatch> {
        let pid = self.plan.ranges()[index].0;
        let base = self.plan.base_pid();
        let (previous, mut other, inline) = match self.anchor {
            ClockAnchor::Video {
                ticks,
                other,
                segment_start,
            } => (
                Some(ticks),
                other,
                segment_start || (random_access && index == 0),
            ),
            _ => (None, 0, true),
        };
        if inline && index != 0 {
            return Err(unsupported(
                pid,
                "VVC clock requires an initial base picture",
            ));
        }
        let af = super::first_adaptation(random_access, inline.then_some(pcr(0)));
        let overhead = af.map(|a| a.total_len()).transpose()?.unwrap_or(0);
        let packets = (payload_len + header.encoded_len() + overhead).div_ceil(TS_MAX_PAYLOAD_LEN);
        let rate = self
            .limits
            .iter()
            .map(|l| l.bit_rate())
            .min()
            .ok_or_else(|| unsupported(base, "missing VVC clock parameters"))?;
        let rate = i128::from(rate);
        // Rx <= Rbx for every contributing stream. The last ES byte
        // needs at most one full TB drain and one byte at the MB leak
        // rate. PES headers are removed instantaneously at that stage.
        let lead = ((TB_BYTES + 1) * BYTE_WORK + rate - 1) / rate;
        let end = decode - lead;
        let mut batch = ClockBatch {
            base,
            base_cc: (index != 0).then_some(self.representations[0].next_cc),
            opening: None,
            markers: smallvec::SmallVec::new(),
            next: 0,
        };
        let remaining = packets - usize::from(inline);
        let step = (TS_PACKET_LEN as i128 * BYTE_WORK + rate - 1) / rate;
        let (start, count) = if let Some(last) = previous {
            if end <= last {
                return Err(unsupported(pid, "VVC PCR would not advance"));
            }
            let mut start = last;
            if inline {
                // The first base PES at a boundary gets its own PCR.
                // Weight each side by the packets entering the base TB.
                // Audio/PSI affect the wire rate but do not consume its
                // drain budget. The bridge checks their actual positions.
                start += (end - last) / (1 + packets) as i128;
                self.bridge(&mut batch, last, start, other)?;
                other = 0;
            }
            (start, (end - start + self.interval - 1) / self.interval)
        } else {
            self.first_window(end, remaining, step)?
        };
        if count < 1 || count + batch.markers.len() as i128 > MAX_CLOCK_PACKETS as i128 {
            return Err(unsupported(pid, "VVC PCR packet budget exceeded"));
        }
        self.check_capacity(index, payload_len, start, decode)?;
        batch.opening = inline.then_some(pcr(start));
        let mut from = start;
        let mut written = 0;
        for n in 1..=count {
            let until = (remaining as i128 * n / count) as usize;
            let to = if previous.is_none() {
                start + (until as i128 + n) * step
            } else {
                start + (end - start) * n / count
            };
            let span = Interval {
                start: from,
                end: to,
                other_packets: other,
                pes_packets: until - written,
            };
            self.check_interval(index, &span)?;
            if n == count {
                // At EOF extrapolate the final PCR packet's stuffing.
                // Otherwise the next measured interval charges it once.
                let tail = TS_PACKET_LEN - 1 - PCR_OFFSET;
                self.representations[0].transport.clone().feed(
                    base,
                    self.limits[0].bit_rate(),
                    span.arrival(span.bytes() + 1),
                    span.arrival(span.bytes() + tail),
                    tail,
                )?;
            }
            batch.markers.push((until + usize::from(inline), pcr(to)));
            written = until;
            from = to;
            other = 0;
        }
        self.anchor = ClockAnchor::Video {
            ticks: end,
            other: 0,
            segment_start: false,
        };
        Ok(batch)
    }

    // Seed the first interval at or below the slowest Rx, adding the
    // clock-only packets themselves to the byte budget.
    fn first_window(&mut self, end: i128, remaining: usize, step: i128) -> Result<(i128, i128)> {
        let base = self.plan.base_pid();
        let per_interval = self.interval / step;
        let count = if remaining == 0 {
            1
        } else if per_interval < 2 {
            return Err(unsupported(
                base,
                "VVC clock interval too small for first PES",
            ));
        } else {
            (remaining as i128 + per_interval - 2) / (per_interval - 1)
        };
        let start = end - (remaining as i128 + count) * step;
        let first = if let ClockAnchor::Audio { ns, clock } = self.anchor {
            let now = self.last_dts.expect("advanced video DTS").0;
            let gap = (start - i128::from(clock.ticks_27mhz()))
                .rem_euclid(i128::from(PCR_TICKS_27MHZ_MOD));
            if now <= ns
                || i128::from(now - ns) * SECOND / 1_000_000_000 > STD_MAX_DELAY + self.interval
                || !(1..=self.interval).contains(&gap)
            {
                return Err(unsupported(
                    base,
                    "VVC delivery cannot continue the existing audio PCR",
                ));
            }
            // Account for the entire prefix even if the last audio
            // clock's interval leaves no time to drain any of it.
            start
        } else {
            start - (PCR_OFFSET as i128 * step + TS_PACKET_LEN as i128 - 1) / TS_PACKET_LEN as i128
        };
        Arc::make_mut(&mut self.representations)[0].transport.feed(
            base,
            self.limits[0].bit_rate(),
            first,
            start,
            PCR_OFFSET + 1,
        )?;
        Ok((start, count))
    }

    fn bridge(
        &mut self,
        batch: &mut ClockBatch,
        last: i128,
        start: i128,
        mut other: usize,
    ) -> Result<()> {
        let count = (start - last + self.interval - 1) / self.interval;
        if count < 1 || count > MAX_CLOCK_PACKETS as i128 {
            return Err(unsupported(
                batch.base,
                "VVC segment PCR packet budget exceeded",
            ));
        }
        let mut from = last;
        for n in 1..=count {
            let to = last + (start - last) * n / count;
            self.check_interval(
                0,
                &Interval {
                    start: from,
                    end: to,
                    other_packets: other,
                    pes_packets: 0,
                },
            )?;
            if n < count {
                batch.markers.push((0, pcr(to)));
            }
            from = to;
            other = 0;
        }
        Ok(())
    }
}

fn descriptor(
    config: &VvcConfig,
    profile: &VvcProfileTierLevel,
    highest_tid: u8,
) -> Result<VvcVideoDescriptor> {
    let vui = config.sequence().vui.as_ref();
    // H.266 §7.4.4.1 infers an absent sublayer level from the next
    // higher layer, terminating at general_level_idc. A DCI PTL has no
    // sublayer entries, so its stream-wide level is retained verbatim.
    let level_idc = profile.level_for_sublayer(highest_tid);
    Ok(VvcVideoDescriptor {
        profile_idc: profile.general_profile_idc,
        tier_flag: profile.general_tier_flag,
        sub_profile_idc: profile.general_sub_profile_idc.clone(),
        progressive_source_flag: vui.is_some_and(|v| v.vui_progressive_source_flag),
        interlaced_source_flag: vui.is_some_and(|v| v.vui_interlaced_source_flag),
        non_packed_constraint_flag: vui.is_some_and(|v| v.vui_non_packed_constraint_flag),
        frame_only_constraint_flag: profile.ptl_frame_only_constraint_flag,
        level_idc,
        vvc_still_present_flag: true,
        vvc_24hr_picture_present_flag: false,
        video_properties: VvcVideoProperties::try_new(VvcHdrWcg::NoIndication, 0)?,
        temporal_range: None,
    })
}
