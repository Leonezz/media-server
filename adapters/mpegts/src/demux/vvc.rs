//! H.222.0 V9 §§2.4.3.7 and 2.23.1–3. An AUD starts each transported AU.
//! A PES can end inside a start code, header or slice. Its timestamp applies
//! only to the first AU commencing in its payload. Delimit each PID separately,
//! then commit complete pictures to one decoder in decoding order.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcAnnexBUnit, VvcAudPicType, VvcConfig,
    VvcDci, VvcNaluHeader, VvcNaluType, VvcSyntax,
};
use media_core::MediaFrame;
use mpeg2_formats::{MODULO_33, signed_mod33_diff};
use mpegts_formats::{
    MpegTsFormatError, Pcr, PesHeader, Pid, PmtSection, PmtStream, TsDescriptor,
    VvcAccessUnitSource, VvcClock, VvcHdrWcg, VvcNalSource, VvcPesSource, VvcProgram,
    VvcTemporalObservations, VvcTimingInfo, stream_id,
};
use smallvec::SmallVec;
use wire_codec::{
    WireDecode,
    nalu::{find_annexb_nalu_ranges, start_code_len},
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{
    Boundary, DemuxedFrame, MpegTsDemuxConfig, PacketSliceRef, PesBuffer, PesState, StreamCodec,
    TrackedSliceMap,
};
use crate::{
    MpegTsAdapterError as Error, MpegTsAdapterResult as Result, PCR_TIMESCALE, TsClockUnwrapper,
    clock::Preroll,
};

// A later PMT can arrive before an AU is delimited, or between the
// fragments of its AUD. Preserve the declaration at each PES start until
// the first byte of the AU (and its applicable timestamp) is known.
#[derive(Clone)]
struct BoundPes {
    source: VvcPesSource,
    declarations: Arc<[PmtStream]>,
}

#[derive(Default)]
struct Pending {
    bytes: BytesMut,
    map: TrackedSliceMap,
    pes: Vec<BoundPes>,
    packet_seqs: SmallVec<[u64; 8]>,
    scan: usize,
    saw_aud: bool,
    saw_vcl: bool,
    terminal: Option<(VvcNaluType, usize)>,
    time: Time,
}

#[derive(Default)]
enum Time {
    #[default]
    Missing,
    /// A 33-bit DTS extended against the same reference for every PID.
    /// Defer the media clock commit until all earlier pictures are known.
    Queued(i128),
    /// Single PID: the wrap anchor was advanced at the AUD. Pairing
    /// renditions can still move the origin before this AU is released.
    Absolute { dts: i128, pts: i128 },
}

impl Time {
    fn from_header(
        header: &PesHeader,
        clock: &mut TsClockUnwrapper,
        preroll: Preroll,
    ) -> Result<Self> {
        let Some(pts) = header.pts else {
            return Ok(Self::Missing);
        };
        let (dts, pts) = clock.unwrap_video_ticks(pts, header.dts, preroll)?;
        Ok(Self::Absolute { dts, pts })
    }
}

struct RawAu {
    bytes: Bytes,
    pes: Vec<BoundPes>,
    slices: Vec<PacketSliceRef>,
    packet_seqs: SmallVec<[u64; 8]>,
    time: Time,
    terminal: Option<VvcNaluType>,
}

fn packet_ids(pes: &[BoundPes], slices: &[PacketSliceRef]) -> SmallVec<[u64; 8]> {
    let mut ids: SmallVec<[u64; 8]> = pes
        .iter()
        .flat_map(|p| &p.source.header_slices)
        .chain(slices)
        .map(|s| s.packet_seq)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

impl Pending {
    fn ends_at_declared_length(&self) -> bool {
        self.pes
            .last()
            .is_some_and(|last| last.source.header.payload_len() == Some(last.source.pes_range.end))
    }

    // At most the zero_byte, start code and one byte of the two-byte NAL
    // header can be undecided. Every earlier byte belongs to the current AU.
    fn possible_aud_start(&self) -> usize {
        const PREFIX: usize = VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN;
        const LOOKAHEAD: usize = PREFIX + VvcNaluHeader::LEN - 1;
        let offset = self.bytes.len().saturating_sub(LOOKAHEAD);
        let tail = &self.bytes[offset..];
        if let Some((packet, nal)) = find_annexb_nalu_ranges(tail).next()
            && nal.start - packet.start == PREFIX
        {
            return offset + packet.start;
        }
        self.bytes.len()
            - tail
                .iter()
                .rev()
                .take(PREFIX - 1)
                .take_while(|&&b| b == 0)
                .count()
    }

    fn can_probe_tail(&self) -> bool {
        if !self.saw_vcl {
            return false;
        }
        let suffix = &self.bytes[self.possible_aud_start()..];
        // H.266 B.2.2: trailing_zero_8bits belong to the final byte-stream
        // NAL. A second PES may instead carry the timestamp and just the
        // first zeroes of a split AUD. Keep that PES intact until resolved.
        suffix.is_empty() || self.pes.len() == 1 && suffix.iter().all(|&b| b == 0)
    }

    // A PES after loss can contain the end of a damaged picture before the
    // first AU to which its PTS applies (§2.4.3.7). Skip that tail, keeping
    // both the PES header and the original payload coordinates of the AUD.
    fn seek_aud(&mut self) -> bool {
        let start = find_annexb_nalu_ranges(&self.bytes).find_map(|(packet, nal)| {
            if nal.start - packet.start != VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN {
                return None;
            }
            let h = VvcNaluHeader::from_prefix(&self.bytes[nal.start..]).ok()?;
            (!h.must_discard() && h.nal_unit_type == VvcNaluType::AudNut).then_some(packet.start)
        });
        let skip = start.unwrap_or_else(|| self.possible_aud_start());
        if skip != 0 {
            self.take(skip);
        }
        start.is_some()
    }

    // Packet IDs are ordered. Include the PES header packets, even when the
    // AUD starts in a new PES with a header spanning multiple TS packets.
    fn packets_before(&self, end: usize) -> usize {
        let n = self.map.spans.partition_point(|(start, ..)| *start < end);
        if n == 0 {
            return 0;
        }
        let last = self.map.spans[n - 1].2.packet_seq;
        self.packet_seqs.partition_point(|&seq| seq <= last)
    }

    // The shared range scanner includes a bare-NAL fallback. This transport
    // accepts only actual start codes and validates the bounded stream below.
    fn boundary(&mut self, pid: Pid) -> Result<Option<usize>> {
        let offset = self.scan;
        for (packet, nal) in find_annexb_nalu_ranges(&self.bytes[offset..]) {
            if packet.start == nal.start {
                break;
            }
            let start = offset + packet.start;
            let header = offset + nal.start;
            if self.bytes.len() - header < VvcNaluHeader::LEN {
                self.scan = start;
                return Ok(None);
            }
            let parsed = VvcNaluHeader::from_prefix(&self.bytes[header..]).ctx(
                Error::DecodeVideoAccessUnit,
                |e| {
                    frame!("mpegts.vvc.nal_header", pid = pid.get(), offset = header)
                        .with_reason(e.diagnostic())
                },
            )?;
            self.scan = header + VvcNaluHeader::LEN;
            if parsed.must_discard() {
                continue;
            }
            let kind = parsed.nal_unit_type;
            if kind == VvcNaluType::AudNut && self.saw_vcl {
                return Ok(Some(start));
            }
            self.saw_aud |= kind == VvcNaluType::AudNut && start == 0;
            self.saw_vcl |= kind.is_vcl();
            self.terminal = matches!(kind, VvcNaluType::EosNut | VvcNaluType::EobNut)
                .then_some((kind, self.scan));
        }
        // Only the final three bytes can start an as-yet incomplete prefix.
        self.scan = self.scan.max(
            self.bytes
                .len()
                .saturating_sub(VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN - 1),
        );
        Ok(None)
    }

    // Both terminal NALs have empty RBSPs. A non-empty payload or a
    // following start code is not part of a complete terminal NAL.
    fn terminal_at(&self, len: usize) -> Option<VvcNaluType> {
        let (kind, end) = self.terminal?;
        self.bytes
            .get(end..len)?
            .iter()
            .all(|&b| b == 0)
            .then_some(kind)
    }

    fn only_eob(&self) -> bool {
        let Some((VvcNaluType::EobNut, end)) = self.terminal else {
            return false;
        };
        // The ordinary header scanner already checked the NAL type, TID
        // and discard rules. Require this to be the sole NAL, including
        // the three-byte prefix allowed within an AU (H.266 Annex B).
        self.terminal_at(self.bytes.len()).is_some()
            && find_annexb_nalu_ranges(&self.bytes)
                .next()
                .is_some_and(|(packet, nal)| {
                    nal.start > packet.start
                        && nal.start + VvcNaluHeader::LEN == end
                        && self.bytes[..packet.start].iter().all(|&b| b == 0)
                })
    }

    // A speculative PCR boundary must leave the scan position, source
    // map and partially accumulated AU intact on a failed probe.
    fn take_for_probe(&mut self) -> RawAu {
        let len = self.bytes.len();
        RawAu {
            terminal: self.terminal_at(len),
            bytes: std::mem::take(&mut self.bytes).freeze(),
            pes: std::mem::take(&mut self.pes),
            slices: self.map.sub_slices(0..len),
            packet_seqs: std::mem::take(&mut self.packet_seqs),
            time: std::mem::take(&mut self.time),
        }
    }

    fn restore_probe(&mut self, au: RawAu) {
        self.bytes = au.bytes.into();
        self.pes = au.pes;
        self.packet_seqs = au.packet_seqs;
        self.time = au.time;
    }

    /// The second result says whether the following AU begins in the same
    /// PES as this one, whose only timestamp has therefore been consumed.
    fn take(&mut self, len: usize) -> (RawAu, bool) {
        let terminal = self.terminal_at(len);
        let bytes = self.bytes.split_to(len).freeze();
        let slices = self.map.sub_slices(0..len);
        self.map.drain_prefix(len);
        let mut pes = std::mem::take(&mut self.pes);
        let split = pes.partition_point(|p| p.source.au_range.start < len);
        self.pes = pes.split_off(split);
        let mut same_first_pes = false;
        if let Some(last) = pes.last_mut()
            && last.source.au_range.end > len
        {
            let mut rest = last.clone();
            rest.source.pes_range.start += len - last.source.au_range.start;
            rest.source.au_range.start = len;
            last.source.au_range.end = len;
            last.source.pes_range.end = rest.source.pes_range.start;
            self.pes.insert(0, rest);
            same_first_pes = split == 1;
        }
        for part in &mut self.pes {
            part.source.au_range.start -= len;
            part.source.au_range.end -= len;
        }
        let time = std::mem::take(&mut self.time);
        self.scan = 0;
        self.saw_aud = false;
        self.saw_vcl = false;
        self.terminal = None;
        let packet_seqs = if self.pes.is_empty() {
            std::mem::take(&mut self.packet_seqs)
        } else {
            self.packet_seqs = packet_ids(&self.pes, &self.map.sub_slices(0..self.bytes.len()));
            packet_ids(&pes, &slices)
        };
        (
            RawAu {
                bytes,
                pes,
                slices,
                packet_seqs,
                time,
                terminal,
            },
            same_first_pes,
        )
    }
}

enum Drain {
    Live,
    Pcr,
    End,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Head {
    Ready,
    Pending(usize),
    // One trial per unbounded PES, identified by its PUSI packet. A
    // failed trial waits for a real boundary even if the PES keeps growing.
    Unbounded(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Proof {
    Ordered,
    Clock,
    ClockTail,
}

impl RawAu {
    // Borrow the transport owner's buffers for one transactional assembly.
    // The header only contains scalars and shared Bytes. Packet and payload
    // storage moves in both directions without copying the picture.
    fn take_unbounded(pes: &mut PesBuffer, dts: i128) -> Self {
        let PesState::Body { header, .. } = &pes.state else {
            unreachable!("unbounded head requires a decoded header")
        };
        let len = pes.bytes.len();
        Self {
            bytes: std::mem::take(&mut pes.bytes).freeze(),
            pes: vec![BoundPes {
                source: VvcPesSource {
                    header: header.clone(),
                    header_slices: std::mem::take(&mut pes.header_slices),
                    au_range: 0..len,
                    pes_range: 0..len,
                },
                declarations: pes.vvc_declarations.clone().expect("selected VVC PES"),
            }],
            slices: std::mem::take(&mut pes.payload_slices),
            packet_seqs: std::mem::take(&mut pes.packet_seqs),
            time: Time::Queued(dts),
            terminal: None,
        }
    }

    fn restore_unbounded(mut self, pes: &mut PesBuffer) {
        pes.bytes = self.bytes.into();
        pes.header_slices = self.pes.pop().expect("single PES").source.header_slices;
        pes.payload_slices = self.slices;
        pes.packet_seqs = self.packet_seqs;
    }

    fn dts(&self) -> i128 {
        let Time::Queued(dts) = self.time else {
            unreachable!("only timestamped AUs enter the temporal queues")
        };
        dts
    }

    fn append_eob(&mut self, suffix: Self) {
        let offset = self.bytes.len();
        let mut bytes = BytesMut::from(std::mem::take(&mut self.bytes));
        bytes.extend_from_slice(&suffix.bytes);
        self.bytes = bytes.freeze();
        self.packet_seqs.extend(suffix.packet_seqs);
        self.slices.extend(suffix.slices);
        self.pes.extend(suffix.pes.into_iter().map(|mut part| {
            part.source.au_range.start += offset;
            part.source.au_range.end += offset;
            part
        }));
        self.terminal = suffix.terminal;
    }
}

struct Elementary {
    pid: Pid,
    pending: Pending,
    ready: VecDeque<RawAu>,
    reception: Reception,
}

#[derive(PartialEq, Eq)]
enum Reception {
    SeekingAud,
    Receiving,
    // PCR closed the first AU of a PES with no length. A continuation
    // cannot silently reuse that timestamp or be mistaken for an orphan.
    AwaitingPusi,
}

impl Elementary {
    fn pid(&self) -> Pid {
        self.pid
    }

    fn head(&self, pcr: Option<i128>, open: Option<&PesBuffer>) -> Option<(i128, Head)> {
        if let Some(au) = self.ready.front() {
            return Some((au.dts(), Head::Ready));
        }
        if self.pending.bytes.is_empty() {
            let pes = open?;
            let dts = self.unbounded_aud(pes, pcr?)?;
            return Some((dts, Head::Unbounded(*pes.packet_seqs.first()?)));
        }
        if !self.pending.saw_aud {
            return None;
        }
        let dts = match self.pending.time {
            Time::Queued(dts) => Some(dts),
            // Single PID: media time was already resolved at the AUD.
            // Compare the wire timestamp around the selected PCR, never
            // the relative nanoseconds (which may include preroll).
            Time::Absolute { .. } => {
                let h = &self.pending.pes[0].source.header;
                Some(extend_near(h.dts.or(h.pts)?.get(), pcr?))
            }
            Time::Missing => None,
        }?;
        Some((dts, Head::Pending(self.pending.bytes.len())))
    }

    fn unbounded_aud(&self, pes: &PesBuffer, pcr: i128) -> Option<i128> {
        let PesState::Body {
            header,
            declared_payload_len: None,
        } = &pes.state
        else {
            return None;
        };
        // H.222.0 §2.4.3.7 assigns the timestamp to the first AU starting
        // in the PES. Do not consume a preceding fragment or search for a
        // later AUD. §2.23.1 and H.266 B.2.2 require the leading zero_byte.
        if self.reception == Reception::SeekingAud
            || !stream_id::is_video(header.stream_id)
            || start_code_len(&pes.bytes) != VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN
        {
            return None;
        }
        let nal =
            VvcNaluHeader::from_prefix(&pes.bytes[VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN..])
                .ok()?;
        if nal.must_discard() || nal.nal_unit_type != VvcNaluType::AudNut {
            return None;
        }
        Some(extend_near(header.dts.unwrap_or(header.pts?).get(), pcr))
    }

    fn matches(previous: &PmtStream, next: &PmtStream) -> bool {
        if previous.elementary_pid != next.elementary_pid
            || previous.stream_type != next.stream_type
        {
            return false;
        }
        // An SPS change can update the advertised profile, tier or level
        // without changing any PID or temporal assignment (§2.6.130).
        // A changed descriptor count must still retire this mapping.
        let equivalent = |a: &TsDescriptor, b: &TsDescriptor| match (a, b) {
            (TsDescriptor::VvcVideo(a), TsDescriptor::VvcVideo(b)) => {
                a.temporal_range == b.temporal_range
                    && a.video_properties == b.video_properties
                    && a.vvc_still_present_flag == b.vvc_still_present_flag
                    && a.vvc_24hr_picture_present_flag == b.vvc_24hr_picture_present_flag
                    && a.progressive_source_flag == b.progressive_source_flag
                    && a.interlaced_source_flag == b.interlaced_source_flag
                    && a.non_packed_constraint_flag == b.non_packed_constraint_flag
            }
            _ => a == b,
        };
        let old = &previous.descriptors;
        let new = &next.descriptors;
        old == new
            || (old.len() == new.len()
                && old.iter().all(|d| {
                    old.iter().filter(|item| equivalent(item, d)).count()
                        == new.iter().filter(|item| equivalent(item, d)).count()
                }))
    }

    fn unsupported(&self, reason: &'static str) -> Error {
        Error::UnsupportedVvc {
            pid: self.pid().get(),
            reason,
        }
    }

    fn check_budget(&self, bytes: usize, packets: usize, config: &MpegTsDemuxConfig) -> Result<()> {
        if bytes > config.max_pes_bytes {
            return Err(Error::PesByteBudgetExceeded {
                pid: self.pid().get(),
                bytes,
                max_bytes: config.max_pes_bytes,
            });
        }
        if packets > config.max_pes_packets {
            return Err(Error::PesPacketBudgetExceeded {
                pid: self.pid().get(),
                packets,
                max_packets: config.max_pes_packets,
            });
        }
        Ok(())
    }

    fn check_pending_budget(&self, config: &MpegTsDemuxConfig) -> Result<()> {
        let p = &self.pending;
        let bytes = p.bytes.len();
        let packets = p.packet_seqs.len();
        if p.saw_vcl && (bytes > config.max_pes_bytes || packets > config.max_pes_packets) {
            let end = p.possible_aud_start();
            if end < bytes {
                return self.check_budget(end, p.packets_before(end), config);
            }
        }
        self.check_budget(bytes, packets, config)
    }

    // A terminal NAL has an empty payload. Only an explicit timeline end
    // can close an unbounded PES here. The assembler still validates the AU.
    fn can_finish(&self, boundary: Boundary) -> bool {
        let p = &self.pending;
        if p.bytes.is_empty() || self.reception == Reception::SeekingAud {
            return false;
        }
        boundary == Boundary::Eof
            || p.saw_vcl
                && p.terminal_at(p.bytes.len()).is_some()
                && (boundary == Boundary::Timeline
                    // Zeroes following EOS may begin the next timed AUD
                    // or an optional EOB. Preserve their PES until known.
                    || (p.terminal.is_some_and(|(kind, end)| {
                        kind == VvcNaluType::EobNut || end == p.bytes.len()
                    }) && p.ends_at_declared_length()))
    }

    // Return whether the first byte of a new AU now has a PES header.
    fn append(&mut self, pes: PesBuffer) -> Result<bool> {
        let PesState::Body { header, .. } = pes.state else {
            unreachable!()
        };
        if !stream_id::is_video(header.stream_id) {
            return Err(self.unsupported("expected a video PES stream_id"));
        }
        if self.reception == Reception::AwaitingPusi {
            self.reception = Reception::Receiving;
        }
        let pending = &mut self.pending;
        let offset = pending.bytes.len();
        let len = pes.bytes.len();
        if len == 0
            || (self.reception == Reception::SeekingAud && offset == 0 && header.pts.is_none())
        {
            return Ok(false);
        }
        if offset == 0 {
            pending.bytes = pes.bytes;
        } else {
            pending.bytes.extend_from_slice(&pes.bytes);
        }
        pending.packet_seqs.extend(pes.packet_seqs);
        for slice in pes.payload_slices {
            pending.map.push(slice);
        }
        pending.pes.push(BoundPes {
            declarations: pes
                .vvc_declarations
                .expect("VVC PES captured its PMT at PUSI"),
            source: VvcPesSource {
                header,
                header_slices: pes.header_slices,
                au_range: offset..offset + len,
                pes_range: 0..len,
            },
        });
        if self.reception == Reception::SeekingAud {
            if !pending.seek_aud() {
                return Ok(false);
            }
            self.reception = Reception::Receiving;
            return Ok(true);
        }
        Ok(offset == 0)
    }

    fn pending_packet_seqs<'a>(
        &'a self,
        pes: Option<&'a PesBuffer>,
    ) -> impl Iterator<Item = u64> + 'a {
        self.ready
            .iter()
            .flat_map(|au| &au.packet_seqs)
            .chain(&self.pending.packet_seqs)
            .chain(pes.into_iter().flat_map(|p| &p.packet_seqs))
            .copied()
    }
}

/// One modular DTS reference shared by the entire selected VVC program.
/// Order keys can precede the first observed timestamp when a higher
/// sublayer arrives first. Only ordered commits advance the media clock.
#[derive(Default)]
struct DecodeOrder {
    first: Option<i128>,
    committed: Option<i128>,
    pcr: Option<i128>,
    // Repeated PCRs cannot resolve a low-delay HRD exception or missing
    // parameter history. Try again only once the next head changes.
    waiting_for_head: Option<(i128, Head)>,
    bytes: usize,
    packets: usize,
}

impl DecodeOrder {
    fn extend(&self, raw: u64) -> i128 {
        let Some(reference) = self.committed.or(self.first) else {
            return i128::from(raw);
        };
        extend_near(raw, reference)
    }
}

fn extend_near(raw: u64, reference: i128) -> i128 {
    reference + signed_mod33_diff(raw, reference.rem_euclid(MODULO_33) as u64)
}

pub(super) struct VvcOutput<'a> {
    pub(super) clock: &'a mut TsClockUnwrapper,
    pub(super) generation: &'a mut u64,
    pub(super) active_pes: &'a mut HashMap<u16, PesBuffer>,
    pub(super) emit: &'a mut dyn FnMut(DemuxedFrame),
}

// An EOS ending a bounded HLS part may already have been delivered when
// the optional final EOB of that same picture arrives in the next part.
#[derive(PartialEq, Eq)]
enum SegmentTail {
    Open,
    Eos(Pid),
    LateEob,
}

pub(super) struct VvcStream {
    elements: Vec<Elementary>,
    pub(super) declarations: Arc<[PmtStream]>,
    observations: VvcTemporalObservations,
    order: DecodeOrder,
    assembler: VvcAccessUnitAssembler,
    pes_clock: crate::clock::VvcPesClock,
    last_config: Option<VvcConfig>,
    // H.266 V4 §7.4.3.1 compares the complete DCI content, including
    // extension data, across all CVSs of the bitstream.
    dci: Option<(Bytes, VvcDci)>,
    // H.266 §7.4.2.2 already restricts VPS/SPS to TID 0 pictures.
    // A PPS can be repeated in a subset, but its content must occur on
    // the base PID (§2.23.1). Keep only detached PPS payloads by slot.
    base_pps: BTreeMap<u8, Bytes>,
    recovering: bool,
    tail: SegmentTail,
}

impl VvcStream {
    pub(super) fn select(pmt_pid: Pid, section: &PmtSection) -> Result<Option<VvcProgram<'_>>> {
        let Some(first) = section
            .streams
            .iter()
            .find(|s| s.vvc_stream_type().is_some())
        else {
            return Ok(None);
        };
        let mut programs = section.vvc_programs().map_err(|err| match err {
            MpegTsFormatError::InvalidVvcProgram { reason, .. } => Error::UnsupportedVvc {
                pid: first.elementary_pid.get(),
                reason,
            },
            other => other.into(),
        })?;
        if programs.len() != 1
            || section.streams.iter().any(|s| {
                StreamCodec::from_pmt_stream(s)
                    .is_some_and(|c| c.is_video() && c != StreamCodec::Vvc)
            })
        {
            return Err(Error::UnsupportedVvc {
                pid: first.elementary_pid.get(),
                reason: "expected one VVC root and its associated temporal subsets",
            });
        }
        if programs[0]
            .elements()
            .iter()
            .any(|e| e.stream.elementary_pid == pmt_pid)
        {
            return Err(Error::UnsupportedVvc {
                pid: pmt_pid.get(),
                reason: "VVC cannot share the program map PID",
            });
        }
        Ok(programs.pop())
    }

    pub(super) fn new(program: &VvcProgram<'_>, remapped: bool) -> Self {
        Self {
            elements: program
                .elements()
                .iter()
                .map(|e| Elementary {
                    pid: e.stream.elementary_pid,
                    pending: Pending::default(),
                    ready: VecDeque::new(),
                    reception: if remapped {
                        Reception::SeekingAud
                    } else {
                        Reception::Receiving
                    },
                })
                .collect(),
            declarations: program
                .elements()
                .iter()
                .map(|e| e.stream.clone())
                .collect(),
            observations: program.temporal_observations(),
            order: DecodeOrder::default(),
            assembler: VvcAccessUnitAssembler::default(),
            pes_clock: Default::default(),
            last_config: None,
            dci: None,
            base_pps: BTreeMap::new(),
            recovering: remapped,
            tail: SegmentTail::Open,
        }
    }

    pub(super) fn matches(&self, program: &VvcProgram<'_>) -> bool {
        // Reordering independent sibling declarations does not change the
        // transport or retire the active parameter-set history.
        self.elements.len() == program.elements().len()
            && self.declarations.iter().all(|e| {
                program
                    .elements()
                    .iter()
                    .any(|p| Elementary::matches(e, p.stream))
            })
    }

    pub(super) fn refresh_declarations(&mut self, program: &VvcProgram<'_>) -> Result<()> {
        if self
            .declarations
            .iter()
            .all(|e| program.elements().iter().any(|p| p.stream == e))
        {
            return Ok(());
        }
        if let Some((_, dci)) = &self.dci {
            for member in program.elements() {
                check_dci(member.stream, dci)?;
            }
        }
        self.declarations = program
            .elements()
            .iter()
            .map(|e| e.stream.clone())
            .collect();
        Ok(())
    }

    pub(super) fn pid(&self) -> Pid {
        self.elements[0].pid()
    }

    pub(super) fn pids(&self) -> impl Iterator<Item = Pid> + '_ {
        self.elements.iter().map(Elementary::pid)
    }

    pub(super) fn buffered_len(&self) -> usize {
        self.elements.iter().fold(self.order.bytes, |sum, e| {
            sum.saturating_add(e.pending.bytes.len())
        })
    }

    pub(super) fn has_pending(&self, pes: &HashMap<u16, PesBuffer>) -> bool {
        self.elements.iter().any(|e| {
            !e.ready.is_empty()
                || !e.pending.packet_seqs.is_empty()
                || pes.contains_key(&e.pid().get())
        })
    }

    pub(super) fn pending_dts_ns(
        &self,
        active_pes: &HashMap<u16, PesBuffer>,
        clock: TsClockUnwrapper,
    ) -> Option<u64> {
        // A subset may precede the first base timestamp. Do not let the
        // query select an epoch. At most one head per ordered PID matters.
        clock.origin_ticks()?;
        let mut earliest: Option<u64> = None;
        for e in &self.elements {
            let header = if let Some(au) = e.ready.front() {
                &au.pes[0].source.header
            } else if !e.pending.bytes.is_empty() {
                match e.pending.time {
                    // Only a single-PID program resolves time at begin().
                    Time::Absolute { dts, pts } => {
                        return Some(clock.video_time_ns(dts, pts).ok()??.0);
                    }
                    Time::Queued(_) => &e.pending.pes[0].source.header,
                    Time::Missing => return None,
                }
            } else if let Some(pes) = active_pes.get(&e.pid().get()) {
                // §2.4.3.7 timestamps the first AU starting in this PES,
                // even when its payload has not arrived in full.
                let PesState::Body { header, .. } = &pes.state else {
                    return None;
                };
                if !stream_id::is_video(header.stream_id) {
                    return None;
                }
                header
            } else {
                continue;
            };
            let mut projection = clock;
            let (_, _, dts_ns, _) = projection
                .unwrap_pts_dts_opt(header.pts?, header.dts)
                .ok()??;
            earliest = Some(earliest.map_or(dts_ns, |t| t.min(dts_ns)));
        }
        earliest
    }

    pub(super) fn pending_packet_seqs<'a>(
        &'a self,
        pes: &'a HashMap<u16, PesBuffer>,
    ) -> impl Iterator<Item = u64> + 'a {
        // Merge at most seven PID histories without another packet index.
        // Two AUs sharing a PES repeat *all* its header packets, including
        // ones earlier than the last payload packet of the preceding AU.
        let mut streams: SmallVec<[_; 2]> = self
            .elements
            .iter()
            .map(|e| e.pending_packet_seqs(pes.get(&e.pid().get())).peekable())
            .collect();
        let mut last = None;
        std::iter::from_fn(move || {
            loop {
                let (_, i) = streams
                    .iter_mut()
                    .enumerate()
                    .filter_map(|(i, stream)| stream.peek().map(|&seq| (seq, i)))
                    .min()?;
                let seq = streams[i].next()?;
                if last.is_none_or(|previous| seq > previous) {
                    last = Some(seq);
                    return Some(seq);
                }
            }
        })
    }

    pub(super) fn is_recovering(&self) -> bool {
        self.recovering
    }

    pub(super) fn check_continuation(&self, pid: Pid) -> Result<()> {
        if let Some(e) = self.elements.iter().find(|e| e.pid() == pid)
            && e.reception == Reception::AwaitingPusi
        {
            return Err(e.unsupported("payload after a clock-delimited VVC AU without a new PES"));
        }
        Ok(())
    }

    pub(super) fn discard(&mut self) {
        for e in &mut self.elements {
            e.pending = Pending::default();
            e.ready = VecDeque::new();
            e.reception = Reception::SeekingAud;
        }
        self.observations.reset();
        self.order = DecodeOrder::default();
        self.assembler.reset();
        self.pes_clock = Default::default();
        self.last_config = None;
        self.dci = None;
        self.base_pps.clear();
        self.recovering = true;
        self.tail = SegmentTail::Open;
    }

    fn begin(&mut self, index: usize, clock: &mut TsClockUnwrapper) -> Result<()> {
        let layered = self.elements.len() > 1;
        let e = &mut self.elements[index];
        let header = &e.pending.pes[0].source.header;
        if !layered {
            // After an ordinary picture has been emitted, a nominal
            // DTS before the preroll window already contradicts decode
            // order. Otherwise the initial BP may still explain the lead.
            let preroll = match &self.last_config {
                Some(previous) if !previous.has_low_delay_hrd() => Preroll::CheckNow,
                _ => Preroll::AwaitHrd,
            };
            e.pending.time = Time::from_header(header, clock, preroll)?;
        } else if let Some(pts) = header.pts {
            let stamp = header.dts.unwrap_or(pts);
            let dts = self.order.extend(stamp.get());
            self.order.first.get_or_insert(dts);
            // Do not anchor to an early-arriving enhancement PID. Reserve
            // the base's epoch for interleaved audio before a slow subset
            // supplies its first head, without committing a picture yet.
            if index == 0 && clock.origin_ticks().is_none() {
                clock.unwrap_abs_ticks_unanchored(
                    if signed_mod33_diff(pts.get(), stamp.get()) < 0 {
                        pts
                    } else {
                        stamp
                    },
                );
            }
            if self.order.committed.is_some_and(|last| dts <= last)
                || e.ready.back().is_some_and(|au| au.dts() >= dts)
            {
                return Err(e.unsupported("VVC decode timestamp did not advance"));
            }
            e.pending.time = Time::Queued(dts);
        }
        Ok(())
    }

    pub(super) fn push(
        &mut self,
        pid: Pid,
        pes: PesBuffer,
        config: &MpegTsDemuxConfig,
        mut out: VvcOutput<'_>,
    ) -> Result<()> {
        let index = self
            .elements
            .iter()
            .position(|e| e.pid() == pid)
            .expect("selected VVC program owns each associated PID");
        if self.elements[index].append(pes)? {
            self.begin(index, out.clock)?;
        }
        if self.elements[index].reception == Reception::SeekingAud {
            return self.elements[index].check_pending_budget(config);
        }
        while let Some(len) = self.elements[index].pending.boundary(pid)? {
            let (au, same_first_pes) = self.elements[index].pending.take(len);
            self.queue(index, au, config, &mut out)?;
            // Commit a valid delimited prefix even when the next PES has
            // a bad timestamp. Never reuse the first AU's PES timestamp.
            self.drain(Drain::Live, &mut out)?;
            if !same_first_pes {
                self.begin(index, out.clock)?;
            }
        }
        self.elements[index].check_pending_budget(config)?;
        self.complete_segment_eos(index, config)?;
        self.drain(Drain::Live, &mut out)?;
        self.check_queue_budget(index, config)
    }

    fn complete_segment_eos(&mut self, index: usize, config: &MpegTsDemuxConfig) -> Result<()> {
        let e = &mut self.elements[index];
        if !matches!(e.pending.time, Time::Missing) || !e.pending.only_eob() {
            return Ok(());
        }
        if let Some(au) = e.ready.back()
            && au.terminal == Some(VvcNaluType::EosNut)
        {
            // This EOS has not yet been delivered. Retain every PES and
            // packet slice of the continuation on the original picture.
            let len = e.pending.bytes.len();
            let packets = e.pending.packet_seqs.len();
            e.check_budget(au.bytes.len() + len, au.packet_seqs.len() + packets, config)?;
            self.order.bytes += len;
            self.order.packets += packets;
            let (suffix, _) = e.pending.take(len);
            e.ready.back_mut().expect("queued EOS").append_eob(suffix);
        } else if e.ready.is_empty() && self.tail == SegmentTail::Eos(e.pid()) {
            // The previous frame is immutable. This is its legal terminal
            // suffix, never a new picture requiring a new timestamp.
            e.pending = Pending::default();
            self.tail = SegmentTail::LateEob;
        }
        Ok(())
    }

    fn queue(
        &mut self,
        index: usize,
        au: RawAu,
        config: &MpegTsDemuxConfig,
        out: &mut VvcOutput<'_>,
    ) -> Result<()> {
        let e = &self.elements[index];
        e.check_budget(au.bytes.len(), au.packet_seqs.len(), config)?;
        if self.elements.len() == 1 {
            self.emit(index, au, Proof::Ordered, out)?;
            self.order.waiting_for_head = None;
        } else {
            if !matches!(au.time, Time::Queued(_)) {
                return Err(e.unsupported("no timestamp for the start of this access unit"));
            }
            self.order.bytes += au.bytes.len();
            self.order.packets += au.packet_seqs.len();
            self.elements[index].ready.push_back(au);
        }
        Ok(())
    }

    fn check_queue_budget(&self, index: usize, config: &MpegTsDemuxConfig) -> Result<()> {
        if self.order.packets > config.max_pes_packets {
            return Err(Error::PesPacketBudgetExceeded {
                pid: self.elements[index].pid().get(),
                packets: self.order.packets,
                max_packets: config.max_pes_packets,
            });
        }
        Ok(())
    }

    // H.266 V4 §§7.4.2.4.3 and 7.4.3.12: EOB ends the entire bitstream
    // in decoding order, not just its physical PID. At a hard boundary
    // it can therefore delimit an earlier subset's last picture. An HLS
    // segment alone cannot prove that all earlier PIDs have arrived.
    pub(super) fn has_final_eob(&self, active_pes: &HashMap<u16, PesBuffer>) -> bool {
        let mut eob = None;
        let mut other = None;
        for e in &self.elements {
            if active_pes.contains_key(&e.pid().get()) {
                return false;
            }
            let p = &e.pending;
            let (dts, terminal) = if p.bytes.is_empty() {
                // A previous segment may already have queued the EOB,
                // waiting for the final AU on an earlier temporal PID.
                let Some(au) = e.ready.back() else { continue };
                (au.dts(), au.terminal == Some(VvcNaluType::EobNut))
            } else {
                if e.reception == Reception::SeekingAud || !p.saw_aud || !p.saw_vcl {
                    return false;
                }
                let dts = match p.time {
                    Time::Missing => return false,
                    Time::Queued(dts) => dts,
                    // Only a single-PID stream resolves time immediately.
                    Time::Absolute { .. } => 0,
                };
                (
                    dts,
                    p.terminal_at(p.bytes.len()) == Some(VvcNaluType::EobNut),
                )
            };
            if terminal {
                if eob.replace(dts).is_some() {
                    return false;
                }
            } else {
                other = Some(other.map_or(dts, |last: i128| last.max(dts)));
            }
        }
        eob.is_some_and(|end| other.is_none_or(|last| last < end))
    }

    pub(super) fn finish(
        &mut self,
        boundary: Boundary,
        config: &MpegTsDemuxConfig,
        mut out: VvcOutput<'_>,
    ) -> Result<()> {
        let boundary = if boundary == Boundary::Timeline && self.has_final_eob(out.active_pes) {
            Boundary::Eof
        } else {
            boundary
        };
        for index in 0..self.elements.len() {
            let e = &mut self.elements[index];
            if e.can_finish(boundary) {
                let (au, _) = e.pending.take(e.pending.bytes.len());
                self.queue(index, au, config, &mut out)?;
            } else if boundary == Boundary::Eof && e.reception == Reception::SeekingAud {
                e.pending = Pending::default();
            }
        }
        let mode = match boundary {
            Boundary::Part | Boundary::Segment => Drain::Live,
            Boundary::Timeline | Boundary::Eof => Drain::End,
        };
        self.drain(mode, &mut out)?;
        if !matches!(boundary, Boundary::Part | Boundary::Segment) {
            // Only after every temporal PID has drained can we decide
            // whether the last CVS inherited its predecessor's OPI.
            let pid = self.pid().get();
            self.assembler
                .finish()
                .ctx(Error::DecodeVideoAccessUnit, |e| {
                    frame!("mpegts.vvc.finish_sequence", pid).with_reason(e.diagnostic())
                })?;
        }
        self.check_queue_budget(0, config)
    }

    pub(super) fn forget_pcr(&mut self) {
        self.order.pcr = None;
    }

    pub(super) fn advance_pcr(&mut self, pcr: Pcr, mut out: VvcOutput<'_>) -> Result<()> {
        // A subsequent AUD can delimit a picture whose DTS has already
        // passed. Keep the extended bound until the clock source changes.
        let ticks = self.order.extend(pcr.base);
        self.order.first.get_or_insert(ticks);
        self.order.pcr = Some(ticks);
        self.drain(Drain::Pcr, &mut out)
    }

    fn drain(&mut self, mode: Drain, out: &mut VvcOutput<'_>) -> Result<()> {
        loop {
            // Only an actual selected PCR, after processing its TS packet,
            // may probe an open PES. A segment boundary or a previous PCR
            // observed before this PES began is insufficient.
            let head = |e: &Elementary| {
                let open = if matches!(mode, Drain::Pcr) && self.last_config.is_some() {
                    out.active_pes.get(&e.pid().get())
                } else {
                    None
                };
                e.head(self.order.pcr, open)
            };
            let Some((dts, index, kind)) = self
                .elements
                .iter()
                .enumerate()
                .filter_map(|(i, e)| head(e).map(|(time, kind)| (time, i, kind)))
                .min_by_key(|&(time, i, _)| (time, i))
            else {
                return Ok(());
            };
            let selected = &self.elements[index];
            let pid = selected.pid().get();
            let mut proof = if kind != Head::Ready {
                // §§2.23.2–3 require all bytes at DTS even when no later
                // picture has arrived. Probe before committing: low-delay
                // HRD can still allow a late continuation.
                let Some(ticks) = self.order.pcr.filter(|&t| t >= dts) else {
                    return Ok(());
                };
                if matches!(mode, Drain::End) {
                    return Ok(());
                }
                if matches!(kind, Head::Pending(_)) {
                    // A PUSI closes an unbounded PES, but the new PES can
                    // continue its picture. A later timed AUD at byte zero
                    // rules out a continuation even for two such PESs.
                    let delimited = match out.active_pes.get(&pid) {
                        Some(pes) => {
                            matches!(mode, Drain::Pcr)
                                && selected
                                    .unbounded_aud(pes, ticks)
                                    .is_some_and(|next| next > dts)
                        }
                        None => selected.pending.ends_at_declared_length(),
                    };
                    if !delimited || !selected.pending.can_probe_tail() {
                        return Ok(());
                    }
                } else if self.order.committed.is_some_and(|last| dts <= last) {
                    return Ok(());
                }
                Proof::ClockTail
            } else {
                Proof::Ordered
            };
            for (i, e) in self.elements.iter().enumerate() {
                if i == index {
                    continue;
                }
                // A confirmed AUD and its PES timestamp can bound the next
                // AU without assuming that its final NAL is complete.
                let other = if let Some((time, other)) = head(e) {
                    if matches!(other, Head::Unbounded(_)) && proof == Proof::Ordered {
                        if self.order.pcr.is_none_or(|ticks| ticks < dts) {
                            return Ok(());
                        }
                        proof = Proof::Clock;
                    }
                    time
                } else if !e.pending.bytes.is_empty() {
                    return Ok(());
                } else {
                    match mode {
                        Drain::End => continue,
                        Drain::Live | Drain::Pcr
                            if self.order.pcr.is_some_and(|ticks| ticks >= dts)
                                && !out.active_pes.contains_key(&e.pid().get()) =>
                        {
                            if proof == Proof::Ordered {
                                proof = Proof::Clock;
                            }
                            continue;
                        }
                        _ => return Ok(()),
                    }
                };
                if other == dts {
                    return Err(e.unsupported("duplicate DTS across VVC elementary streams"));
                }
            }
            let key = (dts, kind);
            if proof != Proof::Ordered
                && ((self.last_config.is_none() && index != 0)
                    || self.order.waiting_for_head == Some(key))
            {
                // A missing first base AU has not established its HRD yet.
                return Ok(());
            }
            let e = &mut self.elements[index];
            let au = match kind {
                Head::Ready => e.ready.pop_front().expect("selected head"),
                Head::Pending(_) => e.pending.take_for_probe(),
                Head::Unbounded(_) => {
                    RawAu::take_unbounded(out.active_pes.get_mut(&pid).expect("selected PES"), dts)
                }
            };
            let bytes = au.bytes.len();
            let packets = au.packet_seqs.len();
            if let Some(deferred) = self.emit(index, au, proof, out)? {
                let e = &mut self.elements[index];
                match kind {
                    Head::Ready => e.ready.push_front(deferred),
                    Head::Pending(_) => e.pending.restore_probe(deferred),
                    Head::Unbounded(_) => deferred
                        .restore_unbounded(out.active_pes.get_mut(&pid).expect("selected PES")),
                }
                self.order.waiting_for_head = Some(key);
                return Ok(());
            }
            self.order.waiting_for_head = None;
            self.order.committed = Some(dts);
            match kind {
                Head::Ready => {
                    self.order.bytes -= bytes;
                    self.order.packets -= packets;
                }
                Head::Pending(_) => self.elements[index].pending = Pending::default(),
                Head::Unbounded(_) => {
                    out.active_pes.remove(&pid);
                    self.elements[index].reception = Reception::AwaitingPusi;
                }
            }
        }
    }

    // Returning the raw AU defers an unproven clock boundary. No decoder,
    // timestamp, partial bytes or packet sources have been committed.
    fn emit(
        &mut self,
        index: usize,
        raw: RawAu,
        proof: Proof,
        out: &mut VvcOutput<'_>,
    ) -> Result<Option<RawAu>> {
        let pid = self.pid();
        let e = &self.elements[index];
        let physical_pid = e.pid();
        if self.tail == SegmentTail::LateEob {
            return Err(e.unsupported("NAL after end of bitstream"));
        }
        let Some(&seq) = raw.packet_seqs.first() else {
            return Err(e.unsupported("missing source for a VVC access unit"));
        };
        let stream = VvcAnnexB::decode_exact(raw.bytes.clone());
        if stream.is_err() && proof == Proof::ClockTail {
            return Ok(Some(raw));
        }
        let stream = stream.ctx(Error::DecodeVideoAccessUnit, |e| {
            frame!(
                "mpegts.vvc.annex_b",
                pid = physical_pid.get(),
                packet_seq = seq
            )
            .with_reason(e.diagnostic())
        })?;
        let eos = stream.units().last().filter(|u| {
            !u.nal.must_discard() && u.nal.header().nal_unit_type == VvcNaluType::EosNut
        });
        // Zeroes following EOS may still start its optional EOB in the
        // next fragment. Keep the prefix attached to this picture.
        if proof == Proof::ClockTail && eos.is_some_and(|u| u.packet.end != u.nal_range.end) {
            return Ok(Some(raw));
        }
        if self.recovering
            && (index != 0
                || !stream
                    .units()
                    .iter()
                    .any(|u| !u.nal.must_discard() && u.nal.header().nal_unit_type.is_idr()))
        {
            return Ok((proof == Proof::ClockTail).then_some(raw));
        }
        let skip = match e.redundant_prefix(stream.units()) {
            Err(_) if proof == Proof::ClockTail => return Ok(Some(raw)),
            skip => skip?,
        };
        let units = &stream.units()[skip..];
        // Transport errors identify the physical PID. Check its DCI while
        // staging this AU, before the codec enforces the bitstream rule.
        // A speculative PCR probe borrows the bytes and commits nothing.
        let mut dci = self.dci.as_ref().map(|(payload, value)| (payload, value));
        let unit = if proof != Proof::Ordered {
            // An earlier AU could still supply a required parameter set
            // under low-delay HRD. Probe a transactional assembler clone
            // before committing either an error or a new picture.
            let mut probe = self.assembler.clone();
            match e.assemble(&mut probe, units, seq, &mut dci) {
                Ok(unit) if pcr_proves_order(unit.config()) => {
                    self.assembler = probe;
                    unit
                }
                _ => return Ok(Some(raw)),
            }
        } else {
            e.assemble(&mut self.assembler, units, seq, &mut dci)?
        };
        if self.recovering && !unit.can_start_stream() {
            self.assembler.reset();
            return Ok(None);
        }
        self.observations
            .observe(physical_pid, unit.temporal_id())
            .map_err(|err| match err {
                MpegTsFormatError::InvalidVvcProgram { reason, .. } => e.unsupported(reason),
                other => other.into(),
            })?;
        let declarations = &raw.pes[0].declarations;
        for declaration in declarations.iter() {
            e.check_declaration(&unit, declaration, &mut self.observations)?;
        }
        if let Some((payload, dci)) = dci {
            for member in declarations.iter() {
                check_dci(member, dci)?;
            }
            if self.dci.is_none() {
                self.dci = Some((Bytes::copy_from_slice(payload), dci.clone()));
            }
        }
        if self.elements.len() > 1 {
            self.check_base_sets(index, &unit)?;
        }
        self.tail = if eos.is_some() {
            SegmentTail::Eos(physical_pid)
        } else {
            SegmentTail::Open
        };
        let time = match raw.time {
            Time::Queued(_) => {
                Time::from_header(&raw.pes[0].source.header, out.clock, Preroll::AwaitHrd)?
            }
            other => other,
        };
        let Time::Absolute { dts, pts } = time else {
            return Err(
                self.elements[index].unsupported("no timestamp for the start of this access unit")
            );
        };
        let header = &raw.pes[0].source.header;
        let raw_pts = header
            .pts
            .expect("present AU time comes from the first PES");
        // Consume the nominal PES schedule even for pictures that the
        // media timeline suppresses. A skipped AU can carry the only BP,
        // and its bytes still determine subsequent CPB arrival times.
        let late = self
            .pes_clock
            .demux(&unit, header.dts.unwrap_or(raw_pts), raw_pts)
            .map_err(|reason| self.elements[index].unsupported(reason))?;
        let Some((dts_ns, pts_ns)) = out.clock.video_time_after(dts, pts, late)? else {
            return Ok(None);
        };
        let origin = out.clock.origin_ticks().expect("unwrapped AU time");
        let relative = |value: i128| {
            u64::try_from((value - origin).max(0)).map_err(|_| Error::TimestampOutOfRange)
        };
        let pts_ticks_rel = relative(pts)?;
        let dts_ticks_rel = relative(dts)?;
        let after_discontinuity = std::mem::take(&mut self.recovering);
        let pes_header_ref = raw
            .pes
            .first()
            .and_then(|p| p.source.header_slices.first())
            .cloned();
        if self.last_config.as_ref() != Some(unit.config()) {
            self.last_config = Some(unit.config().clone());
            *out.generation += 1;
            (out.emit)(DemuxedFrame {
                frame: MediaFrame::VideoConfig {
                    timestamp_nano: dts_ns,
                    config: Box::new(VideoConfig::from(unit.config().clone())),
                    layer_id: None,
                },
                pid,
                physical_pid,
                vvc_config_generation: Some(*out.generation),
                pts_ticks_rel,
                dts_ticks_rel,
                video_config_packet: None,
                is_inband_config: true,
                packet_seqs: raw.packet_seqs.clone(),
                pes_header_ref: pes_header_ref.clone(),
                payload_slices: Vec::new(),
                framed_slices: Vec::new(),
                vvc_source: None,
                after_discontinuity,
                is_synthesized_config: true,
            });
        }
        let mut logical = 0..;
        let nals = stream
            .units()
            .iter()
            .enumerate()
            .map(|(i, u)| VvcNalSource {
                packet: u.packet.clone(),
                nal_range: u.nal_range.clone(),
                unit_index: if i >= skip && !u.nal.must_discard() {
                    logical.next()
                } else {
                    None
                },
            })
            .collect();
        let frame_type = if unit.can_start_stream() {
            FrameType::KeyFrame
        } else {
            FrameType::CodedFrames
        };
        (out.emit)(DemuxedFrame {
            frame: MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VVC,
                    frame_type,
                    MediaFrameTimestamp::new(pts_ns, dts_ns),
                ),
                payload: VideoFrameUnit::Vvc {
                    unit: Box::new(unit),
                },
            },
            pid,
            physical_pid,
            vvc_config_generation: Some(*out.generation),
            pts_ticks_rel,
            dts_ticks_rel,
            video_config_packet: None,
            is_inband_config: false,
            packet_seqs: raw.packet_seqs,
            pes_header_ref,
            payload_slices: raw.slices.clone(),
            framed_slices: raw.slices,
            vvc_source: Some(Box::new(VvcAccessUnitSource {
                pes: raw.pes.into_iter().map(|part| part.source).collect(),
                nals,
            })),
            after_discontinuity,
            is_synthesized_config: false,
        });
        Ok(None)
    }

    fn check_base_sets(&mut self, index: usize, unit: &VvcAccessUnit) -> Result<()> {
        let e = &self.elements[index];
        if !unit.config().is_independent_layer()
            || self
                .last_config
                .as_ref()
                .is_some_and(|cfg| cfg.layer_id() != unit.layer_id())
        {
            return Err(e.unsupported("VVC temporal aggregation requires one independent layer"));
        }
        if index == 0 {
            for (nal, ()) in unit.units() {
                if let VvcSyntax::Pps(pps) = nal.syntax() {
                    let slot = pps.pps_pic_parameter_set_id;
                    if self.base_pps.get(&slot) == Some(nal.payload()) {
                        continue;
                    }
                    self.base_pps.remove(&slot);
                    let total =
                        self.base_pps.values().map(Bytes::len).sum::<usize>() + nal.payload().len();
                    if total > VvcConfig::MAX_PARAMETER_BYTES {
                        return Err(
                            e.unsupported("VVC base PPS history exceeds the parameter budget")
                        );
                    }
                    // The active snapshot is already detached from PES storage.
                    let bytes = if nal == unit.config().pps() {
                        unit.config().pps().payload().clone()
                    } else {
                        Bytes::copy_from_slice(nal.payload())
                    };
                    self.base_pps.insert(slot, bytes);
                }
            }
        }
        let pps = unit.config().pps();
        if pps.parameter_set_id().and_then(|id| self.base_pps.get(&id)) != Some(pps.payload()) {
            return Err(e.unsupported("active VVC picture parameter set missing on the base PID"));
        }
        Ok(())
    }
}

