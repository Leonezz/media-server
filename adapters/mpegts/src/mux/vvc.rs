//! H.222.0 V9 §§2.6.130 and 2.23.1–3. A PID carries complete
//! access units. Each prefix of the hierarchy is a separate representation.

use std::{collections::VecDeque, fmt, sync::Arc};

use bytes::{Bytes, BytesMut};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexBUnit, VvcConfig, VvcDci, VvcLayerId,
    VvcNaluType, VvcProfileTierLevel, VvcSyntax,
    access::{VvcHrdInput, VvcNalHrdLimits, VvcOpiHistory, VvcSuffixHistory, VvcTypeIIBytes},
};
use mpeg2_formats::{HALF_MODULO_33, nonnegative_ticks_to_ns, signed_mod33_diff};
use mpegts_formats::{
    AdaptationField, PCR_EXTENSION_MOD, PCR_TICKS_27MHZ_MOD, Pcr, PesHeader, Pid, PmtStream,
    TS_HEADER_LEN, TS_MAX_PAYLOAD_LEN, TS_PACKET_LEN, Timestamp33, TsPacket, VvcHdrWcg,
    VvcVideoDescriptor, VvcVideoProperties, psi::VvcTemporalPlan,
};
use wire_codec::{ByteWriter, WireEncode, nalu::start_code_len};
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
// model as a one-member prefix of §2.23.3. Only NAL HRD requires
// re-binding the exact Annex B output of a single PID.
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
    pes_clock: crate::clock::VvcPesClock,
    pub(super) opi: VvcOpiHistory,
    // The full, continuous representation on which the PES clock runs.
    // Share the highest temporal assembler until a cold segment starts.
    continuous: Option<Arc<VvcAccessUnitAssembler>>,
    anchor: ClockAnchor,
    // A PCR in the last TS packet precedes the end of its PES.
    tail_deadline: Option<i128>,
    audio: Option<AudioRun>,
    audio_free: Option<i128>,
    last_period: Option<BytePeriod>,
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
// At startup the next AUD, and therefore the first completed picture,
// can lag behind audio by more than one PES. Keep room for that overlap
// and for the initial PES drained at the lowest VVC level.
const AUDIO_PREROLL: i128 = PCR_MAX_INTERVAL * 3 / 2;
const STD_MAX_DELAY: i128 = 10 * SECOND;
const TB_BYTES: i128 = 512;
const BYTE_WORK: i128 = 8 * SECOND;
// Last bit of PCR_base, counting the sync byte as byte zero. The two
// adaptation field bytes precede the five bytes containing the 33 bits.
const PCR_OFFSET: usize = TS_HEADER_LEN + 2 + 33_usize.div_ceil(8) - 1;
const CLOCK_TAIL: usize = TS_PACKET_LEN - 1 - PCR_OFFSET;
// H.222.0 V9 §§2.4.2.4, 2.4.3.7. Audio PTS is its decoding
// deadline. Use the slowest ADTS/other audio TB leak rate (1–2 channels).
const AUDIO_RATE: i128 = 2_000_000;
const AUDIO_BYTE: i128 = BYTE_WORK / AUDIO_RATE;
const AUDIO_DRAIN: i128 = TB_BYTES * AUDIO_BYTE;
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
        packets: usize,
    },
    External {
        ns: u64,
        clock: Pcr,
    },
    Video {
        ticks: i128,
        other: usize,
        lead: i128,
        segment_start: bool,
    },
}

// Between PCRs every byte shares the same slope (equations 2-4 and
// 2-5). Keep only the tightest bound on it, not a queue of audio PESs.
#[derive(Clone, Copy)]
struct BytePeriod {
    ticks: i128,
    bytes: usize,
}

impl BytePeriod {
    fn duration(self, bytes: usize) -> i128 {
        self.ticks * bytes as i128 / self.bytes as i128
    }

    fn allows(self, ticks: i128, bytes: usize) -> bool {
        ticks * self.bytes as i128 <= self.ticks * bytes as i128
    }
}

// Audio and PSI can alternate within a PCR interval. Only audio bytes
// consume the audio TB. Track the actual count plus the first and last
// positions, so every interleaving has a constant bookkeeping cost.
#[derive(Clone, Copy)]
struct AudioRun {
    first: usize,
    last: usize,
    bytes: usize,
    limit: BytePeriod,
}

