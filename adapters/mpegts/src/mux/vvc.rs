//! H.222.0 V9 §§2.6.130 and 2.23.1–3. A PID carries complete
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
}

#[derive(Clone)]
pub(super) struct TemporalMux {
    plan: Arc<VvcTemporalPlan>,
    representations: Arc<[Representation]>,
    declarations: Arc<[PmtStream]>,
    layer: Option<VvcLayerId>,
    dci: Option<Arc<(Bytes, VvcDci)>>,
}

// The single-PID case (§2.23.2) has the same clock and the same leak
// model as a one-member prefix of §2.23.3. It needs no temporal plan,
// hierarchy descriptors or secondary access-unit assembler.
#[derive(Clone)]
struct ClockPid {
    pid: Pid,
    highest_tid: u8,
    limits: VvcNalHrdLimits,
    transport: TransportBuffer,
}

#[derive(Clone)]
pub(super) struct VvcClock {
    pids: Arc<[ClockPid]>,
    interval: i128,
    last_dts: Option<(u64, Timestamp33, i128)>,
    anchor: ClockAnchor,
    pending: Option<Arc<VecDeque<BufferedAu>>>,
}

impl fmt::Debug for TemporalMux {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TemporalMux")
            .field("plan", &self.plan)
            .field("layer", &self.layer)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for VvcClock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VvcClock")
            .field("pid_count", &self.pids.len())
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

// H.222.0 V9 §§2.4.2.3, 2.7.2 and 2.23.2–3. Work in extended 27 MHz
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
    External {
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
    pub(super) fn new(plan: Arc<VvcTemporalPlan>) -> Self {
        Self {
            representations: vec![Representation::default(); plan.ranges().len()].into(),
            plan,
            declarations: Arc::default(),
            layer: None,
            dci: None,
        }
    }

    pub(super) fn start_segment(&mut self) {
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
        for &(pid, range) in self.plan.ranges() {
            let descriptor = descriptor(config, profile, range.temporal_id_max())?;
            streams.push(self.plan.pmt_stream(pid, descriptor)?);
        }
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

    pub(super) fn destination(&mut self, index: usize) -> (Pid, &mut u8, Option<u8>) {
        let base_cc = (index != 0).then_some(self.representations[0].next_cc);
        (
            self.plan.ranges()[index].0,
            &mut Arc::make_mut(&mut self.representations)[index].next_cc,
            base_cc,
        )
    }
}

impl VvcClock {
    pub(super) fn new(interval_ns: u64) -> Self {
        Self {
            pids: Arc::default(),
            interval: clock_interval(interval_ns),
            last_dts: None,
            anchor: ClockAnchor::Initial,
            pending: None,
        }
    }

    pub(super) fn start_segment(&mut self) {
        if let ClockAnchor::Video { segment_start, .. } = &mut self.anchor {
            *segment_start = true;
        }
    }

    // A DCI can describe a higher level than this CVS. Even in that
    // case the active SPS controls the transport rate and CPB size.
    pub(super) fn configure(
        &mut self,
        config: &VvcConfig,
        base: Pid,
        temporal: Option<&TemporalMux>,
        selected_tid: Option<u8>,
    ) -> Result<()> {
        if !config.is_independent_layer() {
            return Err(unsupported(
                base,
                "VVC transport requires an independent picture layer",
            ));
        }
        let sequence = config.sequence();
        let mut pids = Vec::with_capacity(temporal.map_or(1, |t| t.plan.ranges().len()));
        let mut add = |pid: Pid, highest_tid: u8| -> Result<()> {
            let limits = sequence
                .nal_hrd_limits(highest_tid)
                .ctx(Error::EncodeVideoAccessUnit, |e| {
                    frame!("mpegts.mux.vvc.hrd", pid = pid.get()).with_reason(e.diagnostic())
                })?;
            if i128::from(limits.bit_rate()) * self.interval < TS_PACKET_LEN as i128 * BYTE_WORK {
                return Err(unsupported(
                    pid,
                    "VVC transport rate too low for PCR interval",
                ));
            }
            if pids
                .iter()
                .any(|prior: &ClockPid| prior.limits.bit_rate() > limits.max_bit_rate())
            {
                return Err(unsupported(
                    pid,
                    "VVC representation leak rate below a contributing PID rate",
                ));
            }
            // A configuration update is not a clock discontinuity. The
            // fixed mux plan keeps the PID order stable across updates.
            let transport = self
                .pids
                .get(pids.len())
                .map(|p| p.transport.clone())
                .unwrap_or_default();
            pids.push(ClockPid {
                pid,
                highest_tid,
                limits,
                transport,
            });
            Ok(())
        };
        if let Some(t) = temporal {
            for &(pid, range) in t.plan.ranges() {
                add(pid, range.temporal_id_max())?;
            }
        } else {
            add(
                base,
                selected_tid.unwrap_or(sequence.prefix.sps_max_sublayers_minus1),
            )?;
        }
        self.pids = pids.into();
        Ok(())
    }

    pub(super) fn bind_unit(
        &mut self,
        unit: &VvcAccessUnit,
        base: Pid,
        temporal: Option<&TemporalMux>,
        newly_bound: bool,
    ) -> Result<()> {
        let tid = unit
            .operating_point()
            .highest_tid()
            .min(unit.config().sequence().prefix.sps_max_sublayers_minus1);
        if newly_bound || (temporal.is_none() && self.pids[0].highest_tid != tid) {
            self.configure(unit.config(), base, temporal, Some(tid))?;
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
        // Check in the actual PES timebase, where distinct nanosecond
        // instants can coincide. An omitted DTS is represented by PTS.
        let pid = self.pids[index].pid;
        let half =
            nonnegative_ticks_to_ns(HALF_MODULO_33).expect("33-bit timestamp fits nanoseconds");
        if let Some((last, last_ticks, _)) = self.last_dts
            && (dts_ns <= last
                || dts_ns - last > half
                || signed_mod33_diff(dts.get(), last_ticks.get()) <= 0)
        {
            return Err(unsupported(
                pid,
                "VVC DTS must advance unambiguously at 90 kHz",
            ));
        }
        if pts_ns.abs_diff(dts_ns) > half
            || signed_mod33_diff(pts.get(), dts.get()) == -HALF_MODULO_33
        {
            return Err(unsupported(pid, "ambiguous VVC presentation timestamp"));
        }
        let decoded = self.last_dts.map_or_else(
            || i128::from(dts.get()),
            |(_, last, extended)| extended + signed_mod33_diff(dts.get(), last.get()),
        );
        self.last_dts = Some((dts_ns, dts, decoded));
        Ok(decoded * i128::from(PCR_EXTENSION_MOD))
    }

    // A previous video codec or audio-only PMT may already have put
    // a PCR on the wire. A segment boundary cannot erase that clock.
    pub(super) fn external_clock(&mut self, ns: u64, clock: Pcr) {
        if matches!(self.anchor, ClockAnchor::Video { .. }) {
            self.pids = Arc::default();
            self.pending = None;
            self.last_dts = None;
        }
        self.anchor = ClockAnchor::External { ns, clock };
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
            let stream = &mut Arc::make_mut(&mut self.pids)[i];
            stream.transport.feed(
                stream.pid,
                stream.limits.bit_rate(),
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
                self.pids[index].pid,
                "VVC delivery exceeds the STD delay",
            ));
        }
        // Charge all ES bytes from the beginning of their arrival window
        // until their DTS, independently for each decodable PID prefix.
        let pending = Arc::make_mut(self.pending.get_or_insert_default());
        while pending.front().is_some_and(|old| old.decode <= start) {
            pending.pop_front();
        }
        if pending.len() >= MAX_BUFFERED_AUS {
            return Err(unsupported(
                self.pids[index].pid,
                "VVC buffered AU limit exceeded",
            ));
        }
        for (k, stream) in self.pids.iter().enumerate() {
            let retained = pending
                .iter()
                .filter(|au| au.pid_index <= k)
                .map(|au| au.bytes as u64)
                .sum::<u64>();
            let added = if index <= k { bytes as u64 } else { 0 };
            if retained + added > stream.limits.cpb_size_bits() / 8 {
                return Err(unsupported(
                    stream.pid,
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
        base_cc: Option<u8>,
    ) -> Result<ClockBatch> {
        let pid = self.pids[index].pid;
        let base = self.pids[0].pid;
        let (previous, mut other, boundary) = match self.anchor {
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
        if boundary && index != 0 {
            return Err(unsupported(
                pid,
                "VVC clock requires an initial base picture",
            ));
        }
        let rate = self
            .pids
            .iter()
            .map(|p| p.limits.bit_rate())
            .min()
            .ok_or_else(|| unsupported(base, "missing VVC clock parameters"))?;
        let rate = i128::from(rate);
        // Rx <= Rbx for every contributing stream. The last ES byte
        // needs at most one full TB drain and one byte at the MB leak
        // rate. PES headers are removed instantaneously at that stage.
        let lead = ((TB_BYTES + 1) * BYTE_WORK + rate - 1) / rate;
        let end = decode - lead;
        // When one intermediate PCR is due, carry it on the first base
        // payload. A separate clock-only packet can overflow a low-rate TB.
        let split = previous.is_some_and(|last| {
            let span = end - last;
            span > self.interval && span <= 2 * self.interval
        });
        let inline = boundary || (index == 0 && split);
        let af = super::first_adaptation(random_access, inline.then_some(pcr(0)));
        let overhead = af.map(|a| a.total_len()).transpose()?.unwrap_or(0);
        let packets = (payload_len + header.encoded_len() + overhead).div_ceil(TS_MAX_PAYLOAD_LEN);
        let mut batch = ClockBatch {
            base,
            base_cc,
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
                // Weight each side by the packets entering the base TB.
                // Audio/PSI affect the wire rate but do not consume its
                // drain budget. The bridge checks their actual positions.
                start += (end - last) / (1 + packets) as i128;
                if split {
                    // Keep both intervals in budget even for a large IDR.
                    start = start.max(end - self.interval);
                }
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
                self.pids[0].transport.clone().feed(
                    base,
                    self.pids[0].limits.bit_rate(),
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
        let base = self.pids[0].pid;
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
        let first = if let ClockAnchor::External { ns, clock } = self.anchor {
            let now = self.last_dts.expect("advanced video DTS").0;
            let gap = (start - i128::from(clock.ticks_27mhz()))
                .rem_euclid(i128::from(PCR_TICKS_27MHZ_MOD));
            if now <= ns
                || i128::from(now - ns) * SECOND / 1_000_000_000 > STD_MAX_DELAY + self.interval
                || !(1..=self.interval).contains(&gap)
            {
                return Err(unsupported(
                    base,
                    "VVC delivery cannot continue the existing program clock",
                ));
            }
            // Account for the entire prefix even if the preceding
            // clock's interval leaves no time to drain any of it.
            start
        } else {
            start - (PCR_OFFSET as i128 * step + TS_PACKET_LEN as i128 - 1) / TS_PACKET_LEN as i128
        };
        let stream = &mut Arc::make_mut(&mut self.pids)[0];
        stream
            .transport
            .feed(base, stream.limits.bit_rate(), first, start, PCR_OFFSET + 1)?;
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
