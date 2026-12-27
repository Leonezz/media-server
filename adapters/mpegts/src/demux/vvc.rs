//! H.222.0 V9 §§2.4.3.7 and 2.23.1. An AUD starts each transported AU.
//! A PES can end inside a start code, header or slice. Its timestamp applies
//! only to the first AU commencing in its payload.

use std::ops::Range;

use bytes::{Bytes, BytesMut};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_vvc::{
    VvcAccessUnit, VvcAccessUnitAssembler, VvcAnnexB, VvcAnnexBUnit, VvcAudPicType, VvcConfig,
    VvcNaluHeader, VvcNaluType, VvcSyntax,
};
use media_core::MediaFrame;
use mpegts_formats::{
    PesHeader, Pid, PmtSection, PmtStream, TsDescriptor, VvcClock, VvcHdrWcg, VvcTimingInfo,
    stream_id_is_video, stream_type,
};
use smallvec::SmallVec;
use wire_codec::{WireDecode, nalu::find_annexb_nalu_ranges};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{
    Boundary, DemuxedFrame, MpegTsDemuxConfig, PacketSliceRef, PesBuffer, PesState, StreamCodec,
    TrackedSliceMap,
};
use crate::{
    MpegTsAdapterError as Error, MpegTsAdapterResult as Result, PCR_TIMESCALE, TS_TIMESCALE,
    TsClockUnwrapper,
};

/// Complete physical evidence for a VVC video frame, before removing redundant prefixes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcAccessUnitSource {
    /// In elementary byte order. An individual PES may also contain part of an adjacent AU.
    pub pes: Vec<VvcPesSource>,
    /// Every physical NAL, including delimiters or parameter sets omitted from the logical AU.
    pub nals: Vec<VvcNalSource>,
}

/// A contiguous part of an AU carried by a single PES packet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcPesSource {
    pub header: PesHeader,
    /// Includes header bytes in continuation TS packets.
    pub header_slices: Vec<PacketSliceRef>,
    /// Coordinates in the concatenated `DemuxedFrame::framed_slices`.
    pub au_range: Range<usize>,
    /// Corresponding coordinates in the original PES payload (excluding its header).
    pub pes_range: Range<usize>,
}

/// Both byte ranges address the concatenated `DemuxedFrame::framed_slices`.
/// Use `sub_slices_in_payload` to map either one to the original TS packets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcNalSource {
    /// Annex B start code, NAL and trailing zero bytes.
    pub packet: Range<usize>,
    /// Header and EBSP without Annex B framing.
    pub nal_range: Range<usize>,
    /// Index in `VvcAccessUnit::units()`, absent for a verified redundant transport prefix.
    pub unit_index: Option<usize>,
}

#[derive(Default)]
struct Pending {
    bytes: BytesMut,
    map: TrackedSliceMap,
    pes: Vec<VvcPesSource>,
    packet_seqs: SmallVec<[u64; 8]>,
    scan: usize,
    saw_vcl: bool,
    terminal_end: Option<usize>,
    time: Time,
}

#[derive(Default)]
enum Time {
    #[default]
    Missing,
    Preroll,
    Present {
        pts_ns: u64,
        dts_ns: u64,
        pts_ticks_rel: u64,
        dts_ticks_rel: u64,
    },
}

impl Time {
    fn from_header(header: &PesHeader, clock: &mut TsClockUnwrapper) -> Result<Self> {
        let Some(pts) = header.pts else {
            return Ok(Self::Missing);
        };
        let Some((dts, pts, dts_ns, pts_ns)) = clock.unwrap_pts_dts_opt(pts, header.dts)? else {
            return Ok(Self::Preroll);
        };
        let origin = clock.origin_ticks().unwrap_or(dts);
        let relative = |value: i128| {
            u64::try_from((value - origin).max(0)).map_err(|_| Error::TimestampOutOfRange)
        };
        Ok(Self::Present {
            pts_ns,
            dts_ns,
            pts_ticks_rel: relative(pts)?,
            dts_ticks_rel: relative(dts)?,
        })
    }
}