impl AudioRun {
    fn finish(self, start: i128, period: BytePeriod, prior: Option<i128>) -> Option<i128> {
        if !self.limit.allows(period.ticks, period.bytes) {
            return None;
        }
        let first = start + period.duration(self.first);
        let last = start + period.duration(self.last);
        let prior = prior.unwrap_or(first);
        // The earliest possible burst bounds peak occupancy, and the
        // latest possible burst bounds the work left at the next PCR.
        // Any intervening non-audio packet only creates more drain time.
        let growth =
            ((self.bytes - 1) as i128 * AUDIO_BYTE - period.duration(self.bytes - 1)).max(0);
        if (prior - first).max(0) + AUDIO_BYTE + growth > AUDIO_DRAIN {
            return None;
        }
        Some((prior + self.bytes as i128 * AUDIO_BYTE).max(last + AUDIO_BYTE + growth + 1))
    }
}

#[derive(Clone, Copy)]
struct BufferedAu {
    pid_index: usize,
    bytes: usize,
    decode: i128,
}

pub(super) struct DecodePosition {
    pub(super) index: usize,
    pub(super) dts: Timestamp33,
    pub(super) pts: Timestamp33,
    decode: i128,
}

#[derive(Clone, Default)]
struct TransportBuffer {
    /// Time by which all previously arrived bytes will have left TB
    /// and the rate used to compute that instant.
    free: Option<(i128, i128)>,
    busy_since: Option<i128>,
}

impl TransportBuffer {
    // For a contiguous run at constant input rate, the queue and the
    // completion time are bounded by the first and last byte recurrences.
    // Round arrivals outwards and service upwards, never per TS packet.
    fn feed(&mut self, pid: Pid, rate: u64, first: i128, last: i128, bytes: usize) -> Result<()> {
        let rate = i128::from(rate);
        // An SPS can change the leak rate between two consecutive pictures.
        // Carry the residual work in bits, not the old drain duration.
        let prior = self.free.map_or(first, |(until, old_rate)| {
            let work = (until - first).max(0) * old_rate;
            first + (work + rate - 1) / rate
        });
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
        self.free = Some((free, rate));
        Ok(())
    }

    fn feed_tail(
        &mut self,
        pid: Pid,
        first: i128,
        last: i128,
        deadline: Option<i128>,
    ) -> Result<()> {
        // The PCR packet still belongs to the preceding configuration.
        let (_, rate) = self.free.expect("clock prefix already charged");
        self.feed(pid, rate as u64, first, last, CLOCK_TAIL)?;
        if let Some(decode) = deadline
            && let Some((free, _)) = self.free
            && (decode - free) * rate < BYTE_WORK
        {
            return Err(unsupported(pid, "VVC payload would arrive after its DTS"));
        }
        Ok(())
    }
}

/// Clock locations are counted in payload packets, so inserting an
/// adaptation-only packet never shifts the PES cursor or its CC.
#[derive(Clone, Copy)]
enum Placement {
    ClockOnly,
    Payload,
}

pub(super) struct ClockBatch {
    base: Pid,
    base_cc: Option<u8>,
    markers: smallvec::SmallVec<[(usize, Pcr, Placement); 2]>,
    next: usize,
}

impl ClockBatch {
    fn new(base: Pid, base_cc: Option<u8>) -> Self {
        Self {
            base,
            base_cc,
            markers: smallvec::SmallVec::new(),
            next: 0,
        }
    }