// H.222.0 V9 §2.23.3 normally prohibits any AU bytes arriving after
// decoding time. Low-delay HRD explicitly allows underflow, so in that
// case wait for a real head on every PID or a complete end of input.
fn pcr_proves_order(config: &VvcConfig) -> bool {
    !config.has_low_delay_hrd()
}

// H.222.0 V9 §2.6.130 applies the DCI to the complete representation,
// including PIDs which never carry a DCI NAL themselves. An individual
// SPS can signal a lower level or a subset profile.
fn check_dci(stream: &PmtStream, dci: &VvcDci) -> Result<()> {
    for descriptor in &stream.descriptors {
        if let TsDescriptor::VvcVideo(video) = descriptor
            && !dci.profile_tier_levels.iter().any(|ptl| {
                ptl.general_profile_idc == video.profile_idc
                    && ptl.general_tier_flag == video.tier_flag
                    && ptl.general_sub_profile_idc == video.sub_profile_idc
                    && ptl.ptl_frame_only_constraint_flag == video.frame_only_constraint_flag
                    && ptl.general_level_idc == video.level_idc
            })
        {
            return Err(Error::UnsupportedVvc {
                pid: stream.elementary_pid.get(),
                reason: "VVC video descriptor conflicts with DCI",
            });
        }
    }
    Ok(())
}