struct RawAu {
    bytes: Bytes,
    pes: Vec<VvcPesSource>,
    slices: Vec<PacketSliceRef>,
    packet_seqs: SmallVec<[u64; 8]>,
    time: Time,
}

fn packet_ids(pes: &[VvcPesSource], slices: &[PacketSliceRef]) -> SmallVec<[u64; 8]> {
    let mut ids: SmallVec<[u64; 8]> = pes
        .iter()
        .flat_map(|p| &p.header_slices)
        .chain(slices)
        .map(|s| s.packet_seq)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

impl Pending {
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
            let kind = VvcNaluHeader::from_prefix(&self.bytes[header..])
                .ctx(Error::DecodeVideoAccessUnit, |e| {
                    frame!("mpegts.vvc.nal_header", pid = pid.get(), offset = header)
                        .with_reason(e.diagnostic())
                })?
                .nal_unit_type;
            if kind == VvcNaluType::AudNut && self.saw_vcl {
                return Ok(Some(start));
            }
            self.saw_vcl |= kind.is_vcl();
            self.scan = header + VvcNaluHeader::LEN;
            self.terminal_end =
                matches!(kind, VvcNaluType::EosNut | VvcNaluType::EobNut).then_some(self.scan);
        }
        // Only the final three bytes can start an as-yet incomplete prefix.
        self.scan = self.scan.max(
            self.bytes
                .len()
                .saturating_sub(VvcAnnexB::START_CODE_WITH_ZERO_BYTE_LEN - 1),
        );
        Ok(None)
    }

    /// The second result says whether the following AU begins in the same
    /// PES as this one, whose only timestamp has therefore been consumed.
    fn take(&mut self, len: usize) -> (RawAu, bool) {
        let bytes = self.bytes.split_to(len).freeze();
        let slices = self.map.sub_slices(0..len);
        self.map.drain_prefix(len);
        let mut pes = std::mem::take(&mut self.pes);
        let split = pes.partition_point(|p| p.au_range.start < len);
        self.pes = pes.split_off(split);
        let mut same_first_pes = false;
        if let Some(last) = pes.last_mut()
            && last.au_range.end > len
        {
            let mut rest = last.clone();
            rest.pes_range.start += len - last.au_range.start;
            rest.au_range.start = len;
            last.au_range.end = len;
            last.pes_range.end = rest.pes_range.start;
            self.pes.insert(0, rest);
            same_first_pes = split == 1;
        }
        for part in &mut self.pes {
            part.au_range.start -= len;
            part.au_range.end -= len;
        }
        let time = std::mem::take(&mut self.time);
        self.scan = 0;
        self.saw_vcl = false;
        self.terminal_end = None;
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
            },
            same_first_pes,
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recovery {
    Normal,
    Remapped,
    SeekingAud,
    AwaitingIdr,
}

pub(super) struct VvcStream {
    declaration: PmtStream,
    pending: Pending,
    assembler: VvcAccessUnitAssembler,
    last_config: Option<VvcConfig>,
    recovery: Recovery,
}

impl VvcStream {
    pub(super) fn select(pmt_pid: Pid, section: &PmtSection) -> Result<Option<&PmtStream>> {
        let mut selected = None;
        let mut video_count = 0;
        for stream in &section.streams {
            if stream.stream_type == stream_type::VVC_TEMPORAL_SUBSET {
                return Err(Error::UnsupportedVvc {
                    pid: stream.elementary_pid.get(),
                    reason: "0x34 temporal video subset requires multi-PID aggregation",
                });
            }
            if StreamCodec::from_pmt_stream(stream).is_some_and(StreamCodec::is_video) {
                video_count += 1;
            }
            if stream.stream_type == stream_type::VVC {
                selected = Some(stream);
            }
        }
        if let Some(stream) = selected
            && (!stream.elementary_pid.is_assignable()
                || stream.elementary_pid == pmt_pid
                || video_count != 1
                || section
                    .streams
                    .iter()
                    .filter(|s| s.elementary_pid == stream.elementary_pid)
                    .count()
                    != 1)
        {
            return Err(Error::UnsupportedVvc {
                pid: stream.elementary_pid.get(),
                reason: "a single VVC elementary stream with a dedicated PID is required",
            });
        }
        Ok(selected)
    }