    // §2.4.3.3: no payload, no continuity increment. While emitting a
    // base PES the CC advances with each payload, not just at AU end.
    pub(super) fn write_due(
        &mut self,
        packets: usize,
        cc: u8,
        out: &mut BytesMut,
    ) -> Result<Option<Pcr>> {
        while let Some(&(before, pcr, placement)) = self.markers.get(self.next)
            && before == packets
        {
            self.next += 1;
            if matches!(placement, Placement::Payload) {
                return Ok(Some(pcr));
            }
            let af = AdaptationField {
                pcr: Some(pcr),
                ..Default::default()
            };
            let counter = self.base_cc.unwrap_or(cc).wrapping_sub(1);
            let (packet, _) = TsPacket::pack_payload(self.base, false, counter, Some(af), &[])?;
            packet.encode(&mut ByteWriter::new(out))?;
        }
        Ok(None)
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

    fn highest(&self) -> &Arc<VvcAccessUnitAssembler> {
        &self
            .representations
            .last()
            .expect("checked base PID")
            .assembler
    }

    fn check_representations(
        &mut self,
        index: usize,
        unit: &VvcAccessUnit,
        annex_b: Option<&[u8]>,
    ) -> Result<VvcAccessUnit> {
        let pid = self.plan.ranges()[index].0;
        let highest_tid = self.highest_tid();
        let mut complete = None;
        for (member, &(target, range)) in Arc::make_mut(&mut self.representations)[index..]
            .iter_mut()
            .zip(&self.plan.ranges()[index..])
        {
            // Only the last representation sees every PID in decoding
            // order. A lower prefix is a different HRD input (§C.1).
            let full = range.temporal_id_max() == highest_tid;
            let bound = bind_representation(
                &mut member.assembler,
                pid,
                target,
                unit,
                if full { annex_b } else { None },
            )?;
            // An external OLS selection at the source need not be available
            // to a receiver that only sees the elementary streams.
            if bound.operating_point().highest_tid() < highest_tid {
                return Err(unsupported(
                    pid,
                    "in-band VVC operating point excludes a planned sublayer",
                ));
            }
            if full {
                complete = Some(bound);
            }
        }
        Ok(complete.expect("the highest representation contains every PID"))
    }

    pub(super) fn destination(&mut self, index: usize) -> (Pid, &mut u8, Option<u8>) {
        let base_cc = (index != 0).then_some(self.representations[0].next_cc);
        (
            self.plan.ranges()[index].0,
            &mut Arc::make_mut(&mut self.representations)[index].next_cc,
            base_cc,
        )
    }

    pub(super) fn base_cc(&self) -> u8 {
        self.representations[0].next_cc
    }
}

// Bind NALs against the actual emitted sequence. The one-AU rewrite
// in prepare_vvc_au cannot carry a preceding BP to the current PT.
fn bind_representation(
    assembler: &mut Arc<VvcAccessUnitAssembler>,
    pid: Pid,
    target: Pid,
    unit: &VvcAccessUnit,
    annex_b: Option<&[u8]>,
) -> Result<VvcAccessUnit> {
    let assembler = Arc::make_mut(assembler);
    let mut offset = 0;
    for (nal, ()) in unit.units() {
        let pushed = if let Some(bytes) = annex_b {
            // The canonical writer adds no leading or trailing padding.
            // Use the written prefix and the retained escaped NAL size to
            // bound one packet. from_record checks both header and EBSP.
            let rest = &bytes[offset..];
            let packet = start_code_len(rest)
                .checked_add(nal.encoded_len())
                .and_then(|len| rest.get(..len))
                .ok_or_else(|| unsupported(pid, "truncated emitted VVC Annex B packet"))?;
            let record = VvcAnnexBUnit::from_record(packet, offset, nal.clone());
            offset += packet.len();
            record.and_then(|record| assembler.push_input(VvcHrdInput::AnnexB(record), ()))
        } else {
            assembler.push(nal.clone(), ())
        };
        if pushed
            .ctx(Error::EncodeVideoAccessUnit, |e| {
                frame!(
                    "mpegts.mux.vvc.temporal_nal",
                    pid = pid.get(),
                    target = target.get()
                )
                .with_reason(e.diagnostic())
            })?
            .is_some()
        {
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
    if let Some(bytes) = annex_b
        && bound.type_ii_bytes() != Some(VvcTypeIIBytes::AnnexB(bytes.len() as u64))
    {
        return Err(unsupported(
            pid,
            "incomplete emitted VVC Annex B access unit",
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
    Ok(bound)
}

impl VvcClock {
    pub(super) fn new(interval_ns: u64) -> Self {
        Self {
            pids: Arc::default(),
            interval: clock_interval(interval_ns),
            last_dts: None,
            pes_clock: Default::default(),
            opi: Default::default(),
            continuous: None,
            anchor: ClockAnchor::Initial,
            tail_deadline: None,
            audio: None,
            audio_free: None,
            last_period: None,
            pending: None,
        }
    }

    pub(super) fn start_segment(&mut self) {
        self.opi.start_segment();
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
        history: &VvcSuffixHistory,
        newly_bound: bool,
    ) -> Result<()> {
        let tid = unit
            .operating_point()
            .highest_tid()
            .min(unit.config().sequence().prefix.sps_max_sublayers_minus1);
        if newly_bound || (temporal.is_none() && self.pids[0].highest_tid != tid) {
            self.configure(unit.config(), base, temporal, Some(tid))?;
        }
        if temporal.is_none() && self.continuous.is_none() && Self::nal_hrd(unit) {
            let seed = history
                .seed_assembler()
                .ctx(Error::EncodeVideoAccessUnit, |e| {
                    frame!("mpegts.mux.vvc.suffix_seed", pid = base.get())
                        .with_reason(e.diagnostic())
                })?;
            self.continuous = Some(Arc::new(seed));
        }
        Ok(())
    }

    fn nal_hrd(unit: &VvcAccessUnit) -> bool {
        unit.config()
            .general_timing_hrd()
            .is_some_and(|h| h.general_nal_hrd_params_present_flag)
    }

    pub(super) fn bind_output(
        &mut self,
        temporal: Option<&mut TemporalMux>,
        index: usize,
        original: &VvcAccessUnit,
        emitted: &VvcAccessUnit,
        bytes: &[u8],
    ) -> Result<Option<VvcAccessUnit>> {
        if !Self::nal_hrd(original) {
            if let Some(plan) = temporal {
                plan.check_representations(index, emitted, None)?;
            }
            self.continuous = None;
            return Ok(None);
        }
        let mut annex_b = Some(bytes);
        if let Some(plan) = temporal {
            if plan.highest_tid() != original.operating_point().highest_tid() {
                annex_b = None;
            }
            // mark_segment_boundary resets every cold-start check. Keep
            // the continuous BP across that reset, without retaining a
            // chain of snapshots when more segments arrive.
            let shared = self
                .continuous
                .as_ref()
                .is_none_or(|a| Arc::ptr_eq(a, plan.highest()));
            let bound = plan.check_representations(index, emitted, annex_b.filter(|_| shared))?;
            if shared {
                self.continuous = Some(plan.highest().clone());
                return Ok(Some(bound));
            }
        }
        let pid = self.pids[index].pid;
        let target = self.pids.last().expect("bound VVC clock").pid;
        bind_representation(
            self.continuous.get_or_insert_default(),
            pid,
            target,
            emitted,
            annex_b,
        )
        .map(Some)
    }

    pub(super) fn advance_clock(
        &mut self,
        unit: &VvcAccessUnit,
        index: usize,
        dts_ns: u64,
        pts_ns: u64,
        base: u64,
    ) -> Result<DecodePosition> {
        // Check in the actual PES timebase, where distinct nanosecond
        // instants can coincide. An omitted DTS is represented by PTS.
        let pid = self.pids[index].pid;
        let (dts, pts) = self
            .pes_clock
            .mux(unit, dts_ns, pts_ns, base)
            .map_err(|reason| unsupported(pid, reason))?;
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
        Ok(DecodePosition {
            index,
            dts,
            pts,
            decode: decoded * i128::from(PCR_EXTENSION_MOD),
        })
    }

    pub(super) fn initial(&self) -> bool {
        matches!(self.anchor, ClockAnchor::Initial)
    }

    pub(super) fn audio_anchor(&self) -> bool {
        matches!(self.anchor, ClockAnchor::Audio { .. })
    }

    // The first VVC picture may be delivered after several audio frames
    // with equal or later PTS. Reserve a bounded preroll on the audio
    // clock; never shift a PTS or rewrite bytes already handed to a sink.
    pub(super) fn audio_clock(&mut self, ns: u64, at: Pcr) -> Pcr {
        let clock = pcr(i128::from(at.ticks_27mhz()) - AUDIO_PREROLL);
        self.anchor = ClockAnchor::Audio {
            ns,
            clock,
            packets: 0,
        };
        clock
    }

    fn external_clock(&mut self, ns: u64, clock: Pcr) {
        if matches!(self.anchor, ClockAnchor::Video { .. }) {
            self.pids = Arc::default();
            self.pending = None;
            self.last_dts = None;
            self.pes_clock = Default::default();
            self.opi = Default::default();
            self.continuous = None;
            self.audio = None;
            self.audio_free = None;
            self.last_period = None;
        }
        self.anchor = ClockAnchor::External { ns, clock };
    }

    // A coding change on the same PID does not signal a PCR discontinuity.
    // Bridge to the actual clock of the first AVC/HEVC packet, including
    // the old VVC lead, then retire the old queue and its leak parameters.
    pub(super) fn switch_video(
        &mut self,
        ns: u64,
        clock: Pcr,
        pid: Pid,
        cc: u8,
        out: &mut BytesMut,
    ) -> Result<()> {
        if let ClockAnchor::Video { ticks, other, .. } = self.anchor {
            let (previous_ns, _, _) = self.last_dts.expect("active VVC timeline");
            let span = (i128::from(clock.ticks_27mhz()) - ticks)
                .rem_euclid(i128::from(PCR_TICKS_27MHZ_MOD));
            let base = self.pids[0].pid;
            if ns <= previous_ns
                || i128::from(ns - previous_ns) * SECOND / 1_000_000_000
                    > STD_MAX_DELAY + self.interval
            {
                return Err(unsupported(
                    base,
                    "video switch would break the program clock",
                ));
            }
            let mut batch = ClockBatch::new(base, None);
            self.bridge(&mut batch, ticks, ticks + span, other)?;
            batch.write_due(0, cc, out)?;
            self.tail_deadline = None;
        } else if let ClockAnchor::Audio {
            clock: previous, ..
        } = self.anchor
        {
            // The audio clock has a preroll. Do not introduce a gap when
            // an AVC or HEVC stream turns out to be the first video.
            let begin = i128::from(previous.ticks_27mhz());
            let span = (i128::from(clock.ticks_27mhz()) - begin)
                .rem_euclid(i128::from(PCR_TICKS_27MHZ_MOD));
            let count = (span + PCR_MAX_INTERVAL - 1) / PCR_MAX_INTERVAL;
            if !(1..=MAX_CLOCK_PACKETS as i128).contains(&count) {
                return Err(Error::TimestampOutOfRange);
            }
            let mut batch = ClockBatch::new(pid, None);
            for n in 1..count {
                batch
                    .markers
                    .push((0, pcr(begin + span * n / count), Placement::ClockOnly));
            }
            batch.write_due(0, cc, out)?;
        }
        self.external_clock(ns, clock);
        Ok(())
    }

    // Output buffers can be cleared or replaced after every push. Count
    // only bytes committed by this muxer between consecutive video writes.
    pub(super) fn account_other(&mut self, bytes: usize) -> Result<()> {
        if let ClockAnchor::Video { other, .. } | ClockAnchor::Audio { packets: other, .. } =
            &mut self.anchor
        {
            *other = other
                .checked_add(bytes / TS_PACKET_LEN)
                .filter(|&n| n <= usize::MAX / TS_PACKET_LEN / 2)
                .ok_or(Error::TimestampOutOfRange)?;
        }
        Ok(())
    }

    // During a video pause keep the base PID ticking. Leave room for
    // pictures delayed behind audio by PES/access unit assembly.
    pub(super) fn before_audio(
        &mut self,
        ns: u64,
        pts: Timestamp33,
        cc: u8,
        out: &mut BytesMut,
    ) -> Result<Option<i128>> {
        let ClockAnchor::Video { ticks, .. } = self.anchor else {
            return Ok(None);
        };
        let (video_ns, video_dts, decoded) = self.last_dts.expect("active VVC timeline");
        let deadline = (decoded + signed_mod33_diff(pts.get(), video_dts.get()))
            * i128::from(PCR_EXTENSION_MOD);
        let base = self.pids[0].pid;
        if ns.abs_diff(video_ns)
            > nonnegative_ticks_to_ns(HALF_MODULO_33).expect("33-bit timestamp fits nanoseconds")
            || deadline - ticks <= AUDIO_BYTE
        {
            return Err(unsupported(
                base,
                "audio PES cannot meet its decoding deadline",
            ));
        }
        // A picture buffered behind audio has not necessarily stalled.
        // Keep its transmission window until audio has passed its DTS
        // by the preroll. Individual audio deadlines still apply below.
        let target = deadline - AUDIO_PREROLL;
        if target > decoded * i128::from(PCR_EXTENSION_MOD) && target - ticks >= self.interval {
            self.close_audio(target, cc, out)?;
        }
        Ok(Some(deadline))
    }

    pub(super) fn after_audio(
        &mut self,
        deadline: i128,
        bytes: usize,
        cc: u8,
        out: &mut BytesMut,
    ) -> Result<()> {
        self.account_other(bytes)?;
        let ClockAnchor::Video { ticks, other, .. } = self.anchor else {
            unreachable!()
        };
        let last = CLOCK_TAIL + other * TS_PACKET_LEN;
        let count = self.audio.map_or(0, |run| run.bytes) + bytes;
        let backlog = (self.audio_free.unwrap_or(ticks) - ticks).max(0);
        let drain = (backlog + count as i128 * AUDIO_BYTE).min(AUDIO_DRAIN);
        let budget = deadline - ticks - drain;
        if budget <= 0 {
            return Err(unsupported(
                self.pids[0].pid,
                "audio PES cannot drain before its PTS",
            ));
        }
        let limit = BytePeriod {
            ticks: budget,
            bytes: last,
        };
        let run = self.audio.get_or_insert(AudioRun {
            first: last + 1 - bytes,
            last,
            bytes: 0,
            limit,
        });
        run.bytes = count;
        run.last = last;
        if run.limit.allows(budget, last) {
            run.limit = limit;
        }
        let prior = self.last_period.expect("committed PCR pair");
        if run.finish(ticks, prior, self.audio_free).is_none() {
            // A sink can stop here. Close a tail that would arrive late
            // or overflow at the last measured rate. Advance only enough
            // for the audio bytes and one packet on the base PID so that
            // the next picture still has its transmission window.
            let span = (other + 1) * TS_PACKET_LEN;
            let available = run.limit.duration(span).min(self.interval);
            let rate = i128::from(self.pids[0].limits.bit_rate());
            let base = (TS_PACKET_LEN as i128 * BYTE_WORK + rate - 1) / rate;
            let service = (span as i128 * AUDIO_BYTE).max(base).min(available);
            self.close_audio(ticks + service, cc, out)?;
        }
        Ok(())
    }

    fn close_audio(&mut self, to: i128, cc: u8, out: &mut BytesMut) -> Result<()> {
        let ClockAnchor::Video {
            ticks,
            other,
            lead,
            segment_start,
        } = self.anchor
        else {
            unreachable!()
        };
        let mut batch = ClockBatch::new(self.pids[0].pid, None);
        self.bridge(&mut batch, ticks, to, other)?;
        self.check_clock_tail(to)?;
        batch.markers.push((0, pcr(to), Placement::ClockOnly));
        batch.write_due(0, cc, out)?;
        self.anchor = ClockAnchor::Video {
            ticks: to,
            other: 0,
            lead,
            segment_start,
        };
        Ok(())
    }

    fn clock_limit(&self, packets: usize) -> i128 {
        self.audio.map_or(self.interval, |run| {
            run.limit
                .duration(packets * TS_PACKET_LEN)
                .min(self.interval)
        })
    }

    // A sink can stop after any successful push. At EOF extrapolate the
    // rest of the PCR packet with the measured rate. Only the next actual
    // interval commits this work to the transport buffer.
    fn check_clock_tail(&self, at: i128) -> Result<()> {
        let period = self.last_period.expect("committed PCR pair");
        let base = &self.pids[0];
        base.transport.clone().feed_tail(
            base.pid,
            at + period.duration(1),
            at + period.duration(CLOCK_TAIL),
            self.tail_deadline,
        )
    }

    fn check_interval(&mut self, index: usize, interval: &Interval) -> Result<()> {
        let ticks = interval.end - interval.start;
        let bytes = interval.bytes();
        let period = BytePeriod { ticks, bytes };
        if let Some(audio) = self.audio.take() {
            let finish = audio
                .finish(interval.start, period, self.audio_free)
                .ok_or_else(|| {
                    unsupported(
                        self.pids[0].pid,
                        "audio PES exceeds its transport buffer or decoding deadline",
                    )
                })?;
            self.audio_free = Some(finish);
        }
        self.last_period = Some(period);
        let prior = CLOCK_TAIL + interval.other_packets * TS_PACKET_LEN;
        let body = interval.pes_packets * TS_PACKET_LEN;
        let streams = Arc::make_mut(&mut self.pids);
        let feed = |stream: &mut ClockPid, start: usize, bytes: usize| {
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
        let base = &mut streams[0];
        if index == 0
            && interval.other_packets == 0
            && self.tail_deadline.is_none()
            && base
                .transport
                .free
                .is_some_and(|(_, r)| r == i128::from(base.limits.bit_rate()))
        {
            return feed(base, 1, interval.bytes());
        }
        base.transport.feed_tail(
            base.pid,
            interval.arrival(1),
            interval.arrival(CLOCK_TAIL),
            self.tail_deadline.take(),
        )?;
        if body != 0 {
            feed(&mut streams[index], prior + 1, body)?;
        }
        feed(&mut streams[0], prior + body + 1, PCR_OFFSET + 1)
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
        DecodePosition { index, decode, .. }: DecodePosition,
        header: &PesHeader,
        payload_len: usize,
        random_access: bool,
        base_cc: Option<u8>,
        mixed: bool,
    ) -> Result<ClockBatch> {
        let pid = self.pids[index].pid;
        let base = self.pids[0].pid;
        let (previous, mut other, boundary, prior_lead) = match self.anchor {
            ClockAnchor::Video {
                ticks,
                other,
                segment_start,
                lead,
            } => (
                Some(ticks),
                other,
                segment_start || (random_access && index == 0),
                lead,
            ),
            _ => (None, 0, true, 0),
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
        // Keep the reserved drain time across an SPS update. Reclaiming
        // it on a faster picture could leave no transmission window if
        // the next picture returns to the previous level.
        // Interleaving can put multiple audio PESs between video pictures.
        // Budget half the maximum PCR interval plus an audio TB drain.
        // When another PID has started the clock, cap this reservation at
        // half the remaining time. If audio starts later, add at most half
        // the next picture's interval to the previously reserved lead.
        let interleave = match self.anchor {
            _ if !mixed => AUDIO_DRAIN + 1,
            ClockAnchor::Initial => AUDIO_DRAIN + PCR_MAX_INTERVAL / 2,
            ClockAnchor::Audio { clock, .. } | ClockAnchor::External { clock, .. } => {
                let left = (decode - i128::from(clock.ticks_27mhz()))
                    .rem_euclid(i128::from(PCR_TICKS_27MHZ_MOD));
                (left / 2).min(AUDIO_DRAIN + PCR_MAX_INTERVAL / 2)
            }
            ClockAnchor::Video { ticks, .. } => {
                (AUDIO_DRAIN + self.interval / 2).min((decode - ticks + prior_lead) / 2)
            }
        };
        let lead = prior_lead
            .max(interleave)
            .max(((TB_BYTES + 1) * BYTE_WORK + rate - 1) / rate);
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
        let pes_space = payload_len + header.encoded_len() + overhead;
        let packets = pes_space.div_ceil(TS_MAX_PAYLOAD_LEN);
        let mut batch = ClockBatch::new(base, base_cc);
        let step = (TS_PACKET_LEN as i128 * BYTE_WORK + rate - 1) / rate;
        // Prefer existing stuffing when a separate closing PCR would
        // exceed the drain window. In a split interval with audio, leave
        // room for one more PCR to close a pending burst between pictures.
        let clock_packets = 1 + usize::from(mixed && split);
        let closing = index == 0
            && packets > usize::from(inline)
            && previous.is_some_and(|last| (packets + clock_packets) as i128 * step > end - last)
            && packets * TS_MAX_PAYLOAD_LEN - pes_space
                >= AdaptationField {
                    pcr: Some(pcr(0)),
                    ..Default::default()
                }
                .total_len()?;
        let remaining = packets - usize::from(inline) - usize::from(closing);
        let (start, count, pace) = if let Some(last) = previous {
            if end <= last {
                return Err(unsupported(pid, "VVC PCR would not advance"));
            }
            let mut start = last;
            if inline {
                // Weight each side by the packets entering the base TB.
                // Audio/PSI affect the wire rate but do not consume its
                // drain budget. The bridge checks their actual positions.
                start += (end - last) / (1 + packets - usize::from(closing)) as i128;
                if split {
                    // Keep both intervals in budget even for a large IDR.
                    start = start.max(end - self.interval);
                }
                if self.audio.is_some() {
                    start = start.min(last + self.clock_limit(other + 1));
                }
                self.bridge(&mut batch, last, start, other)?;
                other = 0;
            } else if self.audio.is_some() {
                let count = (end - start + self.interval - 1) / self.interval;
                let first_packets = 1 + other + (remaining as i128 / count) as usize;
                if (end - start) / count > self.clock_limit(first_packets) {
                    start = last + self.clock_limit(1 + other).min((end - last) / 2);
                    self.bridge(&mut batch, last, start, other)?;
                    batch.markers.push((0, pcr(start), Placement::ClockOnly));
                    other = 0;
                }
            }
            (
                start,
                (end - start + self.interval - 1) / self.interval,
                None,
            )
        } else {
            self.first_window(&mut batch, end, remaining, step)?
        };
        if count < 1 || count + batch.markers.len() as i128 > MAX_CLOCK_PACKETS as i128 {
            return Err(unsupported(pid, "VVC PCR packet budget exceeded"));
        }
        self.check_capacity(index, payload_len, start, decode)?;
        if inline {
            batch.markers.push((0, pcr(start), Placement::Payload));
        }
        let mut from = start;
        let mut written = 0;
        for n in 1..=count {
            let until = (remaining as i128 * n / count) as usize;
            let to = if let Some(step) = pace {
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
                self.tail_deadline = closing.then_some(decode);
                self.check_clock_tail(to)?;
            }
            let placement = if closing && n == count {
                Placement::Payload
            } else {
                Placement::ClockOnly
            };
            batch
                .markers
                .push((until + usize::from(inline), pcr(to), placement));
            written = until;
            from = to;
            other = 0;
        }
        self.anchor = ClockAnchor::Video {
            ticks: end,
            lead,
            other: 0,
            segment_start: false,
        };
        Ok(batch)
    }

    // Seed the first interval at or below the slowest Rx, adding the
    // clock-only packets themselves to the byte budget.
    fn first_window(
        &mut self,
        batch: &mut ClockBatch,
        end: i128,
        remaining: usize,
        mut step: i128,
    ) -> Result<(i128, i128, Option<i128>)> {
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
        let slots = remaining as i128 + count;
        let mut start = end - slots * step;
        let first = if let ClockAnchor::External { ns, clock }
        | ClockAnchor::Audio { ns, clock, .. } = self.anchor
        {
            let now = self.last_dts.expect("advanced video DTS").0;
            let available =
                (end - i128::from(clock.ticks_27mhz())).rem_euclid(i128::from(PCR_TICKS_27MHZ_MOD));
            if (!self.audio_anchor() && now <= ns)
                || i128::from(now.abs_diff(ns)) * SECOND / 1_000_000_000
                    > STD_MAX_DELAY + self.interval
                || !(1..=STD_MAX_DELAY + self.interval).contains(&available)
            {
                return Err(unsupported(
                    base,
                    "VVC delivery cannot continue the existing program clock",
                ));
            }
            // Shorten a cold-start window only against the time actually
            // available. The same per-PID TB checks still apply.
            let previous = end - available;
            // Make room for the already committed audio tail. At this
            // slope even treating intervening PSI as audio cannot fill TB.
            let prefix = match self.anchor {
                ClockAnchor::Audio { packets, .. } => {
                    packets as i128 * TS_PACKET_LEN as i128 * AUDIO_BYTE
                }
                _ => 1,
            };
            if start < previous + prefix {
                step = (available - prefix) / slots;
                if step <= 0 {
                    return Err(unsupported(base, "VVC PCR would not advance"));
                }
                start = end - slots * step;
            }
            let intervals = (start - previous + self.interval - 1) / self.interval;
            if intervals > MAX_CLOCK_PACKETS as i128 || (start - previous) / intervals < prefix {
                return Err(unsupported(base, "VVC segment PCR packet budget exceeded"));
            }
            if intervals > 1 {
                let to = previous + (start - previous) / intervals;
                let stream = &mut Arc::make_mut(&mut self.pids)[0];
                stream
                    .transport
                    .feed(base, stream.limits.bit_rate(), to, to, PCR_OFFSET + 1)?;
                batch.markers.push((0, pcr(to), Placement::ClockOnly));
                self.bridge(batch, to, start, 0)?;
                return Ok((start, count, Some(step)));
            }
            start
        } else {
            start - (PCR_OFFSET as i128 * step + TS_PACKET_LEN as i128 - 1) / TS_PACKET_LEN as i128
        };
        let stream = &mut Arc::make_mut(&mut self.pids)[0];
        stream
            .transport
            .feed(base, stream.limits.bit_rate(), first, start, PCR_OFFSET + 1)?;
        Ok((start, count, Some(step)))
    }

    fn bridge(
        &mut self,
        batch: &mut ClockBatch,
        mut last: i128,
        start: i128,
        mut other: usize,
    ) -> Result<()> {
        let limit = self.clock_limit(1 + other);
        if start - last > limit && limit < self.interval {
            let to = last + limit;
            self.check_interval(
                0,
                &Interval {
                    start: last,
                    end: to,
                    other_packets: other,
                    pes_packets: 0,
                },
            )?;
            batch.markers.push((0, pcr(to), Placement::ClockOnly));
            last = to;
            other = 0;
        }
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
                batch.markers.push((0, pcr(to), Placement::ClockOnly));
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