impl Elementary {
    fn check_declaration(
        &self,
        unit: &VvcAccessUnit,
        declaration: &PmtStream,
        observations: &mut VvcTemporalObservations,
    ) -> Result<()> {
        for descriptor in &declaration.descriptors {
            let video = match descriptor {
                TsDescriptor::VvcVideo(video) if declaration.elementary_pid == self.pid() => video,
                TsDescriptor::VvcTimingAndHrd(hrd) => {
                    // H.222.0 §§2.1.162, 2.6.132 apply this descriptor to the
                    // entire representation, including its lower sublayers.
                    let check = if hrd.hrd_management_valid_flag && !unit.has_nal_hrd_timing() {
                        Err(self.unsupported(
                            "PMT requires in-band VVC NAL HRD buffering period and picture timing",
                        ))
                    } else if let Some(info) = hrd.picture_and_timing_info {
                        self.check_timing(unit.config(), info)
                    } else {
                        Ok(())
                    };
                    if let Err(err) = check {
                        observations
                            .exclude_from_representation(
                                declaration.elementary_pid,
                                unit.temporal_id(),
                            )
                            .map_err(|_| err)?;
                    }
                    continue;
                }
                _ => continue,
            };
            if video.video_properties.hdr_wcg_idc() == VvcHdrWcg::HdrWcg
                && unit
                    .config()
                    .sequence()
                    .prefix
                    .sample_format
                    .is_some_and(|s| s.sps_bitdepth_minus8 < 2)
            {
                return Err(self.unsupported(
                    "HDR/WCG signalling requires at least ten coded bits per sample",
                ));
            }
        }
        Ok(())
    }