    pub(super) fn new(declaration: &PmtStream, remapped: bool) -> Self {
        Self {
            declaration: declaration.clone(),
            pending: Pending::default(),
            assembler: VvcAccessUnitAssembler::default(),
            last_config: None,
            recovery: if remapped {
                Recovery::Remapped
            } else {
                Recovery::Normal
            },
        }
    }

    pub(super) fn matches(&self, declaration: &PmtStream) -> bool {
        &self.declaration == declaration
    }

    pub(super) fn pid(&self) -> Pid {
        self.declaration.elementary_pid
    }
    pub(super) fn buffered_len(&self) -> usize {
        self.pending.bytes.len()
    }

    pub(super) fn pending_packet_seqs(&self) -> impl Iterator<Item = u64> + '_ {
        self.pending.packet_seqs.iter().copied()
    }

    pub(super) fn is_recovering(&self) -> bool {
        matches!(self.recovery, Recovery::SeekingAud | Recovery::AwaitingIdr)
    }

    /// A terminal NAL has an empty payload. Only an explicit timeline end
    /// can close an unbounded PES here. The full grammar and assembler
    /// still validate the picture before it is committed.
    pub(super) fn can_finish(&self, boundary: Boundary) -> bool {
        if boundary == Boundary::Eof {
            return true;
        }
        let p = &self.pending;
        p.saw_vcl
            && p.terminal_end
                .is_some_and(|end| p.bytes[end..].iter().all(|&b| b == 0))
            && (boundary == Boundary::Timeline
                || p.pes
                    .last()
                    .is_some_and(|last| last.header.payload_len() == Some(last.pes_range.end)))
    }

    pub(super) fn discard(&mut self) {
        self.pending = Pending::default();
        self.assembler.reset();
        self.last_config = None;
        self.recovery = Recovery::SeekingAud;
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

    pub(super) fn push(
        &mut self,
        pes: PesBuffer,
        config: &MpegTsDemuxConfig,
        clock: &mut TsClockUnwrapper,
        emit: &mut impl FnMut(DemuxedFrame),
    ) -> Result<()> {
        self.append(pes, config, clock, emit)
            .inspect_err(|_| self.discard())
    }

    fn append(
        &mut self,
        pes: PesBuffer,
        config: &MpegTsDemuxConfig,
        clock: &mut TsClockUnwrapper,
        emit: &mut impl FnMut(DemuxedFrame),
    ) -> Result<()> {
        let PesState::Body { header, .. } = pes.state else {
            unreachable!()
        };
        if !stream_id_is_video(header.stream_id) {
            return Err(self.unsupported("expected a video PES stream_id"));
        }
        if pes.bytes.is_empty()
            || (self.recovery == Recovery::SeekingAud
                && self.buffered_len() == 0
                && header.pts.is_none())
        {
            return Ok(());
        }
        let pid = self.pid();
        let pending = &mut self.pending;
        let offset = pending.bytes.len();
        let len = pes.bytes.len();
        if offset == 0 {
            if self.recovery != Recovery::SeekingAud {
                pending.time = Time::from_header(&header, clock)?;
            }
            pending.bytes = pes.bytes;
        } else {
            pending.bytes.extend_from_slice(&pes.bytes);
        }
        pending.packet_seqs.extend(pes.packet_seqs);
        for slice in pes.payload_slices {
            pending.map.push(slice);
        }
        pending.pes.push(VvcPesSource {
            header,
            header_slices: pes.header_slices,
            au_range: offset..offset + len,
            pes_range: 0..len,
        });
        if self.recovery == Recovery::SeekingAud {
            if !pending.seek_aud() {
                return Ok(());
            }
            pending.time = Time::from_header(&pending.pes[0].header, clock)?;
            self.recovery = Recovery::AwaitingIdr;
        }
        while let Some(len) = self.pending.boundary(pid)? {
            let (au, same_first_pes) = self.pending.take(len);
            self.check_budget(len, au.packet_seqs.len(), config)?;
            self.emit(au, emit)?;
            // An invalid timestamp on the following PES must not discard a
            // valid picture whose end was established by this AUD.
            if !same_first_pes && let Some(next) = self.pending.pes.first() {
                self.pending.time = Time::from_header(&next.header, clock)?;
            }
        }
        let bytes = self.buffered_len();
        let packets = self.pending.packet_seqs.len();
        if self.pending.saw_vcl
            && (bytes > config.max_pes_bytes || packets > config.max_pes_packets)
        {
            let end = self.pending.possible_aud_start();
            if end < bytes {
                return self.check_budget(end, self.pending.packets_before(end), config);
            }
        }
        self.check_budget(bytes, packets, config)
    }

    pub(super) fn finish(
        &mut self,
        config: &MpegTsDemuxConfig,
        emit: &mut impl FnMut(DemuxedFrame),
    ) -> Result<()> {
        if self.buffered_len() == 0 {
            return Ok(());
        }
        if self.recovery == Recovery::SeekingAud {
            self.discard();
            return Ok(());
        }
        let (au, _) = self.pending.take(self.buffered_len());
        self.check_budget(au.bytes.len(), au.packet_seqs.len(), config)
            .and_then(|()| self.emit(au, emit))
            .inspect_err(|_| self.discard())
    }

    fn emit(&mut self, raw: RawAu, emit: &mut impl FnMut(DemuxedFrame)) -> Result<()> {
        let pid = self.pid();
        let Some(&seq) = raw.packet_seqs.first() else {
            return Err(self.unsupported("missing source for a VVC access unit"));
        };
        let stream = VvcAnnexB::decode_exact(raw.bytes).ctx(Error::DecodeVideoAccessUnit, |e| {
            frame!("mpegts.vvc.annex_b", pid = pid.get(), packet_seq = seq)
                .with_reason(e.diagnostic())
        })?;
        if self.recovery == Recovery::AwaitingIdr
            && !stream
                .units()
                .iter()
                .any(|u| u.nal.header().nal_unit_type.is_idr())
        {
            return Ok(());
        }
        let skip = self.redundant_prefix(stream.units())?;
        let unit = self.assemble(&stream.units()[skip..], seq)?;
        if self.recovery == Recovery::AwaitingIdr && !unit.is_random_access() {
            return Ok(());
        }
        self.check_declaration(&unit)?;
        let (pts_ns, dts_ns, pts_ticks_rel, dts_ticks_rel) = match raw.time {
            Time::Missing => {
                return Err(self.unsupported("no timestamp for the start of this access unit"));
            }
            Time::Preroll => return Ok(()),
            Time::Present {
                pts_ns,
                dts_ns,
                pts_ticks_rel,
                dts_ticks_rel,
            } => (pts_ns, dts_ns, pts_ticks_rel, dts_ticks_rel),
        };
        let after_discontinuity = self.recovery != Recovery::Normal;
        self.recovery = Recovery::Normal;
        let pes_header_ref = raw
            .pes
            .first()
            .and_then(|p| p.header_slices.first())
            .cloned();
        if self.last_config.as_ref() != Some(unit.config()) {
            self.last_config = Some(unit.config().clone());
            emit(DemuxedFrame {
                frame: MediaFrame::VideoConfig {
                    timestamp_nano: dts_ns,
                    config: Box::new(VideoConfig::from(unit.config().clone())),
                    layer_id: None,
                },
                pid,
                pts_ticks_rel,
                dts_ticks_rel,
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
        let nals = stream
            .units()
            .iter()
            .enumerate()
            .map(|(i, u)| VvcNalSource {
                packet: u.packet.clone(),
                nal_range: u.nal_range.clone(),
                unit_index: i.checked_sub(skip),
            })
            .collect();
        let frame_type = if unit.is_random_access() {
            FrameType::KeyFrame
        } else {
            FrameType::CodedFrames
        };
        emit(DemuxedFrame {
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
            pts_ticks_rel,
            dts_ticks_rel,
            is_inband_config: false,
            packet_seqs: raw.packet_seqs,
            pes_header_ref,
            payload_slices: raw.slices.clone(),
            framed_slices: raw.slices,
            vvc_source: Some(Box::new(VvcAccessUnitSource { pes: raw.pes, nals })),
            after_discontinuity,
            is_synthesized_config: false,
        });
        Ok(())
    }

    // §2.6.130 distinguishes the whole stream from an individual sequence.
    // An SPS can signal a lower level or a subset profile. Only DCI provides
    // a corresponding stream-wide profile/tier/level for an equality check.
    fn check_declaration(&self, unit: &VvcAccessUnit) -> Result<()> {
        for descriptor in &self.declaration.descriptors {
            let video = match descriptor {
                TsDescriptor::VvcVideo(video) => video,
                TsDescriptor::VvcTimingAndHrd(hrd) => {
                    if let Some(info) = hrd.picture_and_timing_info {
                        self.check_timing(unit.config(), info)?;
                    }
                    continue;
                }
                _ => continue,
            };
            if video
                .temporal_range
                .is_some_and(|r| unit.temporal_id() > r.temporal_id_max())
            {
                return Err(self.unsupported("TemporalId exceeds the signalled PMT range"));
            }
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
            for (nal, ()) in unit.units() {
                if let VvcSyntax::Dci(dci) = nal.syntax()
                    && !dci.profile_tier_levels.iter().any(|ptl| {
                        ptl.general_profile_idc == video.profile_idc
                            && ptl.general_tier_flag == video.tier_flag
                            && ptl.general_sub_profile_idc == video.sub_profile_idc
                            && ptl.ptl_frame_only_constraint_flag
                                == video.frame_only_constraint_flag
                            && ptl.general_level_idc == video.level_idc
                    })
                {
                    return Err(self.unsupported("VVC video descriptor conflicts with DCI"));
                }
            }
        }
        Ok(())
    }

    fn check_timing(&self, cfg: &VvcConfig, info: VvcTimingInfo) -> Result<()> {
        let Some(hrd) = &cfg.sequence().timing_hrd else {
            return Ok(());
        };
        // H.222.0 V9 §2.6.132. Compare the rational clock exactly, including
        // non-reduced N/K pairs. Both products fit in 64 bits.
        let scale = u64::from(hrd.general.time_scale);
        let agrees = match info.clock {
            VvcClock::Khz90 => scale == TS_TIMESCALE,
            VvcClock::Explicit(ratio) => {
                scale * u64::from(ratio.k.get()) == PCR_TIMESCALE * u64::from(ratio.n.get())
            }
        };
        if !agrees {
            return Err(self.unsupported("PMT VVC clock conflicts with active SPS time_scale"));
        }
        if info.num_units_in_tick.get() != hrd.general.num_units_in_tick {
            return Err(
                self.unsupported("PMT VVC timing conflicts with active SPS num_units_in_tick")
            );
        }
        Ok(())
    }

    fn assemble(&mut self, units: &[VvcAnnexBUnit], seq: u64) -> Result<VvcAccessUnit> {
        let pid = self.pid().get();
        for u in units {
            if self
                .assembler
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
        self.assembler
            .finish()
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