    fn check_timing(&self, cfg: &VvcConfig, info: VvcTimingInfo) -> Result<()> {
        let Some(hrd) = cfg.general_timing_hrd() else {
            return Ok(());
        };
        // H.222.0 V9 §2.6.132. Compare the rational clock exactly, including
        // non-reduced N/K pairs. Both products fit in 64 bits.
        let scale = u64::from(hrd.time_scale);
        let agrees = match info.clock {
            VvcClock::Khz90 => scale == mpeg2_formats::TIMESCALE,
            VvcClock::Explicit(ratio) => {
                scale * u64::from(ratio.k.get()) == PCR_TIMESCALE * u64::from(ratio.n.get())
            }
        };
        if !agrees {
            return Err(self.unsupported("PMT VVC clock conflicts with active time_scale"));
        }
        if info.num_units_in_tick.get() != hrd.num_units_in_tick {
            return Err(self.unsupported("PMT VVC timing conflicts with active num_units_in_tick"));
        }
        Ok(())
    }

    fn assemble<'a>(
        &self,
        assembler: &mut VvcAccessUnitAssembler,
        units: &'a [VvcAnnexBUnit],
        seq: u64,
        dci: &mut Option<(&'a Bytes, &'a VvcDci)>,
    ) -> Result<VvcAccessUnit> {
        let pid = self.pid().get();
        for u in units {
            if !u.nal.must_discard()
                && let VvcSyntax::Dci(value) = u.nal.syntax()
            {
                match *dci {
                    Some((previous, _)) if previous != u.nal.payload() => {
                        return Err(self.unsupported("VVC DCI changed within a bitstream"));
                    }
                    None if u.nal.encoded_len() > VvcConfig::MAX_PARAMETER_BYTES => {
                        return Err(self.unsupported("VVC DCI exceeds the parameter-set budget"));
                    }
                    None => *dci = Some((u.nal.payload(), value)),
                    Some(_) => {}
                }
            }
            if assembler
                .push(u.nal.clone(), ())
                .ctx(Error::DecodeVideoAccessUnit, |e| {
                    frame!(
                        "mpegts.vvc.assemble",
                        pid,
                        packet_seq = seq,
                        offset = u.nal_range.start
                    )
                    .with_reason(e.diagnostic())
                })?
                .is_some()
            {
                return Err(self.unsupported("missing AUD at an access unit boundary"));
            }
        }
        assembler
            .finish_access_unit()
            .ctx(Error::DecodeVideoAccessUnit, |e| {
                frame!("mpegts.vvc.finish", pid, packet_seq = seq).with_reason(e.diagnostic())
            })?
            .ok_or_else(|| self.unsupported("empty access unit"))
    }

    // FFmpeg may prepend a generic AUD plus copies of the active PS to an
    // Annex B input that already contains its own AUD. Accept only a verified
    // redundant prefix, retaining every physical occurrence in vvc_source.
    fn redundant_prefix(&self, units: &[VvcAnnexBUnit]) -> Result<usize> {
        let Some(first) = units.first() else {
            return Err(self.unsupported("empty access unit"));
        };
        let VvcSyntax::Aud(outer) = first.nal.syntax() else {
            return Err(self.unsupported("VVC in MPEG-TS requires a leading AUD"));
        };
        let Some(index) = units
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, u)| matches!(u.nal.syntax(), VvcSyntax::Aud(_)).then_some(i))
        else {
            return Ok(0);
        };
        let VvcSyntax::Aud(inner) = units[index].nal.syntax() else {
            unreachable!()
        };
        let ps = &units[1..index];
        let copies = &units[index + 1..];
        let redundant = outer.aud_pic_type == VvcAudPicType::BOrPOrI
            && first.nal.header() == units[index].nal.header()
            && outer.aud_irap_or_gdr_flag == inner.aud_irap_or_gdr_flag
            && copies.len() >= ps.len()
            && ps.iter().zip(copies).all(|(a, b)| {
                matches!(
                    a.nal.header().nal_unit_type,
                    VvcNaluType::VpsNut | VvcNaluType::SpsNut | VvcNaluType::PpsNut
                ) && a.nal == b.nal
            });
        if !redundant {
            return Err(self.unsupported("conflicting access unit delimiters or parameter sets"));
        }
        Ok(index)
    }
}
