//! Incremental Sans-I/O MPEG-2 Transport Stream demuxer with bounded reassembly,
//! CC loss tracking, multi-frame audio PES framing, and packet-to-frame lineage slices.

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroU8,
    ops::Range,
    sync::Arc,
};

use bytes::{Bytes, BytesMut};
use codec_aac::{adts::AdtsFrame, mpeg4_configuration::audio_specific_config::AudioSpecificConfig};
use codec_ac3::Ac3Frame;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
        SampleRate,
    },
    video::{HevcVideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    nalu_type::NALUType,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
};
use codec_mp3::{Mp3Frame, Mp3Header};
use codec_opus::{
    access_unit::OpusAccessUnit,
    head::{OpusChannelMapping, OpusHead},
};
use media_core::MediaFrame;
use mpegts_formats::{
    M2tsPacket, OpusAudioHeader, PatSection, Pcr, PesHeader, Pid, PmtSection, PmtStream,
    ScramblingControl, TS_204_PACKET_LEN, Ts204Packet, TsPacket, TsPacketStride, detect_ts_stride,
    detect_ts_stride_streaming, find_sync_offset, psi_section_total_len, stream_type,
    strip_psi_pointer, verify_psi_crc_raw,
};
use smallvec::SmallVec;
use wire_codec::nalu::find_annexb_nalu_ranges;
use wire_codec::{BitRead, RbspBitReader, WireDecode, WireFrame};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    clock::TsClockUnwrapper,
    errors::{MpegTsAdapterError, MpegTsAdapterResult},
};

mod vvc;
pub use mpegts_formats::{PacketSliceRef, VvcAccessUnitSource, VvcNalSource, VvcPesSource};
use vvc::{VvcOutput, VvcStream};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Boundary {
    Segment,
    Timeline,
    Eof,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum CcDiscontinuityPolicy {
    /// Drop incomplete PES on the disrupted PID, increment discontinuity counters, and recover at the next PES/keyframe.
    #[default]
    DropPesAndRecover,
    /// Return [`MpegTsAdapterError::ContinuityDiscontinuity`] immediately.
    Fail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MpegTsDemuxConfig {
    /// Maximum bytes per in-progress PES, VVC access unit or audio elementary stream.
    pub max_pes_bytes: usize,
    /// Maximum TS packets per in-progress PES or VVC access unit, including continuations.
    /// Also bounds packet references queued for temporal VVC reordering.
    pub max_pes_packets: usize,
    /// Maximum bytes buffered per in-progress PSI section.
    pub max_psi_section_bytes: usize,
    /// Global byte budget across input staging, PSI, PES and elementary reassembly.
    pub max_total_buffered_bytes: usize,
    /// Select a specific MPEG-TS program number (`None` picks the first non-NIT program).
    pub program_number: Option<u16>,
    /// Policy on unexpected per-PID continuity counter jumps.
    pub cc_policy: CcDiscontinuityPolicy,
    /// Resynchronize after sync-byte loss instead of returning an error immediately.
    pub resync_on_sync_loss: bool,
    /// Reject trailing incomplete packet bytes at EOF.
    pub strict_eof: bool,
}

impl Default for MpegTsDemuxConfig {
    fn default() -> Self {
        Self {
            max_pes_bytes: 16 * 1024 * 1024,
            max_pes_packets: 95_000,
            max_psi_section_bytes: 4096,
            max_total_buffered_bytes: 32 * 1024 * 1024,
            program_number: None,
            cc_policy: CcDiscontinuityPolicy::DropPesAndRecover,
            resync_on_sync_loss: true,
            strict_eof: false,
        }
    }
}

impl MpegTsDemuxConfig {
    /// Validate static budget and program-selection invariants before starting I/O.
    pub fn validate(&self) -> MpegTsAdapterResult<()> {
        if self.program_number == Some(0) {
            return Err(MpegTsAdapterError::InvalidConfig(
                "program_number cannot be 0 (reserved for NIT)",
            ));
        }
        if self.max_pes_bytes == 0
            || self.max_pes_packets == 0
            || self.max_psi_section_bytes == 0
            || self.max_total_buffered_bytes == 0
        {
            return Err(MpegTsAdapterError::InvalidConfig(
                "demux byte and packet budgets must be non-zero",
            ));
        }
        Ok(())
    }
}

/// Maximum size of a PES header (6B prefix + 3B flags/len + 255B header_data_length).
const MAX_PES_HEADER_BYTES: usize = 9 + u8::MAX as usize;
/// Maximum corrupted bytes skipped while resynchronizing ADTS before reporting an error.
const MAX_ADTS_RESYNC_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamCodec {
    H264,
    Hevc,
    Vvc,
    Aac,
    Mp3,
    Ac3,
    Opus { channel_config_code: u8 },
}

impl StreamCodec {
    pub fn is_video(self) -> bool {
        matches!(self, Self::H264 | Self::Hevc | Self::Vvc)
    }

    pub fn from_pmt_stream(stream: &PmtStream) -> Option<Self> {
        match stream.stream_type {
            stream_type::AVC => Some(Self::H264),
            stream_type::HEVC => Some(Self::Hevc),
            stream_type::VVC => Some(Self::Vvc),
            stream_type::AAC_ADTS => Some(Self::Aac),
            stream_type::MPEG1_AUDIO | stream_type::MPEG2_AUDIO => Some(Self::Mp3),
            stream_type::AC3_ATSC => Some(Self::Ac3),
            stream_type::PES_PRIVATE_DATA => {
                if let Some(ch) = stream.opus_channel_config_code() {
                    Some(Self::Opus {
                        channel_config_code: ch,
                    })
                } else if stream.is_ac3() {
                    Some(Self::Ac3)
                } else {
                    None
                }
            }
            _ => None,
        }
    }
}

/// Summary of the committed MPEG-TS program layout.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MpegTsStreamInfo {
    pub program_number: u16,
    pub pcr_pid: Option<Pid>,
    pub video_pid: Option<Pid>,
    pub audio_pid: Option<Pid>,
    pub video_codec: Option<VideoCodecCommon>,
    pub audio_codec: Option<AudioCodecCommon>,
}

/// Map a sub-range within a concatenated PES/elementary payload back to the exact
/// packet-local byte slices across contributing TS packets.
pub fn sub_slices_in_payload(
    slices: &[PacketSliceRef],
    subrange: Range<usize>,
) -> Vec<PacketSliceRef> {
    let mut out = Vec::new();
    if subrange.start >= subrange.end {
        return out;
    }
    let mut cursor = 0usize;
    for slice in slices {
        let len = slice.byte_range.len();
        let end = cursor + len;
        if end <= subrange.start {
            cursor = end;
            continue;
        }
        if cursor >= subrange.end {
            break;
        }
        let s = subrange.start.max(cursor) - cursor;
        let e = subrange.end.min(end) - cursor;
        out.push(PacketSliceRef {
            packet_seq: slice.packet_seq,
            byte_range: (slice.byte_range.start + s)..(slice.byte_range.start + e),
        });
        cursor = end;
    }
    out
}

/// Metadata emitted for each decoded TS/M2TS/TS204 packet, carrying zero-copy original wire bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DemuxedTsPacket {
    pub packet_seq: u64,
    /// Byte offset of this packet's frame (188B TS, 192B M2TS, or 204B TS204) in the input stream.
    pub stream_offset: u64,
    pub stride: TsPacketStride,
    /// Exact original packet bytes as received on the wire (188, 192, or 204 bytes).
    pub raw: Bytes,
    pub packet: TsPacket,
    pub discontinuity: bool,
    pub arrival_time_stamp: Option<u32>,
}

/// PSI event emitted whenever a PAT or PMT section commits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PsiEvent {
    Pat {
        section: PatSection,
        raw: Bytes,
        packet_seq: u64,
        slices: Vec<PacketSliceRef>,
    },
    Pmt {
        pid: Pid,
        section: PmtSection,
        raw: Bytes,
        packet_seq: u64,
        slices: Vec<PacketSliceRef>,
    },
}

/// Demuxed `MediaFrame` paired with exact contributing TS packet & elementary byte provenance.
#[derive(Debug, Clone)]
pub struct DemuxedFrame {
    pub frame: MediaFrame,
    /// Logical track PID. VVC temporal subsets share their 0x33 root's PID.
    pub pid: Pid,
    /// PID of the PES carrying this unit, or the unit triggering a configuration.
    pub physical_pid: Pid,
    /// Monotonic within this demuxer. A new VVC configuration and its first
    /// picture share a generation, including after loss or a changed mapping.
    pub vvc_config_generation: Option<u64>,
    pub pts_ticks_rel: u64,
    pub dts_ticks_rel: u64,
    pub is_inband_config: bool,
    /// Distinct TS packet sequence IDs contributing to this frame (or config).
    pub packet_seqs: SmallVec<[u64; 8]>,
    /// Exact TS packet slices containing the PES header (if any) on the first packet.
    pub pes_header_ref: Option<PacketSliceRef>,
    /// Exact elementary payload slices inside TS packets (stripped of TS/PES/ADTS/Opus headers).
    pub payload_slices: Vec<PacketSliceRef>,
    /// Exact framed unit slices (includes ADTS header or Opus control header when present).
    pub framed_slices: Vec<PacketSliceRef>,
    /// Original VVC PES headers and Annex B ranges in the concatenated framed slices.
    pub vvc_source: Option<Box<VvcAccessUnitSource>>,
    /// Whether this frame came from an audio/video PES following a discontinuity.
    pub after_discontinuity: bool,
    /// True for synthesized `VideoConfig` / `AudioConfig` frames carrying no standalone packet bytes.
    pub is_synthesized_config: bool,
}

impl DemuxedFrame {
    /// Includes synthesized configuration announcements without a physical AU.
    pub fn is_vvc(&self) -> bool {
        match &self.frame {
            MediaFrame::VideoConfig { config, .. } => {
                matches!(config.as_ref(), VideoConfig::Vvc(_))
            }
            MediaFrame::Video { payload, .. } => matches!(payload, VideoFrameUnit::Vvc { .. }),
            _ => false,
        }
    }
}

#[derive(Debug, Default)]
struct CcTracker {
    expected_next: Option<u8>,
    last_packet: Option<TsPacket>,
    saw_duplicate: bool,
    non_pcr_vvc_flag: bool,
}

impl CcTracker {
    // H.222.0 V9 §2.4.3.3: except for an updated PCR, every byte
    // of the duplicate must match before that clock may advance VVC.
    fn repeats_with_pcr(&self, pkt: &TsPacket) -> bool {
        let Some(pcr) = pkt.adaptation_field.as_ref().and_then(|af| af.pcr) else {
            return false;
        };
        let Some(mut last) = self.last_packet.clone() else {
            return false;
        };
        let Some(old) = last
            .adaptation_field
            .as_mut()
            .and_then(|af| af.pcr.as_mut())
        else {
            return false;
        };
        *old = pcr;
        last == *pkt
    }

    /// Returns `(is_duplicate, expected_cc_on_discontinuity)`.
    fn observe(&mut self, pkt: &TsPacket, non_pcr_vvc: bool) -> (bool, Option<u8>) {
        if pkt.pid.is_null() {
            return (false, None);
        }
        let has_payload = pkt.adaptation_field_control.has_payload();
        let explicit_disc = pkt
            .adaptation_field
            .as_ref()
            .is_some_and(|af| af.discontinuity_indicator);
        // H.222.0 V9 §2.4.3.5 allows the indicator on two consecutive
        // packets of a non-PCR PID. Check the second CC normally, so that
        // a continuation does not discard the just restarted VVC PES.
        let repeated = explicit_disc && non_pcr_vvc && self.non_pcr_vvc_flag;
        self.non_pcr_vvc_flag = explicit_disc && non_pcr_vvc && !repeated;
        if explicit_disc && !repeated {
            self.saw_duplicate = false;
            if has_payload {
                self.expected_next = Some((pkt.continuity_counter + 1) & 0x0F);
                self.last_packet = Some(pkt.clone());
            } else {
                self.expected_next = None;
                self.last_packet = None;
            }
            return (false, Some(pkt.continuity_counter));
        }
        if !has_payload {
            return (false, None);
        }
        let Some(expected) = self.expected_next else {
            self.expected_next = Some((pkt.continuity_counter + 1) & 0x0F);
            self.last_packet = Some(pkt.clone());
            self.saw_duplicate = false;
            return (false, None);
        };
        let prev_cc = expected.wrapping_sub(1) & 0x0F;
        if pkt.continuity_counter == prev_cc
            && !self.saw_duplicate
            && self
                .last_packet
                .as_ref()
                .is_some_and(|last| last.payload == pkt.payload)
        {
            self.saw_duplicate = true;
            return (true, None);
        }
        self.saw_duplicate = false;
        let expected_on_disc = (pkt.continuity_counter != expected).then_some(expected);
        self.expected_next = Some((pkt.continuity_counter + 1) & 0x0F);
        self.last_packet = Some(pkt.clone());
        (false, expected_on_disc)
    }
}

/// H.222.0 V9 §2.4.4.6. One entry per section of the current PAT is
/// sufficient to prove removal. No program list or packet bytes are held.
#[derive(Default)]
struct PatCoverage {
    transport_stream_id: u16,
    version: u8,
    contains_selected: Vec<Option<bool>>,
}

impl PatCoverage {
    fn removed(&mut self, pat: &PatSection, selected: bool) -> bool {
        let count = usize::from(pat.last_section_number) + 1;
        if self.transport_stream_id != pat.transport_stream_id
            || self.version != pat.version_number
            || self.contains_selected.len() != count
        {
            self.transport_stream_id = pat.transport_stream_id;
            self.version = pat.version_number;
            self.contains_selected = vec![None; count];
        }
        let Some(slot) = self
            .contains_selected
            .get_mut(usize::from(pat.section_number))
        else {
            return false;
        };
        *slot = Some(selected);
        self.contains_selected
            .iter()
            .all(|entry| *entry == Some(false))
    }
}

#[derive(Debug, Default)]
struct PsiAssembler {
    buf: BytesMut,
    slices: Vec<PacketSliceRef>,
    last_packet_seq: u64,
    active: bool,
}

impl PsiAssembler {
    fn clear(&mut self) {
        self.buf.clear();
        self.slices.clear();
        self.active = false;
    }
}

#[derive(Debug)]
enum PesState {
    Header {
        buf: BytesMut,
        slices: Vec<PacketSliceRef>,
    },
    Body {
        header: PesHeader,
        declared_payload_len: Option<usize>,
    },
}

#[derive(Debug)]
struct PesBuffer {
    state: PesState,
    // PTL may be updated while even the previous PES header is incomplete.
    vvc_declarations: Option<Arc<[PmtStream]>>,
    bytes: BytesMut,
    packet_seqs: SmallVec<[u64; 8]>,
    header_slices: Vec<PacketSliceRef>,
    payload_slices: Vec<PacketSliceRef>,
    packets: usize,
    random_access: bool,
    after_discontinuity: bool,
}

impl PesBuffer {
    fn push_packet_ref(&mut self, seq: u64) {
        if self.packet_seqs.last() != Some(&seq) {
            self.packet_seqs.push(seq);
        }
    }

    fn buffered_len(&self) -> usize {
        match &self.state {
            PesState::Header { buf, .. } => buf.len() + self.bytes.len(),
            PesState::Body { .. } => self.bytes.len(),
        }
    }

    fn is_incomplete(&self) -> bool {
        match &self.state {
            PesState::Header { .. } => true,
            PesState::Body {
                declared_payload_len,
                ..
            } => declared_payload_len.is_some_and(|declared| self.bytes.len() < declared),
        }
    }

    fn is_complete_for_flush(&self) -> bool {
        match &self.state {
            PesState::Header { .. } => false,
            PesState::Body {
                declared_payload_len,
                ..
            } => {
                declared_payload_len.is_none_or(|declared| self.bytes.len() == declared)
                    && !self.bytes.is_empty()
            }
        }
    }
}

#[derive(Debug, Default)]
struct TrackedSliceMap {
    /// Flattened `(start_offset_in_buf, end_offset_in_buf, PacketSliceRef)`.
    spans: Vec<(usize, usize, PacketSliceRef)>,
    total_len: usize,
}

impl TrackedSliceMap {
    fn clear(&mut self) {
        self.spans.clear();
        self.total_len = 0;
    }

    fn push(&mut self, slice: PacketSliceRef) {
        let len = slice.byte_range.len();
        if len == 0 {
            return;
        }
        let start = self.total_len;
        self.total_len += len;
        self.spans.push((start, self.total_len, slice));
    }

    fn drain_prefix(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let mut next = Vec::with_capacity(self.spans.len());
        for (start, end, slice) in self.spans.drain(..) {
            if end <= count {
                continue;
            }
            if start < count {
                let trim = count - start;
                next.push((
                    0,
                    end - count,
                    PacketSliceRef {
                        packet_seq: slice.packet_seq,
                        byte_range: (slice.byte_range.start + trim)..slice.byte_range.end,
                    },
                ));
            } else {
                next.push((start - count, end - count, slice));
            }
        }
        self.total_len = self.total_len.saturating_sub(count);
        self.spans = next;
    }

    fn sub_slices(&self, range: Range<usize>) -> Vec<PacketSliceRef> {
        let mut out = Vec::new();
        if range.start >= range.end {
            return out;
        }
        for &(start, end, ref slice) in &self.spans {
            if end <= range.start {
                continue;
            }
            if start >= range.end {
                break;
            }
            let s = range.start.max(start) - start;
            let e = range.end.min(end) - start;
            out.push(PacketSliceRef {
                packet_seq: slice.packet_seq,
                byte_range: (slice.byte_range.start + s)..(slice.byte_range.start + e),
            });
        }
        out
    }

    fn distinct_packets(&self, slices: &[PacketSliceRef]) -> SmallVec<[u64; 8]> {
        let mut out = SmallVec::new();
        for s in slices {
            if out.last() != Some(&s.packet_seq) {
                out.push(s.packet_seq);
            }
        }
        out
    }
}

#[derive(Debug, Default)]
struct AudioStreamState {
    buf: BytesMut,
    map: TrackedSliceMap,
    pes_pts_abs: Option<i128>,
    pes_pts_samples_emitted: u64,
    /// Offset in `buf` where the latest PES header's PTS applies.
    pes_pts_anchor_offset: usize,
    last_config_bytes: Option<Bytes>,
    pending_after_disc: bool,
    emitted_opus_config: bool,
    /// Pending PES timestamps paired with buffer byte positions.
    pts_markers: Vec<(usize, i128)>,
    sample_rate: u32,
}

impl AudioStreamState {
    fn clear(&mut self) {
        self.buf.clear();
        self.map.clear();
        self.pts_markers.clear();
        self.pes_pts_abs = None;
        self.pes_pts_samples_emitted = 0;
        self.pes_pts_anchor_offset = 0;
    }

    fn drain_prefix(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let _ = self.buf.split_to(count);
        self.map.drain_prefix(count);
        let mut next = Vec::with_capacity(self.pts_markers.len());
        for (off, abs) in self.pts_markers.drain(..) {
            if off >= count {
                next.push((off - count, abs));
            } else if off > 0 {
                // Clamp mid-frame PES PTS markers to offset 0 so the next frame keeps its anchor.
                next.push((0, abs));
            }
        }
        self.pts_markers = next;
    }
}

#[derive(Debug, Default)]
struct VideoParamState {
    h264_sps: BTreeMap<u8, Bytes>,
    h264_pps: BTreeMap<u8, Bytes>,
    active_h264_sps_id: Option<u8>,
    last_h264_avcc: Option<Bytes>,
    hevc_vps: BTreeMap<u8, Bytes>,
    hevc_sps: BTreeMap<u8, Bytes>,
    hevc_pps: BTreeMap<u8, Bytes>,
    active_hevc_sps_id: Option<u8>,
    last_hevc_hvcc: Option<Bytes>,
}

/// Incremental Sans-I/O MPEG-2 TS stream demuxer.
pub struct MpegTsStreamDemuxEngine {
    config: MpegTsDemuxConfig,
    stride: Option<TsPacketStride>,
    input: BytesMut,
    input_offset: u64,
    next_packet_seq: u64,
    cc_trackers: HashMap<u16, CcTracker>,
    cc_discontinuities: u64,
    sync_losses: u64,
    in_sync: bool,
    discontinuity_pending: bool,
    pat_asm: PsiAssembler,
    pat_coverage: PatCoverage,
    pmt_asm: PsiAssembler,
    selected_program: Option<u16>,
    pmt_pid: Option<Pid>,
    pcr_pid: Option<Pid>,
    streams: HashMap<u16, StreamCodec>,
    stream_info: Option<MpegTsStreamInfo>,
    unsupported_pmt_seen: bool,
    pes_buffers: HashMap<u16, PesBuffer>,
    audio_states: HashMap<u16, AudioStreamState>,
    video_params: HashMap<u16, VideoParamState>,
    vvc: Option<Box<VvcStream>>,
    vvc_config_generation: u64,
    clock: TsClockUnwrapper,
}

/// Event emitted by [`MpegTsStreamDemuxEngine::push_bytes_traced`] and EOF/segment flush helpers.
pub enum DemuxTraceEvent<'a> {
    Packet(&'a DemuxedTsPacket),
    Psi(&'a PsiEvent),
    Frame(Box<DemuxedFrame>),
}

impl MpegTsStreamDemuxEngine {
    pub fn new(config: MpegTsDemuxConfig) -> Self {
        Self {
            config,
            stride: None,
            input: BytesMut::new(),
            input_offset: 0,
            next_packet_seq: 0,
            cc_trackers: HashMap::new(),
            cc_discontinuities: 0,
            sync_losses: 0,
            in_sync: true,
            discontinuity_pending: false,
            pat_asm: PsiAssembler::default(),
            pat_coverage: PatCoverage::default(),
            pmt_asm: PsiAssembler::default(),
            selected_program: config.program_number,
            pmt_pid: None,
            pcr_pid: None,
            streams: HashMap::new(),
            stream_info: None,
            unsupported_pmt_seen: false,
            pes_buffers: HashMap::new(),
            audio_states: HashMap::new(),
            video_params: HashMap::new(),
            vvc: None,
            vvc_config_generation: 0,
            clock: TsClockUnwrapper::new(),
        }
    }

    pub fn stream_info(&self) -> Option<&MpegTsStreamInfo> {
        self.stream_info.as_ref()
    }

    pub fn stride(&self) -> Option<TsPacketStride> {
        self.stride
    }

    pub fn cc_discontinuities(&self) -> u64 {
        self.cc_discontinuities
    }

    pub fn sync_losses(&self) -> u64 {
        self.sync_losses
    }

    pub fn latest_pcr(&self) -> Option<Pcr> {
        self.clock.latest_pcr()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.input.len()
    }

    /// Monotonic byte offset consumed from the input stream (including resync-skipped bytes).
    pub fn input_offset(&self) -> u64 {
        self.input_offset
    }

    /// Next monotonic packet sequence number that will be assigned to a decoded TS packet.
    pub fn packet_seq(&self) -> u64 {
        self.next_packet_seq
    }

    /// Original packets still needed for VVC lineage, in ascending order.
    /// Includes header-only packets, open PESs, pending AUs and complete AUs
    /// awaiting decoding order on every associated PID. Query after draining events.
    pub fn pending_vvc_packet_seqs(&self) -> impl Iterator<Item = u64> + '_ {
        self.vvc
            .iter()
            .flat_map(|stream| stream.pending_packet_seqs(&self.pes_buffers))
    }

    /// Is there any VVC input awaiting delivery, including a split PES header?
    /// Does not build the packet history merge used to resolve lineage.
    pub fn has_pending_vvc(&self) -> bool {
        self.vvc
            .as_ref()
            .is_some_and(|stream| stream.has_pending(&self.pes_buffers))
    }

    /// Earliest buffered VVC decode timestamp on the current media timeline,
    /// in nanoseconds. A parsed PES header can announce a deadline before the
    /// picture is complete. Reading it does not commit a frame or advance time.
    ///
    /// Returns `None` if empty, the timeline is unknown, or any occupied PID
    /// lacks a timed head (e.g. a split PES header). In the latter two cases
    /// [`Self::pending_vvc_packet_seqs`] still yields source packets. This
    /// describes received input only, not future arrivals on silent PIDs.
    pub fn pending_vvc_dts_ns(&self) -> Option<u64> {
        self.vvc
            .as_ref()?
            .pending_dts_ns(&self.pes_buffers, self.clock)
    }

    pub fn total_buffered_bytes(&self) -> usize {
        let pes_bytes: usize = self.pes_buffers.values().map(PesBuffer::buffered_len).sum();
        let audio_bytes: usize = self.audio_states.values().map(|a| a.buf.len()).sum();
        self.input
            .len()
            .saturating_add(self.pat_asm.buf.len())
            .saturating_add(self.pmt_asm.buf.len())
            .saturating_add(pes_bytes)
            .saturating_add(audio_bytes)
            .saturating_add(self.vvc.as_ref().map_or(0, |vvc| vvc.buffered_len()))
    }

    fn check_total_budget(&self, extra: usize) -> MpegTsAdapterResult<()> {
        let total = self.total_buffered_bytes().saturating_add(extra);
        if total > self.config.max_total_buffered_bytes {
            return Err(MpegTsAdapterError::TotalBufferBudgetExceeded {
                bytes: total,
                max_bytes: self.config.max_total_buffered_bytes,
            });
        }
        Ok(())
    }

    fn is_tracked_pid(&self, pid: Pid) -> bool {
        pid == Pid::PAT
            || self.pmt_pid == Some(pid)
            || self.pcr_pid == Some(pid)
            || self.streams.contains_key(&pid.get())
    }

    fn retain_active_pid_state(&mut self) {
        let streams = &self.streams;
        let pmt_pid = self.pmt_pid;
        let pcr_pid = self.pcr_pid;
        self.pes_buffers.retain(|pid, _| streams.contains_key(pid));
        self.audio_states.retain(|pid, _| streams.contains_key(pid));
        self.video_params.retain(|pid, _| streams.contains_key(pid));
        if self
            .vvc
            .as_ref()
            .is_some_and(|vvc| streams.get(&vvc.pid().get()) != Some(&StreamCodec::Vvc))
        {
            self.vvc = None;
        }
        self.cc_trackers.retain(|pid, _| {
            *pid == Pid::PAT.get()
                || pmt_pid.is_some_and(|p| p.get() == *pid)
                || pcr_pid.is_some_and(|p| p.get() == *pid)
                || streams.contains_key(pid)
        });
    }

    pub fn origin_ticks(&self) -> Option<i128> {
        self.clock.origin_ticks()
    }

    pub fn set_origin_ticks(&mut self, origin: i128) {
        self.clock.set_origin_ticks(origin);
    }

    pub fn has_pending_discontinuity(&mut self) -> bool {
        std::mem::take(&mut self.discontinuity_pending)
    }

    /// Consume the same pending indication as [Self::has_pending_discontinuity].
    /// For VVC, request another keyframe only if this video PID still needs
    /// recovery after the current batch of events has been delivered.
    pub fn take_video_discontinuity(&mut self) -> bool {
        self.has_pending_discontinuity()
            && self.vvc.as_ref().is_none_or(|video| video.is_recovering())
    }

    pub fn pair_timelines(&mut self, other: &mut Self) {
        self.clock.pair_with(&mut other.clock);
    }

    pub fn align_timeline_with(&mut self, other: &Self) {
        self.clock.align_with(&other.clock);
    }

    /// Clear transport-layer reassembly and continuity state at a segment or variant switch
    /// boundary while preserving the unwrapped media clock epoch (`origin_ticks`).
    pub fn reset_transport(&mut self) {
        self.stride = None;
        self.in_sync = true;
        self.input.clear();
        self.cc_trackers.clear();
        self.pat_asm.clear();
        self.pat_coverage = PatCoverage::default();
        self.pmt_asm.clear();
        self.pes_buffers.clear();
        if let Some(vvc) = &mut self.vvc {
            vvc.discard();
        }
        for audio in self.audio_states.values_mut() {
            audio.clear();
        }
    }

    pub fn reset_timeline(&mut self) {
        self.clock.reset();
        self.reset_transport();
    }

    /// Commit complete TS packets before an external loss boundary. A gap is
    /// not an EOF: it cannot certify a final PES with an unspecified length.
    pub fn notify_discontinuity(&mut self, out: &mut Vec<MediaFrame>) -> MpegTsAdapterResult<()> {
        self.notify_discontinuity_traced(|ev| {
            if let DemuxTraceEvent::Frame(df) = ev {
                out.push(df.frame);
            }
        })
    }

    pub fn notify_discontinuity_traced<F>(&mut self, mut on_event: F) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        // A short PAT/PMT prefix may still be waiting for stride detection.
        if self.stride.is_none() && !self.input.is_empty() {
            self.drain_input_packets(true, &mut on_event)?;
        }
        self.input_offset += self.input.len() as u64;
        self.input.clear();
        self.discontinuity_pending = true;
        self.cc_trackers.clear();
        self.pat_asm.clear();
        self.pat_coverage = PatCoverage::default();
        self.pmt_asm.clear();
        self.discard_pending_media();
        Ok(())
    }

    // A queued PES can still contain an unprocessed timestamp from the old
    // timeline. Leave packet staging, CC and program selection to the caller.
    fn discard_pending_media(&mut self) {
        self.pes_buffers.clear();
        if let Some(vvc) = &mut self.vvc {
            vvc.discard();
        }
        for audio in self.audio_states.values_mut() {
            audio.clear();
            audio.pending_after_disc = true;
        }
    }

    fn note_sync_loss(&mut self) {
        if self.in_sync {
            if let Some(vvc) = &self.vvc {
                self.discard_vvc(vvc.pid());
            }
            self.sync_losses += 1;
            self.in_sync = false;
        }
    }

    /// Push arbitrary chunk bytes and collect decoded `MediaFrame`s.
    pub fn push_bytes(
        &mut self,
        chunk: &[u8],
        out: &mut Vec<MediaFrame>,
    ) -> MpegTsAdapterResult<()> {
        self.push_bytes_traced(chunk, |ev| {
            if let DemuxTraceEvent::Frame(df) = ev {
                out.push(df.frame);
            }
        })
    }

    /// Push arbitrary chunk bytes with a unified packet, PSI, and frame-lineage callback.
    pub fn push_bytes_traced<F>(&mut self, chunk: &[u8], mut on_event: F) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        if !chunk.is_empty() {
            self.check_total_budget(chunk.len())?;
            self.input.extend_from_slice(chunk);
        }
        self.drain_input_packets(false, &mut on_event)
    }

    fn drain_input_packets<F>(
        &mut self,
        allow_short_stride: bool,
        on_event: &mut F,
    ) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        const STRIDE_DETECT_WINDOW: usize = TS_204_PACKET_LEN * 3;
        loop {
            let stride = match self.stride {
                Some(s) => s,
                None => {
                    let detected = if allow_short_stride {
                        detect_ts_stride(&self.input)
                    } else {
                        detect_ts_stride_streaming(&self.input)
                    };
                    match detected {
                        Some((s, off)) => {
                            if off > 0 {
                                if !self.config.resync_on_sync_loss {
                                    return Err(mpegts_formats::MpegTsFormatError::SyncByte {
                                        actual: self.input[0],
                                    }
                                    .into());
                                }
                                self.note_sync_loss();
                                let _ = self.input.split_to(off);
                                self.input_offset += off as u64;
                            }
                            self.stride = Some(s);
                            self.in_sync = true;
                            s
                        }
                        None => {
                            // Wait until enough bytes arrive to detect 188 / 192 / 204 stride cleanly.
                            if self.input.len() > STRIDE_DETECT_WINDOW {
                                if !self.config.resync_on_sync_loss {
                                    return Err(mpegts_formats::MpegTsFormatError::SyncByte {
                                        actual: self.input[0],
                                    }
                                    .into());
                                }
                                self.note_sync_loss();
                                let drop_len = self.input.len() - STRIDE_DETECT_WINDOW;
                                let _ = self.input.split_to(drop_len);
                                self.input_offset += drop_len as u64;
                            }
                            return Ok(());
                        }
                    }
                }
            };

            let pkt_len = stride.packet_len();
            if self.input.len() < pkt_len {
                return Ok(());
            }

            let sync_pos = stride.ts_offset();
            if self.input[sync_pos] != mpegts_formats::TS_SYNC_BYTE {
                if !self.config.resync_on_sync_loss {
                    return Err(mpegts_formats::MpegTsFormatError::SyncByte {
                        actual: self.input[sync_pos],
                    }
                    .into());
                }
                self.note_sync_loss();
                if let Some(off) = find_sync_offset(&self.input, stride, 2) {
                    let _ = self.input.split_to(off);
                    self.input_offset += off as u64;
                    continue;
                }
                let retain = pkt_len + stride.ts_offset();
                if self.input.len() > retain {
                    let drop_len = self.input.len() - retain;
                    let _ = self.input.split_to(drop_len);
                    self.input_offset += drop_len as u64;
                }
                return Ok(());
            }

            self.in_sync = true;
            let raw = self.input.split_to(pkt_len).freeze();
            let stream_offset = self.input_offset;
            self.input_offset += pkt_len as u64;

            let (packet, arrival_time_stamp) = match stride {
                TsPacketStride::Ts188 => (TsPacket::decode_exact(raw.clone())?, None),
                TsPacketStride::M2ts192 => {
                    let m2ts = M2tsPacket::decode_exact(raw.clone())?;
                    (m2ts.packet, Some(m2ts.arrival_time_stamp))
                }
                TsPacketStride::Ts204 => {
                    let ts204 = Ts204Packet::decode_exact(raw.clone())?;
                    (ts204.packet, None)
                }
            };

            let packet_seq = self.next_packet_seq;
            self.next_packet_seq += 1;

            let tei = packet.transport_error_indicator;
            let tracked = self.is_tracked_pid(packet.pid);
            let (is_dup, expected_cc) = if tracked && !tei {
                let non_pcr_vvc = self.pcr_pid != Some(packet.pid)
                    && self.streams.get(&packet.pid.get()) == Some(&StreamCodec::Vvc);
                self.cc_trackers
                    .entry(packet.pid.get())
                    .or_default()
                    .observe(&packet, non_pcr_vvc)
            } else {
                (false, None)
            };

            let demuxed_pkt = DemuxedTsPacket {
                packet_seq,
                stream_offset,
                stride,
                raw,
                packet,
                discontinuity: expected_cc.is_some() || (tracked && tei),
                arrival_time_stamp,
            };
            on_event(DemuxTraceEvent::Packet(&demuxed_pkt));

            if !tracked {
                // Ignore TEI and scrambling on untracked MPTS programs; only sample PCR before PMT if clean.
                if !tei
                    && demuxed_pkt.packet.transport_scrambling_control
                        == ScramblingControl::NotScrambled
                    && self.pcr_pid.is_none()
                    && let Some(af) = &demuxed_pkt.packet.adaptation_field
                    && let Some(pcr) = af.pcr
                {
                    self.clock.observe_pcr(pcr);
                }
                continue;
            }
            if tei {
                self.handle_transport_error(demuxed_pkt.packet.pid)?;
                continue;
            }
            if demuxed_pkt.packet.transport_scrambling_control != ScramblingControl::NotScrambled {
                self.discard_damaged_vvc(demuxed_pkt.packet.pid);
                return Err(MpegTsAdapterError::ScrambledStreamUnsupported {
                    pid: demuxed_pkt.packet.pid.get(),
                });
            }
            if is_dup
                && (self.vvc.is_none()
                    || self.pcr_pid != Some(demuxed_pkt.packet.pid)
                    || !self.cc_trackers[&demuxed_pkt.packet.pid.get()]
                        .repeats_with_pcr(&demuxed_pkt.packet))
            {
                continue;
            }
            if let Some(af) = &demuxed_pkt.packet.adaptation_field
                && let Some(pcr) = af.pcr
                && self.pcr_pid.is_none_or(|p| p == demuxed_pkt.packet.pid)
            {
                // H.222.0 V9 §2.4.3.5: a new system clock starts at the
                // flagged PCR on the program's PCR_PID. An earlier flag
                // without PCR or a continuity counter gap cannot rebase it.
                if af.discontinuity_indicator && self.pcr_pid == Some(demuxed_pkt.packet.pid) {
                    self.clock.reset();
                    self.discard_pending_media();
                }
                self.clock.observe_pcr(pcr);
            }
            if let Some(expected) = expected_cc {
                self.handle_discontinuity(demuxed_pkt.packet.pid, &demuxed_pkt.packet, expected)?;
            }
            if !is_dup {
                self.process_packet(&demuxed_pkt, on_event)?;
            }
            // Only this program's PCR can advance a sparse temporal subset.
            // Account for any PES bytes in this packet before using it.
            if self.pcr_pid == Some(demuxed_pkt.packet.pid)
                && let Some(pcr) = demuxed_pkt
                    .packet
                    .adaptation_field
                    .as_ref()
                    .and_then(|a| a.pcr)
                && let Some(stream) = &mut self.vvc
            {
                let root_pid = stream.pid();
                stream
                    .advance_pcr(
                        pcr,
                        VvcOutput {
                            clock: &mut self.clock,
                            generation: &mut self.vvc_config_generation,
                            active_pes: &mut self.pes_buffers,
                            emit: &mut |df| on_event(DemuxTraceEvent::Frame(Box::new(df))),
                        },
                    )
                    .inspect_err(|_| self.discard_vvc(root_pid))?;
            }
        }
    }

    pub fn check_eof_complete(&self) -> MpegTsAdapterResult<()> {
        self.check_strict_incomplete_state(Boundary::Eof)
    }

    fn check_strict_incomplete_state(&self, boundary: Boundary) -> MpegTsAdapterResult<()> {
        if !self.config.strict_eof {
            return Ok(());
        }
        if !self.input.is_empty() {
            return Err(MpegTsAdapterError::TruncatedAtEof {
                pid: Pid::NULL.get(),
                buffered_bytes: self.input.len(),
            });
        }
        if self.pat_asm.active && !self.pat_asm.buf.is_empty() {
            return Err(MpegTsAdapterError::TruncatedAtEof {
                pid: Pid::PAT.get(),
                buffered_bytes: self.pat_asm.buf.len(),
            });
        }
        if self.pmt_asm.active && !self.pmt_asm.buf.is_empty() {
            return Err(MpegTsAdapterError::TruncatedAtEof {
                pid: self.pmt_pid.unwrap_or(Pid::NULL).get(),
                buffered_bytes: self.pmt_asm.buf.len(),
            });
        }
        for (&pid, pes) in &self.pes_buffers {
            if pes.is_incomplete()
                && !(boundary == Boundary::Segment
                    && self.streams.get(&pid) == Some(&StreamCodec::Vvc))
            {
                return Err(MpegTsAdapterError::TruncatedAtEof {
                    pid,
                    buffered_bytes: pes.buffered_len(),
                });
            }
        }
        for (&pid, audio) in &self.audio_states {
            if !audio.buf.is_empty() {
                return Err(MpegTsAdapterError::TruncatedAtEof {
                    pid,
                    buffered_bytes: audio.buf.len(),
                });
            }
        }
        Ok(())
    }

    /// Finish an HLS segment or part. VVC PES packets and pictures may continue
    /// across this boundary unless a complete, bounded PES ends with EOS/EOB.
    /// Call [Self::finish_eof_traced] at actual stream EOF
    /// to deliver the last picture before releasing the transport packet map.
    pub fn finish_segment_traced<F>(&mut self, on_event: F) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        self.finish_boundary(Boundary::Segment, on_event)
    }

    /// Close an explicitly ending timeline before [Self::reset_timeline].
    /// An unbounded VVC PES may now end. Its last picture still needs EOS
    /// or EOB. Consume the old timeline's events before releasing its sources.
    pub fn finish_timeline_traced<F>(&mut self, on_event: F) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        self.finish_boundary(Boundary::Timeline, on_event)
    }

    /// Flush all pending bounded/unbounded PES buffers at stream EOF.
    pub fn finish_eof(&mut self, out: &mut Vec<MediaFrame>) -> MpegTsAdapterResult<()> {
        self.finish_eof_traced(|ev| {
            if let DemuxTraceEvent::Frame(df) = ev {
                out.push(df.frame);
            }
        })
    }

    pub fn finish_eof_traced<F>(&mut self, on_event: F) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        self.finish_boundary(Boundary::Eof, on_event)
    }

    fn finish_boundary<F>(&mut self, boundary: Boundary, mut on_event: F) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        if self.stride.is_none() && !self.input.is_empty() {
            self.drain_input_packets(true, &mut on_event)?;
        }
        if boundary != Boundary::Segment {
            self.check_eof_complete()?;
        }
        let pids: SmallVec<[u16; 4]> = self.pes_buffers.keys().copied().collect();
        for pid in pids {
            if boundary == Boundary::Segment
                && (self.streams.get(&pid) == Some(&StreamCodec::Vvc)
                    || !self
                        .pes_buffers
                        .get(&pid)
                        .is_some_and(PesBuffer::is_complete_for_flush))
            {
                continue;
            }
            if let Some(pes) = self.pes_buffers.remove(&pid) {
                if pes.is_incomplete() {
                    self.discard_vvc(Pid::from_masked(pid));
                    continue;
                }
                if !pes.bytes.is_empty() {
                    self.emit_pes(Pid::from_masked(pid), pes, &mut |df| {
                        on_event(DemuxTraceEvent::Frame(Box::new(df)));
                    })?;
                }
            }
        }
        if boundary == Boundary::Segment {
            self.check_strict_incomplete_state(boundary)?;
        }
        if let Some(stream) = &mut self.vvc {
            let root_pid = stream.pid();
            stream
                .finish(
                    boundary,
                    &self.config,
                    VvcOutput {
                        clock: &mut self.clock,
                        generation: &mut self.vvc_config_generation,
                        active_pes: &mut self.pes_buffers,
                        emit: &mut |df| on_event(DemuxTraceEvent::Frame(Box::new(df))),
                    },
                )
                .inspect_err(|_| self.discard_vvc(root_pid))?;
        }
        if boundary == Boundary::Eof && self.unsupported_pmt_seen && self.streams.is_empty() {
            return Err(MpegTsAdapterError::NoSupportedElementaryStreams);
        }
        Ok(())
    }

    fn discard_vvc(&mut self, pid: Pid) {
        if let Some(stream) = &mut self.vvc
            && stream.pids().any(|p| p == pid)
        {
            for p in stream.pids() {
                self.pes_buffers.remove(&p.get());
            }
            stream.discard();
        }
    }

    fn discard_damaged_vvc(&mut self, pid: Pid) {
        if self.streams.get(&pid.get()) == Some(&StreamCodec::Vvc) {
            // A TEI packet was deliberately not observed. Do not count
            // its missing CC a second time and discard an intervening
            // recovery picture from another PID in the temporal group.
            self.cc_trackers.remove(&pid.get());
            self.discard_vvc(pid);
        }
    }

    fn handle_transport_error(&mut self, pid: Pid) -> MpegTsAdapterResult<()> {
        self.discard_damaged_vvc(pid);
        if self.config.strict_eof || self.config.cc_policy == CcDiscontinuityPolicy::Fail {
            return Err(MpegTsAdapterError::TransportError { pid: pid.get() });
        }
        self.cc_discontinuities += 1;
        self.discontinuity_pending = true;
        self.pes_buffers.remove(&pid.get());
        if let Some(audio) = self.audio_states.get_mut(&pid.get()) {
            audio.clear();
            audio.pending_after_disc = true;
        }
        if self.pmt_pid == Some(pid) {
            self.pmt_asm.clear();
        }
        if pid == Pid::PAT {
            self.pat_asm.clear();
            self.pat_coverage = PatCoverage::default();
        }
        Ok(())
    }

    fn handle_discontinuity(
        &mut self,
        pid: Pid,
        pkt: &TsPacket,
        expected: u8,
    ) -> MpegTsAdapterResult<()> {
        self.discard_vvc(pid);
        let explicit = pkt
            .adaptation_field
            .as_ref()
            .is_some_and(|af| af.discontinuity_indicator);
        if explicit {
            self.discontinuity_pending = true;
            return Ok(());
        }
        self.cc_discontinuities += 1;
        self.discontinuity_pending = true;
        // Never emit a half-assembled PES spanning lost packets.
        self.pes_buffers.remove(&pid.get());
        if let Some(audio) = self.audio_states.get_mut(&pid.get()) {
            audio.clear();
            audio.pending_after_disc = true;
        }
        if self.pmt_pid == Some(pid) {
            self.pmt_asm.clear();
        }
        if pid == Pid::PAT {
            self.pat_asm.clear();
            self.pat_coverage = PatCoverage::default();
        }
        if self.config.cc_policy == CcDiscontinuityPolicy::Fail {
            return Err(MpegTsAdapterError::ContinuityDiscontinuity {
                pid: pid.get(),
                expected,
                actual: pkt.continuity_counter,
            });
        }
        Ok(())
    }

    fn process_packet<F>(
        &mut self,
        demuxed: &DemuxedTsPacket,
        on_event: &mut F,
    ) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        let pkt = &demuxed.packet;
        if pkt.pid.is_null() || !pkt.adaptation_field_control.has_payload() {
            return Ok(());
        }
        let payload_base = pkt.payload_offset();
        let current_total = self.total_buffered_bytes();
        let remaining_total = self
            .config
            .max_total_buffered_bytes
            .saturating_sub(current_total);
        if pkt.pid == Pid::PAT {
            let sections = feed_psi(
                &mut self.pat_asm,
                demuxed,
                payload_base,
                self.config.max_psi_section_bytes,
                remaining_total,
                self.config.max_total_buffered_bytes,
                current_total,
                self.config.strict_eof,
            )?;
            for (raw, slices) in sections {
                self.handle_pat(demuxed.packet_seq, raw, slices, &mut |psi| {
                    on_event(DemuxTraceEvent::Psi(psi));
                })?;
            }
            return Ok(());
        }
        if self.pmt_pid == Some(pkt.pid) {
            let sections = feed_psi(
                &mut self.pmt_asm,
                demuxed,
                payload_base,
                self.config.max_psi_section_bytes,
                remaining_total,
                self.config.max_total_buffered_bytes,
                current_total,
                self.config.strict_eof,
            )?;
            for (raw, slices) in sections {
                self.handle_pmt(pkt.pid, demuxed.packet_seq, raw, slices, on_event)?;
            }
            return Ok(());
        }
        if !self.streams.contains_key(&pkt.pid.get()) {
            return Ok(());
        }
        self.feed_pes(demuxed, payload_base, &mut |df| {
            on_event(DemuxTraceEvent::Frame(Box::new(df)));
        })
        .inspect_err(|_| self.discard_vvc(pkt.pid))
    }

    fn handle_pat<FPS>(
        &mut self,
        packet_seq: u64,
        raw: Bytes,
        slices: Vec<PacketSliceRef>,
        on_psi: &mut FPS,
    ) -> MpegTsAdapterResult<()>
    where
        FPS: FnMut(&PsiEvent),
    {
        verify_psi_crc_raw(&raw).ctx(MpegTsAdapterError::DecodePsi, |e| {
            frame!("mpegts.pat.crc", packet_seq).with_reason(e.diagnostic())
        })?;
        let section = PatSection::decode_exact(raw.clone())
            .ctx(MpegTsAdapterError::DecodePsi, |e| {
                frame!("mpegts.pat.decode", packet_seq).with_reason(e.diagnostic())
            })?;
        if section.current_next_indicator {
            let chosen = match self.selected_program {
                Some(wanted) => section
                    .programs
                    .iter()
                    .find(|p| p.program_number == wanted && p.program_number != 0),
                None => section.programs.iter().find(|p| p.program_number != 0),
            };
            let removed = self.pat_coverage.removed(&section, chosen.is_some());
            match chosen {
                Some(prog) => {
                    self.selected_program = Some(prog.program_number);
                    if self.pmt_pid != Some(prog.pid) {
                        self.pmt_asm.clear();
                        self.pmt_pid = Some(prog.pid);
                        self.pcr_pid = None;
                        self.streams.clear();
                        self.stream_info = None;
                        self.unsupported_pmt_seen = false;
                        self.retain_active_pid_state();
                    }
                }
                None if removed => {
                    self.pmt_asm.clear();
                    self.pmt_pid = None;
                    self.pcr_pid = None;
                    self.streams.clear();
                    self.stream_info = None;
                    self.unsupported_pmt_seen = false;
                    self.retain_active_pid_state();
                }
                None => (),
            }
        }
        on_psi(&PsiEvent::Pat {
            section,
            raw,
            packet_seq,
            slices,
        });
        Ok(())
    }

    fn handle_pmt<F>(
        &mut self,
        pid: Pid,
        packet_seq: u64,
        raw: Bytes,
        slices: Vec<PacketSliceRef>,
        on_event: &mut F,
    ) -> MpegTsAdapterResult<()>
    where
        F: FnMut(DemuxTraceEvent<'_>),
    {
        verify_psi_crc_raw(&raw).ctx(MpegTsAdapterError::DecodePsi, |e| {
            frame!("mpegts.pmt.crc", pid = pid.get(), packet_seq).with_reason(e.diagnostic())
        })?;
        let section =
            PmtSection::decode_exact(raw.clone()).ctx(MpegTsAdapterError::DecodePsi, |e| {
                frame!("mpegts.pmt.decode", pid = pid.get(), packet_seq).with_reason(e.diagnostic())
            })?;
        if section.current_next_indicator
            && self
                .selected_program
                .is_none_or(|p| p == section.program_number)
        {
            let vvc = VvcStream::select(pid, &section)?;
            let mut next_streams = HashMap::new();
            let mut video_pid = None;
            let mut audio_pid = None;
            let mut video_codec = None;
            let mut audio_codec = None;

            for st in &section.streams {
                if let Some(codec) = StreamCodec::from_pmt_stream(st) {
                    if codec.is_video() && video_pid.is_none() {
                        next_streams.insert(st.elementary_pid.get(), codec);
                        video_pid = Some(st.elementary_pid);
                        video_codec = Some(match codec {
                            StreamCodec::H264 => VideoCodecCommon::AVC,
                            StreamCodec::Hevc => VideoCodecCommon::HEVC,
                            StreamCodec::Vvc => VideoCodecCommon::VVC,
                            _ => unreachable!(),
                        });
                    } else if !codec.is_video() && audio_pid.is_none() {
                        next_streams.insert(st.elementary_pid.get(), codec);
                        audio_pid = Some(st.elementary_pid);
                        audio_codec = Some(match codec {
                            StreamCodec::Aac => AudioCodecCommon::AAC,
                            StreamCodec::Mp3 => AudioCodecCommon::MP3,
                            StreamCodec::Ac3 => AudioCodecCommon::AC3,
                            StreamCodec::Opus { .. } => AudioCodecCommon::OPUS,
                            _ => unreachable!(),
                        });
                    }
                }
            }
            // Validate the complete replacement before changing PID ownership.
            // The PMT version also changes for unrelated audio edits. Within
            // the selected program only an ES remap resets video and its CC.
            let changed = self
                .vvc
                .as_ref()
                .zip(vvc.as_ref())
                .is_none_or(|(old, new)| !old.matches(new));
            if changed
                && let Some(old) = &mut self.vvc
                && old.has_final_eob(&self.pes_buffers)
            {
                // Deliver the old generation while its PID mapping and
                // packet provenance are still current, before the PMT event.
                let root_pid = old.pid();
                old.finish(
                    Boundary::Eof,
                    &self.config,
                    VvcOutput {
                        clock: &mut self.clock,
                        generation: &mut self.vvc_config_generation,
                        active_pes: &mut self.pes_buffers,
                        emit: &mut |df| on_event(DemuxTraceEvent::Frame(Box::new(df))),
                    },
                )
                .inspect_err(|_| self.discard_vvc(root_pid))?;
            }
            if let Some(program) = vvc {
                for element in program.elements() {
                    let pid = element.stream.elementary_pid.get();
                    next_streams.insert(pid, StreamCodec::Vvc);
                    if changed {
                        self.pes_buffers.remove(&pid);
                        self.cc_trackers.remove(&pid);
                    }
                }
                if changed {
                    let remapped = self.vvc.is_some()
                        || self.vvc_config_generation != 0
                        || self
                            .streams
                            .contains_key(&program.base().elementary_pid.get());
                    self.vvc = Some(Box::new(VvcStream::new(&program, remapped)));
                } else if let Some(stream) = &mut self.vvc {
                    stream.refresh_declarations(&program)?;
                    if self.pcr_pid != Some(section.pcr_pid) {
                        stream.forget_pcr();
                    }
                }
            }
            self.pcr_pid = Some(section.pcr_pid);
            for (es_pid, old_codec) in &self.streams {
                if next_streams.get(es_pid) != Some(old_codec) {
                    self.pes_buffers.remove(es_pid);
                    self.audio_states.remove(es_pid);
                    self.video_params.remove(es_pid);
                    self.cc_trackers.remove(es_pid);
                }
            }
            self.unsupported_pmt_seen = next_streams.is_empty() && !section.streams.is_empty();
            self.streams = next_streams;
            self.retain_active_pid_state();
            self.stream_info = Some(MpegTsStreamInfo {
                program_number: section.program_number,
                pcr_pid: Some(section.pcr_pid),
                video_pid,
                audio_pid,
                video_codec,
                audio_codec,
            });
        }
        on_event(DemuxTraceEvent::Psi(&PsiEvent::Pmt {
            pid,
            section,
            raw,
            packet_seq,
            slices,
        }));
        Ok(())
    }

    fn feed_pes<FF>(
        &mut self,
        demuxed: &DemuxedTsPacket,
        payload_base: usize,
        on_frame: &mut FF,
    ) -> MpegTsAdapterResult<()>
    where
        FF: FnMut(DemuxedFrame),
    {
        let pkt = &demuxed.packet;
        let pid_u16 = pkt.pid.get();

        if pkt.payload_unit_start_indicator {
            let mut prior_incomplete = false;
            if let Some(prev) = self.pes_buffers.remove(&pid_u16) {
                if prev.is_incomplete() {
                    self.discard_vvc(pkt.pid);
                    if self.config.strict_eof {
                        return Err(MpegTsAdapterError::TruncatedAtEof {
                            pid: pid_u16,
                            buffered_bytes: prev.buffered_len(),
                        });
                    }
                    prior_incomplete = true;
                } else if !prev.bytes.is_empty() {
                    self.emit_pes(pkt.pid, prev, on_frame)?;
                }
            }
            self.check_total_budget(pkt.payload.len())?;
            let mut buf = BytesMut::with_capacity(pkt.payload.len());
            buf.extend_from_slice(&pkt.payload);
            let mut slices = Vec::new();
            if !pkt.payload.is_empty() {
                slices.push(PacketSliceRef {
                    packet_seq: demuxed.packet_seq,
                    byte_range: payload_base..(payload_base + pkt.payload.len()),
                });
            }
            let mut packet_seqs = SmallVec::new();
            packet_seqs.push(demuxed.packet_seq);
            let pes = PesBuffer {
                state: PesState::Header { buf, slices },
                vvc_declarations: self
                    .vvc
                    .as_ref()
                    .filter(|_| self.streams.get(&pid_u16) == Some(&StreamCodec::Vvc))
                    .map(|vvc| vvc.declarations.clone()),
                bytes: BytesMut::new(),
                packet_seqs,
                header_slices: Vec::new(),
                payload_slices: Vec::new(),
                packets: 1,
                random_access: pkt
                    .adaptation_field
                    .as_ref()
                    .is_some_and(|af| af.random_access_indicator),
                after_discontinuity: demuxed.discontinuity || prior_incomplete,
            };
            return self.try_advance_pes(pkt.pid, demuxed.packet_seq, pes, on_frame);
        }

        let Some(mut pes) = self.pes_buffers.remove(&pid_u16) else {
            if !pkt.payload.is_empty()
                && let Some(stream) = &self.vvc
            {
                stream.check_continuation(pkt.pid)?;
            }
            return Ok(());
        };
        pes.packets += 1;
        if pes.packets > self.config.max_pes_packets {
            return Err(MpegTsAdapterError::PesPacketBudgetExceeded {
                pid: pid_u16,
                packets: pes.packets,
                max_packets: self.config.max_pes_packets,
            });
        }
        pes.push_packet_ref(demuxed.packet_seq);

        match &mut pes.state {
            PesState::Header { buf, slices } => {
                let next_hdr_len = buf.len().saturating_add(pkt.payload.len());
                if next_hdr_len > self.config.max_pes_bytes {
                    return Err(MpegTsAdapterError::PesByteBudgetExceeded {
                        pid: pid_u16,
                        bytes: next_hdr_len,
                        max_bytes: self.config.max_pes_bytes,
                    });
                }
                self.check_total_budget(pkt.payload.len())?;
                buf.extend_from_slice(&pkt.payload);
                if !pkt.payload.is_empty() {
                    slices.push(PacketSliceRef {
                        packet_seq: demuxed.packet_seq,
                        byte_range: payload_base..(payload_base + pkt.payload.len()),
                    });
                }
                self.try_advance_pes(pkt.pid, demuxed.packet_seq, pes, on_frame)
            }
            PesState::Body {
                declared_payload_len,
                ..
            } => {
                let next_len = pes.bytes.len().saturating_add(pkt.payload.len());
                let allowed_append = match *declared_payload_len {
                    Some(declared) => declared
                        .saturating_sub(pes.bytes.len())
                        .min(pkt.payload.len()),
                    None => pkt.payload.len(),
                };
                if declared_payload_len.is_none() && next_len > self.config.max_pes_bytes {
                    return Err(MpegTsAdapterError::PesByteBudgetExceeded {
                        pid: pid_u16,
                        bytes: next_len,
                        max_bytes: self.config.max_pes_bytes,
                    });
                }
                self.check_total_budget(allowed_append)?;
                pes.bytes.extend_from_slice(&pkt.payload[..allowed_append]);
                if allowed_append > 0 {
                    pes.payload_slices.push(PacketSliceRef {
                        packet_seq: demuxed.packet_seq,
                        byte_range: payload_base..(payload_base + allowed_append),
                    });
                }
                if declared_payload_len.is_some_and(|declared| pes.bytes.len() >= declared) {
                    self.emit_pes(pkt.pid, pes, on_frame)
                } else {
                    self.pes_buffers.insert(pid_u16, pes);
                    Ok(())
                }
            }
        }
    }

    fn try_advance_pes<FF>(
        &mut self,
        pid: Pid,
        packet_seq: u64,
        mut pes: PesBuffer,
        on_frame: &mut FF,
    ) -> MpegTsAdapterResult<()>
    where
        FF: FnMut(DemuxedFrame),
    {
        let pid_u16 = pid.get();
        let (buf, slices) = match &mut pes.state {
            PesState::Header { buf, slices } => (buf, slices),
            PesState::Body { .. } => {
                self.pes_buffers.insert(pid_u16, pes);
                return Ok(());
            }
        };
        if buf.is_empty() {
            self.pes_buffers.insert(pid_u16, pes);
            return Ok(());
        }
        let frozen = buf.clone().freeze();
        let (header, rem) = match PesHeader::decode_prefix(frozen.clone()) {
            Ok(parsed) => parsed,
            Err(e) if e.is_truncated() && frozen.len() < MAX_PES_HEADER_BYTES => {
                self.pes_buffers.insert(pid_u16, pes);
                return Ok(());
            }
            Err(e) => {
                return Err(e).ctx(MpegTsAdapterError::DecodePes, |err| {
                    frame!("mpegts.pes.header", pid = pid_u16, packet_seq)
                        .with_reason(err.diagnostic())
                });
            }
        };
        if header.pes_scrambling_control != 0 {
            return Err(MpegTsAdapterError::ScrambledStreamUnsupported { pid: pid_u16 });
        }
        let declared_payload_len = header.payload_len();
        let payload_len = declared_payload_len.unwrap_or(rem.len());
        if payload_len > self.config.max_pes_bytes {
            return Err(MpegTsAdapterError::PesByteBudgetExceeded {
                pid: pid_u16,
                bytes: payload_len,
                max_bytes: self.config.max_pes_bytes,
            });
        }
        let header_consumed = frozen.len() - rem.len();
        let header_slices = sub_slices_in_payload(slices, 0..header_consumed);
        pes.header_slices = header_slices;
        let mut body_slices = sub_slices_in_payload(slices, header_consumed..frozen.len());
        let mut body = BytesMut::from(&frozen[header_consumed..]);
        if let Some(declared) = declared_payload_len
            && body.len() > declared
        {
            body.truncate(declared);
            body_slices = sub_slices_in_payload(&body_slices, 0..declared);
        }
        pes.bytes = body;
        pes.payload_slices = body_slices;
        pes.state = PesState::Body {
            header,
            declared_payload_len,
        };
        if declared_payload_len.is_some_and(|declared| pes.bytes.len() >= declared) {
            self.emit_pes(pid, pes, on_frame)
        } else {
            self.pes_buffers.insert(pid_u16, pes);
            Ok(())
        }
    }

    fn emit_pes<FF>(
        &mut self,
        pid: Pid,
        mut pes: PesBuffer,
        on_frame: &mut FF,
    ) -> MpegTsAdapterResult<()>
    where
        FF: FnMut(DemuxedFrame),
    {
        let Some(&codec) = self.streams.get(&pid.get()) else {
            return Ok(());
        };
        let (pts, dts) = match &pes.state {
            PesState::Body { header, .. } => (header.pts, header.dts),
            PesState::Header { .. } => return Ok(()),
        };
        match codec {
            StreamCodec::Vvc => {
                self.check_total_budget(pes.bytes.len())?;
                let stream = self.vvc.as_mut().expect("selected VVC stream owns its PID");
                stream
                    .push(
                        pid,
                        pes,
                        &self.config,
                        VvcOutput {
                            clock: &mut self.clock,
                            generation: &mut self.vvc_config_generation,
                            active_pes: &mut self.pes_buffers,
                            emit: on_frame,
                        },
                    )
                    .inspect_err(|_| self.discard_vvc(pid))
            }
            StreamCodec::H264 | StreamCodec::Hevc => {
                let raw_payload = std::mem::take(&mut pes.bytes).freeze();
                let (allow_vcl, dts_ns, pts_ns, dts_ticks_rel, pts_ticks_rel) = match pts {
                    Some(pts) => match self.clock.unwrap_pts_dts_opt(pts, dts)? {
                        Some((dts_abs, pts_abs, dts_ns, pts_ns)) => {
                            let origin = self.clock.origin_ticks().unwrap_or(dts_abs);
                            let dts_ticks_rel =
                                u64::try_from((dts_abs - origin).max(0)).unwrap_or(0);
                            let pts_ticks_rel =
                                u64::try_from((pts_abs - origin).max(0)).unwrap_or(0);
                            (true, dts_ns, pts_ns, dts_ticks_rel, pts_ticks_rel)
                        }
                        None => (false, 0, 0, 0, 0),
                    },
                    None => (false, 0, 0, 0, 0),
                };
                match codec {
                    StreamCodec::H264 => self.emit_h264(
                        pid,
                        &pes,
                        raw_payload,
                        allow_vcl,
                        dts_ns,
                        pts_ns,
                        dts_ticks_rel,
                        pts_ticks_rel,
                        on_frame,
                    ),
                    StreamCodec::Hevc => self.emit_hevc(
                        pid,
                        &pes,
                        raw_payload,
                        allow_vcl,
                        dts_ns,
                        pts_ns,
                        dts_ticks_rel,
                        pts_ticks_rel,
                        on_frame,
                    ),
                    _ => unreachable!(),
                }
            }
            StreamCodec::Aac | StreamCodec::Mp3 | StreamCodec::Ac3 | StreamCodec::Opus { .. } => {
                let raw_payload = std::mem::take(&mut pes.bytes).freeze();
                let pes_pts_abs = pts.map(|pts| self.clock.unwrap_abs_ticks_unanchored(pts));
                if pes_pts_abs.is_none()
                    && self
                        .audio_states
                        .get(&pid.get())
                        .and_then(|s| s.pes_pts_abs)
                        .is_none()
                {
                    return Ok(());
                }
                self.emit_audio(pid, codec, pes, raw_payload, pes_pts_abs, on_frame)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_h264<FF>(
        &mut self,
        pid: Pid,
        pes: &PesBuffer,
        raw: Bytes,
        allow_vcl: bool,
        dts_ns: u64,
        pts_ns: u64,
        dts_ticks_rel: u64,
        pts_ticks_rel: u64,
        on_frame: &mut FF,
    ) -> MpegTsAdapterResult<()>
    where
        FF: FnMut(DemuxedFrame),
    {
        let ranges = find_annexb_nalu_ranges(&raw);
        let mut nal_units = Vec::new();
        let mut is_keyframe = pes.random_access;
        let mut saw_vcl = false;
        let mut sps_updated = false;
        let mut pps_updated = false;
        let mut latest_sps_id = None;
        let mut slice_pps_id = None;

        let params = self.video_params.entry(pid.get()).or_default();
        for (_, nal_range) in ranges {
            if nal_range.is_empty() {
                continue;
            }
            let slice = raw.slice(nal_range);
            let nal = match NalUnit::decode_exact(slice.clone()) {
                Ok(n) => n,
                Err(_) => continue,
            };
            match nal.header.nal_unit_type {
                NALUType::SPS => {
                    if let Ok(sps) = Sps::try_from(&nal) {
                        let id = sps.seq_parameter_set_id;
                        latest_sps_id = Some(id);
                        if params.h264_sps.get(&id).map(Bytes::as_ref) != Some(slice.as_ref()) {
                            params.h264_sps.insert(id, slice);
                            sps_updated = true;
                        }
                    }
                }
                NALUType::PPS => {
                    let pps_chroma = peek_h264_pps_sps_id(&nal.body)
                        .and_then(|sps_id| params.h264_sps.get(&sps_id))
                        .and_then(|sps_bytes| NalUnit::decode_exact(sps_bytes.clone()).ok())
                        .and_then(|sps_nal| Sps::try_from(&sps_nal).ok())
                        .map(|sps| sps.chroma_format_idc_or_default())
                        .unwrap_or(ChromaFormatIdc::Chroma420);
                    if let Ok(pps) = Pps::try_from((pps_chroma, &nal)) {
                        let id = pps.pic_parameter_set_id;
                        if params.h264_pps.get(&id).map(Bytes::as_ref) != Some(slice.as_ref()) {
                            params.h264_pps.insert(id, slice);
                            pps_updated = true;
                        }
                    }
                }
                NALUType::IDRSlice => {
                    if slice_pps_id.is_none() {
                        slice_pps_id = peek_h264_slice_pps_id(&nal.body);
                    }
                    is_keyframe = true;
                    saw_vcl = true;
                }
                NALUType::NonIDRSlice
                | NALUType::DataPartitionASlice
                | NALUType::DataPartitionBSlice
                | NALUType::DataPartitionCSlice => {
                    if slice_pps_id.is_none() {
                        slice_pps_id = peek_h264_slice_pps_id(&nal.body);
                    }
                    saw_vcl = true;
                }
                _ => {}
            }
            nal_units.push(nal);
        }

        let slice_sps_id = slice_pps_id
            .and_then(|pps_id| params.h264_pps.get(&pps_id))
            .and_then(|pps_bytes| NalUnit::decode_exact(pps_bytes.clone()).ok())
            .and_then(|pps_nal| peek_h264_pps_sps_id(&pps_nal.body))
            .filter(|id| params.h264_sps.contains_key(id));
        let target_sps_id = slice_sps_id.or(latest_sps_id).or(params.active_h264_sps_id);
        let active_changed = target_sps_id.is_some() && params.active_h264_sps_id != target_sps_id;

        if (sps_updated || pps_updated || active_changed || params.last_h264_avcc.is_none())
            && !params.h264_sps.is_empty()
            && !params.h264_pps.is_empty()
        {
            let mut sps_list = Vec::with_capacity(params.h264_sps.len());
            let mut sps_chroma_by_id = HashMap::with_capacity(params.h264_sps.len());
            for (&sps_id, sps_bytes) in &params.h264_sps {
                if let Ok(sps_nal) = NalUnit::decode_exact(sps_bytes.clone())
                    && let Ok(sps) = Sps::try_from(&sps_nal)
                {
                    sps_chroma_by_id.insert(sps_id, sps.chroma_format_idc_or_default());
                    sps_list.push(sps);
                }
            }
            let mut pps_list = Vec::with_capacity(params.h264_pps.len());
            for pps_bytes in params.h264_pps.values() {
                if let Ok(pps_nal) = NalUnit::decode_exact(pps_bytes.clone())
                    && let Some(ref_sps_id) = peek_h264_pps_sps_id(&pps_nal.body)
                    && let Some(&chroma) = sps_chroma_by_id.get(&ref_sps_id)
                    && let Ok(pps) = Pps::try_from((chroma, &pps_nal))
                {
                    pps_list.push(pps);
                }
            }
            let active_sps = target_sps_id
                .and_then(|id| sps_list.iter().find(|s| s.seq_parameter_set_id == id))
                .or_else(|| sps_list.first());
            if let Some(active_sps) = active_sps
                && !pps_list.is_empty()
            {
                let active_sps_id = active_sps.seq_parameter_set_id;
                let compat = (u8::from(active_sps.constraint_set0_flag) << 7)
                    | (u8::from(active_sps.constraint_set1_flag) << 6)
                    | (u8::from(active_sps.constraint_set2_flag) << 5)
                    | (u8::from(active_sps.constraint_set3_flag) << 4)
                    | (u8::from(active_sps.constraint_set4_flag) << 3)
                    | (u8::from(active_sps.constraint_set5_flag) << 2);
                if let Ok(avcc) = AvcDecoderConfigurationRecord::try_from_parameter_sets(
                    [active_sps.profile_idc, compat, active_sps.level_idc],
                    &sps_list,
                    &pps_list,
                ) && let Ok(avcc_bytes) = wire_codec::WireEncode::encode_to_bytes(&avcc)
                    && (params.last_h264_avcc.as_ref() != Some(&avcc_bytes)
                        || params.active_h264_sps_id != Some(active_sps_id))
                {
                    params.last_h264_avcc = Some(avcc_bytes);
                    params.active_h264_sps_id = Some(active_sps_id);
                    let active_sps_cloned = active_sps.clone();
                    let active_pps_cloned = slice_pps_id
                        .and_then(|pps_id| {
                            pps_list.iter().find(|p| p.pic_parameter_set_id == pps_id)
                        })
                        .cloned();
                    let mut video_cfg = VideoConfig::from(avcc);
                    if let VideoConfig::H264(ref mut h264) = video_cfg {
                        h264.sps = Some(active_sps_cloned);
                        if let Some(pps) = active_pps_cloned {
                            h264.pps = Some(pps);
                        }
                        if let Some(ref avcc_rec) = h264.avc_decoder_configuration_record {
                            h264.sps_ext = avcc_rec.sps_ext_related.as_ref().and_then(|ext| {
                                ext.extensions()
                                    .iter()
                                    .find(|e| e.seq_parameter_set_id == u64::from(active_sps_id))
                                    .cloned()
                            });
                        }
                    }
                    on_frame(DemuxedFrame {
                        frame: MediaFrame::VideoConfig {
                            timestamp_nano: dts_ns,
                            config: Box::new(video_cfg),
                            layer_id: None,
                        },
                        pid,
                        physical_pid: pid,
                        vvc_config_generation: None,
                        pts_ticks_rel,
                        dts_ticks_rel,
                        is_inband_config: true,
                        packet_seqs: pes.packet_seqs.clone(),
                        pes_header_ref: pes.header_slices.first().cloned(),
                        payload_slices: Vec::new(),
                        framed_slices: Vec::new(),
                        after_discontinuity: pes.after_discontinuity,
                        vvc_source: None,
                        is_synthesized_config: true,
                    });
                }
            }
        }

        if !allow_vcl || !saw_vcl || nal_units.is_empty() {
            return Ok(());
        }
        on_frame(DemuxedFrame {
            frame: MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if is_keyframe {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::new(pts_ns, dts_ns),
                ),
                payload: VideoFrameUnit::H264 { nal_units },
            },
            pid,
            physical_pid: pid,
            vvc_config_generation: None,
            pts_ticks_rel,
            dts_ticks_rel,
            is_inband_config: false,
            packet_seqs: pes.packet_seqs.clone(),
            pes_header_ref: pes.header_slices.first().cloned(),
            payload_slices: pes.payload_slices.clone(),
            framed_slices: pes.payload_slices.clone(),
            after_discontinuity: pes.after_discontinuity,
            vvc_source: None,
            is_synthesized_config: false,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_hevc<FF>(
        &mut self,
        pid: Pid,
        pes: &PesBuffer,
        raw: Bytes,
        allow_vcl: bool,
        dts_ns: u64,
        pts_ns: u64,
        dts_ticks_rel: u64,
        pts_ticks_rel: u64,
        on_frame: &mut FF,
    ) -> MpegTsAdapterResult<()>
    where
        FF: FnMut(DemuxedFrame),
    {
        let ranges = find_annexb_nalu_ranges(&raw);
        let mut nal_units = Vec::new();
        let mut is_keyframe = pes.random_access;
        let mut saw_vcl = false;
        let mut ps_updated = false;
        let mut latest_sps_id = None;
        let mut slice_pps_id = None;

        let params = self.video_params.entry(pid.get()).or_default();
        for (_, nal_range) in ranges {
            if nal_range.is_empty() {
                continue;
            }
            let slice = raw.slice(nal_range);
            let nal = match HevcNalUnit::decode_exact(slice.clone()) {
                Ok(n) => n,
                Err(_) => continue,
            };
            match nal.header.nal_unit_type {
                HevcNaluType::VpsNut => {
                    if let Ok(vps) = HevcVps::try_from(&nal) {
                        let id = vps.vps_id.get();
                        if params.hevc_vps.get(&id).map(Bytes::as_ref) != Some(slice.as_ref()) {
                            params.hevc_vps.insert(id, slice);
                            ps_updated = true;
                        }
                    }
                }
                HevcNaluType::SpsNut => {
                    if let Ok(sps) = HevcSps::try_from(&nal) {
                        let id = sps.sps_id.get();
                        latest_sps_id = Some(id);
                        if params.hevc_sps.get(&id).map(Bytes::as_ref) != Some(slice.as_ref()) {
                            params.hevc_sps.insert(id, slice);
                            ps_updated = true;
                        }
                    }
                }
                HevcNaluType::PpsNut => {
                    if let Ok(pps) = HevcPps::try_from(&nal) {
                        let id = pps.pps_id.get();
                        if params.hevc_pps.get(&id).map(Bytes::as_ref) != Some(slice.as_ref()) {
                            params.hevc_pps.insert(id, slice);
                            ps_updated = true;
                        }
                    }
                }
                t if t.is_irap() => {
                    if slice_pps_id.is_none() {
                        slice_pps_id = peek_hevc_slice_pps_id(t, &nal.payload);
                    }
                    is_keyframe = true;
                    saw_vcl = true;
                }
                t if t.is_vcl() => {
                    if slice_pps_id.is_none() {
                        slice_pps_id = peek_hevc_slice_pps_id(t, &nal.payload);
                    }
                    saw_vcl = true;
                }
                _ => {}
            }
            nal_units.push(nal);
        }

        let slice_sps_id = slice_pps_id
            .and_then(|pps_id| params.hevc_pps.get(&pps_id))
            .and_then(|pps_bytes| HevcNalUnit::decode_exact(pps_bytes.clone()).ok())
            .and_then(|pps_nal| HevcPps::try_from(&pps_nal).ok())
            .map(|pps| pps.sps_id.get())
            .filter(|id| params.hevc_sps.contains_key(id));
        let target_sps_id = slice_sps_id.or(latest_sps_id).or(params.active_hevc_sps_id);
        let active_changed = target_sps_id.is_some() && params.active_hevc_sps_id != target_sps_id;

        if (ps_updated || active_changed || params.last_hevc_hvcc.is_none())
            && !params.hevc_vps.is_empty()
            && !params.hevc_sps.is_empty()
            && !params.hevc_pps.is_empty()
        {
            let vps_list: Vec<Bytes> = params.hevc_vps.values().cloned().collect();
            let sps_list: Vec<Bytes> = params.hevc_sps.values().cloned().collect();
            let pps_list: Vec<Bytes> = params.hevc_pps.values().cloned().collect();
            let active_sps_bytes = target_sps_id
                .and_then(|id| params.hevc_sps.get(&id))
                .or_else(|| sps_list.first());
            if let Some(active_sps_bytes) = active_sps_bytes
                && let Ok(sps_nal) = HevcNalUnit::decode_exact(active_sps_bytes.clone())
                && let Ok(parsed_sps) = HevcSps::try_from(&sps_nal)
                && let Ok(hvcc) = HevcDecoderConfigurationRecord::try_from_parameter_sets(
                    vps_list,
                    sps_list,
                    pps_list,
                    &parsed_sps,
                )
                && let Ok(hvcc_bytes) = wire_codec::WireEncode::encode_to_bytes(&hvcc)
                && (params.last_hevc_hvcc.as_ref() != Some(&hvcc_bytes)
                    || params.active_hevc_sps_id != Some(parsed_sps.sps_id.get()))
            {
                let active_sps_id = parsed_sps.sps_id.get();
                params.last_hevc_hvcc = Some(hvcc_bytes);
                params.active_hevc_sps_id = Some(active_sps_id);
                let config = HevcVideoConfig {
                    vps: None,
                    sps: Some(parsed_sps),
                    pps: None,
                    hvcc: Some(hvcc),
                };
                on_frame(DemuxedFrame {
                    frame: MediaFrame::VideoConfig {
                        timestamp_nano: dts_ns,
                        config: Box::new(VideoConfig::Hevc(Box::new(config))),
                        layer_id: None,
                    },
                    pid,
                    physical_pid: pid,
                    vvc_config_generation: None,
                    pts_ticks_rel,
                    dts_ticks_rel,
                    is_inband_config: true,
                    packet_seqs: pes.packet_seqs.clone(),
                    pes_header_ref: pes.header_slices.first().cloned(),
                    payload_slices: Vec::new(),
                    framed_slices: Vec::new(),
                    after_discontinuity: pes.after_discontinuity,
                    vvc_source: None,
                    is_synthesized_config: true,
                });
            }
        }

        if !allow_vcl || !saw_vcl || nal_units.is_empty() {
            return Ok(());
        }
        on_frame(DemuxedFrame {
            frame: MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::HEVC,
                    if is_keyframe {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::new(pts_ns, dts_ns),
                ),
                payload: VideoFrameUnit::Hevc { nal_units },
            },
            pid,
            physical_pid: pid,
            vvc_config_generation: None,
            pts_ticks_rel,
            dts_ticks_rel,
            is_inband_config: false,
            packet_seqs: pes.packet_seqs.clone(),
            pes_header_ref: pes.header_slices.first().cloned(),
            payload_slices: pes.payload_slices.clone(),
            framed_slices: pes.payload_slices.clone(),
            after_discontinuity: pes.after_discontinuity,
            vvc_source: None,
            is_synthesized_config: false,
        });
        Ok(())
    }

    fn emit_audio<FF>(
        &mut self,
        pid: Pid,
        codec: StreamCodec,
        pes: PesBuffer,
        raw: Bytes,
        pes_pts_abs: Option<i128>,
        on_frame: &mut FF,
    ) -> MpegTsAdapterResult<()>
    where
        FF: FnMut(DemuxedFrame),
    {
        self.check_total_budget(raw.len())?;
        let state = self.audio_states.entry(pid.get()).or_default();
        if state.buf.len().saturating_add(raw.len()) > self.config.max_pes_bytes {
            let bytes = state.buf.len().saturating_add(raw.len());
            state.clear();
            return Err(MpegTsAdapterError::PesByteBudgetExceeded {
                pid: pid.get(),
                bytes,
                max_bytes: self.config.max_pes_bytes,
            });
        }
        let anchor_offset = state.buf.len();
        if let Some(pts_abs) = pes_pts_abs {
            state.pts_markers.push((anchor_offset, pts_abs));
            if state.pes_pts_abs.is_none() {
                state.pes_pts_abs = Some(pts_abs);
                state.pes_pts_samples_emitted = 0;
                state.pes_pts_anchor_offset = anchor_offset;
            }
        }
        state.buf.extend_from_slice(&raw);
        for slice in pes.payload_slices {
            state.map.push(slice);
        }
        if pes.after_discontinuity {
            state.pending_after_disc = true;
        }

        let mut adts_resync_bytes = 0usize;
        loop {
            // Consume all PTS markers anchored at the current buffer head.
            while let Some(&(off, abs)) = state.pts_markers.first()
                && off == 0
            {
                state.pes_pts_abs = Some(abs);
                state.pes_pts_samples_emitted = 0;
                state.pts_markers.remove(0);
            }
            let Some(anchor_pts) = state.pes_pts_abs.or(pes_pts_abs) else {
                break;
            };
            match codec {
                StreamCodec::Aac => {
                    let Some(skip) = find_adts_sync(&state.buf) else {
                        break;
                    };
                    if skip > 0 {
                        state.drain_prefix(skip);
                    }
                    if state.buf.len() < 7 {
                        break;
                    }
                    let hdr = match codec_aac::adts::AdtsHeader::parse(&state.buf) {
                        Ok(h) => h,
                        Err(e) => {
                            adts_resync_bytes += 1;
                            if adts_resync_bytes > MAX_ADTS_RESYNC_BYTES {
                                return Err(e).ctx(
                                    MpegTsAdapterError::DecodeAudioAccessUnit,
                                    |err| {
                                        frame!(
                                            "mpegts.demux.adts",
                                            pid = pid.get(),
                                            skipped = adts_resync_bytes
                                        )
                                        .with_reason(err.diagnostic())
                                    },
                                );
                            }
                            state.drain_prefix(1);
                            continue;
                        }
                    };
                    let frame_len = hdr.aac_frame_length;
                    if frame_len < hdr.payload_offset() {
                        adts_resync_bytes += 1;
                        if adts_resync_bytes > MAX_ADTS_RESYNC_BYTES {
                            return Err(codec_aac::errors::AACCodecError::InvalidSyntax(
                                "ADTS frame length smaller than header",
                            ))
                            .ctx(
                                MpegTsAdapterError::DecodeAudioAccessUnit,
                                |err| {
                                    frame!(
                                        "mpegts.demux.adts",
                                        pid = pid.get(),
                                        frame_len,
                                        skipped = adts_resync_bytes
                                    )
                                    .with_reason(err.diagnostic())
                                },
                            );
                        }
                        state.drain_prefix(1);
                        continue;
                    }
                    if state.buf.len() < frame_len {
                        break;
                    }
                    let frame_bytes = Bytes::copy_from_slice(&state.buf[..frame_len]);
                    let adts = match AdtsFrame::parse(&frame_bytes) {
                        Ok(f) => {
                            adts_resync_bytes = 0;
                            f
                        }
                        Err(e) => {
                            adts_resync_bytes += 1;
                            if adts_resync_bytes > MAX_ADTS_RESYNC_BYTES {
                                return Err(e).ctx(
                                    MpegTsAdapterError::DecodeAudioAccessUnit,
                                    |err| {
                                        frame!(
                                            "mpegts.demux.adts",
                                            pid = pid.get(),
                                            skipped = adts_resync_bytes
                                        )
                                        .with_reason(err.diagnostic())
                                    },
                                );
                            }
                            state.drain_prefix(1);
                            continue;
                        }
                    };
                    let payload_off = adts.header.payload_offset();
                    let raw_block = frame_bytes.slice(payload_off..frame_len);
                    let framed_slices = state.map.sub_slices(0..frame_len);
                    let payload_slices = state.map.sub_slices(payload_off..frame_len);
                    let packet_seqs = state.map.distinct_packets(&framed_slices);
                    let sample_rate = adts.header.sampling_frequency_index.hz();
                    state.sample_rate = sample_rate;
                    let sample_ts = self.clock.audio_sample_ns_opt(
                        anchor_pts,
                        state.pes_pts_samples_emitted,
                        sample_rate,
                    )?;
                    let channels = adts
                        .header
                        .channels()
                        .map(|c| ChannelLayout::from_count(c as u8))
                        .unwrap_or(ChannelLayout::Stereo);
                    state.pes_pts_samples_emitted += 1024 * adts.header.block_count() as u64;
                    state.drain_prefix(frame_len);
                    let Some((ts_ns, ticks_rel)) = sample_ts else {
                        continue;
                    };
                    self.clock.mark_anchored();
                    let after_disc = std::mem::take(&mut state.pending_after_disc);

                    if let Ok(Some(asc_vec)) =
                        adts.header.audio_specific_config_with_pce(&raw_block)
                    {
                        let asc_bytes = Bytes::from(asc_vec);
                        if state.last_config_bytes.as_ref() != Some(&asc_bytes)
                            && let Ok(asc) = AudioSpecificConfig::parse(&asc_bytes)
                        {
                            state.last_config_bytes = Some(asc_bytes);
                            let cfg = AudioConfig::AAC(Box::new(asc));
                            if let Ok(fmt) = cfg.audio_format() {
                                on_frame(DemuxedFrame {
                                    frame: MediaFrame::AudioConfig {
                                        timestamp_nano: ts_ns,
                                        audio_format: fmt,
                                        config: Box::new(cfg),
                                    },
                                    pid,
                                    physical_pid: pid,
                                    vvc_config_generation: None,
                                    pts_ticks_rel: ticks_rel,
                                    dts_ticks_rel: ticks_rel,
                                    is_inband_config: true,
                                    packet_seqs: packet_seqs.clone(),
                                    pes_header_ref: pes.header_slices.first().cloned(),
                                    payload_slices: Vec::new(),
                                    framed_slices: Vec::new(),
                                    after_discontinuity: after_disc,
                                    vvc_source: None,
                                    is_synthesized_config: true,
                                });
                            }
                        }
                    }

                    on_frame(DemuxedFrame {
                        frame: MediaFrame::Audio {
                            frame_info: AudioFrameInfo::new(
                                AudioCodecCommon::AAC,
                                FrameType::CodedFrames,
                                SampleRate::from_hz(sample_rate),
                                SampleFormat::S16,
                                channels,
                                ts_ns,
                            ),
                            payload: raw_block,
                        },
                        pid,
                        physical_pid: pid,
                        vvc_config_generation: None,
                        pts_ticks_rel: ticks_rel,
                        dts_ticks_rel: ticks_rel,
                        is_inband_config: false,
                        packet_seqs,
                        pes_header_ref: pes.header_slices.first().cloned(),
                        payload_slices,
                        framed_slices,
                        after_discontinuity: after_disc,
                        vvc_source: None,
                        is_synthesized_config: false,
                    });
                }
                StreamCodec::Mp3 => {
                    if state.buf.len() < Mp3Header::LEN {
                        break;
                    }
                    let frame_len = match Mp3Frame::peek_frame_len(&state.buf) {
                        Ok(Some(len)) => len,
                        Ok(None) => break,
                        Err(_) => {
                            state.drain_prefix(1);
                            continue;
                        }
                    };
                    if state.buf.len() < frame_len {
                        break;
                    }
                    let raw_frame = Bytes::copy_from_slice(&state.buf[..frame_len]);
                    let mp3 = match Mp3Frame::decode_exact(raw_frame.clone()) {
                        Ok(f) => f,
                        Err(_) => {
                            state.drain_prefix(1);
                            continue;
                        }
                    };
                    let cfg = mp3.config();
                    let cfg_key = Bytes::copy_from_slice(&raw_frame[..3]);
                    let payload_slices = state.map.sub_slices(0..frame_len);
                    let packet_seqs = state.map.distinct_packets(&payload_slices);
                    let sample_ts = self.clock.audio_sample_ns_opt(
                        anchor_pts,
                        state.pes_pts_samples_emitted,
                        cfg.sample_rate(),
                    )?;
                    state.pes_pts_samples_emitted += u64::from(cfg.samples_per_frame());
                    state.drain_prefix(frame_len);
                    let Some((ts_ns, ticks_rel)) = sample_ts else {
                        continue;
                    };
                    self.clock.mark_anchored();
                    let after_disc = std::mem::take(&mut state.pending_after_disc);

                    if state.last_config_bytes.as_ref() != Some(&cfg_key) {
                        state.last_config_bytes = Some(cfg_key);
                        let audio_cfg = AudioConfig::Mp3(cfg);
                        if let Ok(fmt) = audio_cfg.audio_format() {
                            on_frame(DemuxedFrame {
                                frame: MediaFrame::AudioConfig {
                                    timestamp_nano: ts_ns,
                                    audio_format: fmt,
                                    config: Box::new(audio_cfg),
                                },
                                pid,
                                physical_pid: pid,
                                vvc_config_generation: None,
                                pts_ticks_rel: ticks_rel,
                                dts_ticks_rel: ticks_rel,
                                is_inband_config: true,
                                packet_seqs: packet_seqs.clone(),
                                pes_header_ref: pes.header_slices.first().cloned(),
                                payload_slices: Vec::new(),
                                framed_slices: Vec::new(),
                                after_discontinuity: after_disc,
                                vvc_source: None,
                                is_synthesized_config: true,
                            });
                        }
                    }

                    on_frame(DemuxedFrame {
                        frame: MediaFrame::Audio {
                            frame_info: AudioFrameInfo::new(
                                AudioCodecCommon::MP3,
                                FrameType::CodedFrames,
                                SampleRate::from_hz(cfg.sample_rate()),
                                SampleFormat::S16,
                                ChannelLayout::from_count(cfg.channels()),
                                ts_ns,
                            ),
                            payload: raw_frame,
                        },
                        pid,
                        physical_pid: pid,
                        vvc_config_generation: None,
                        pts_ticks_rel: ticks_rel,
                        dts_ticks_rel: ticks_rel,
                        is_inband_config: false,
                        packet_seqs,
                        pes_header_ref: pes.header_slices.first().cloned(),
                        payload_slices: payload_slices.clone(),
                        framed_slices: payload_slices,
                        after_discontinuity: after_disc,
                        vvc_source: None,
                        is_synthesized_config: false,
                    });
                }
                StreamCodec::Ac3 => {
                    if state.buf.len() < 7 {
                        break;
                    }
                    let frame_len = match Ac3Frame::peek_frame_len(&state.buf) {
                        Ok(Some(len)) => len,
                        Ok(None) => break,
                        Err(_) => {
                            state.drain_prefix(1);
                            continue;
                        }
                    };
                    if state.buf.len() < frame_len {
                        break;
                    }
                    let raw_frame = Bytes::copy_from_slice(&state.buf[..frame_len]);
                    let ac3 = match Ac3Frame::decode_exact(raw_frame.clone()) {
                        Ok(f) => f,
                        Err(_) => {
                            state.drain_prefix(1);
                            continue;
                        }
                    };
                    let cfg = ac3.config();
                    let cfg_key =
                        Bytes::from(vec![cfg.fscod(), cfg.acmod(), u8::from(cfg.lfeon())]);
                    let payload_slices = state.map.sub_slices(0..frame_len);
                    let packet_seqs = state.map.distinct_packets(&payload_slices);
                    let sample_ts = self.clock.audio_sample_ns_opt(
                        anchor_pts,
                        state.pes_pts_samples_emitted,
                        cfg.sample_rate(),
                    )?;
                    state.pes_pts_samples_emitted += 1536;
                    state.drain_prefix(frame_len);
                    let Some((ts_ns, ticks_rel)) = sample_ts else {
                        continue;
                    };
                    self.clock.mark_anchored();
                    let after_disc = std::mem::take(&mut state.pending_after_disc);

                    if state.last_config_bytes.as_ref() != Some(&cfg_key) {
                        state.last_config_bytes = Some(cfg_key);
                        let audio_cfg = AudioConfig::Ac3(cfg);
                        if let Ok(fmt) = audio_cfg.audio_format() {
                            on_frame(DemuxedFrame {
                                frame: MediaFrame::AudioConfig {
                                    timestamp_nano: ts_ns,
                                    audio_format: fmt,
                                    config: Box::new(audio_cfg),
                                },
                                pid,
                                physical_pid: pid,
                                vvc_config_generation: None,
                                pts_ticks_rel: ticks_rel,
                                dts_ticks_rel: ticks_rel,
                                is_inband_config: true,
                                packet_seqs: packet_seqs.clone(),
                                pes_header_ref: pes.header_slices.first().cloned(),
                                payload_slices: Vec::new(),
                                framed_slices: Vec::new(),
                                after_discontinuity: after_disc,
                                vvc_source: None,
                                is_synthesized_config: true,
                            });
                        }
                    }

                    on_frame(DemuxedFrame {
                        frame: MediaFrame::Audio {
                            frame_info: AudioFrameInfo::new(
                                AudioCodecCommon::AC3,
                                FrameType::CodedFrames,
                                SampleRate::from_hz(cfg.sample_rate()),
                                SampleFormat::S16,
                                ChannelLayout::from(&cfg),
                                ts_ns,
                            ),
                            payload: raw_frame,
                        },
                        pid,
                        physical_pid: pid,
                        vvc_config_generation: None,
                        pts_ticks_rel: ticks_rel,
                        dts_ticks_rel: ticks_rel,
                        is_inband_config: false,
                        packet_seqs,
                        pes_header_ref: pes.header_slices.first().cloned(),
                        payload_slices: payload_slices.clone(),
                        framed_slices: payload_slices,
                        after_discontinuity: after_disc,
                        vvc_source: None,
                        is_synthesized_config: false,
                    });
                }
                StreamCodec::Opus {
                    channel_config_code,
                } => {
                    if state.buf.len() < 3 {
                        break;
                    }
                    let mut reader = wire_codec::ByteReader::from_slice(&state.buf[..]);
                    let (ctrl, hdr_consumed) = match OpusAudioHeader::decode(&mut reader) {
                        Ok(hdr) => (hdr, state.buf.len() - reader.remaining()),
                        Err(e) if e.is_truncated() => break,
                        Err(e) => {
                            return Err(e).ctx(MpegTsAdapterError::DecodeAudioAccessUnit, |err| {
                                frame!("mpegts.demux.opus_header", pid = pid.get())
                                    .with_reason(err.diagnostic())
                            });
                        }
                    };
                    let total_len = hdr_consumed + ctrl.au_size;
                    if state.buf.len() < total_len {
                        break;
                    }
                    let au_bytes = Bytes::copy_from_slice(&state.buf[hdr_consumed..total_len]);
                    let framed_slices = state.map.sub_slices(0..total_len);
                    let payload_slices = state.map.sub_slices(hdr_consumed..total_len);
                    let packet_seqs = state.map.distinct_packets(&framed_slices);
                    let opus_cfg = opus_config_from_pmt(channel_config_code, ctrl.start_trim);
                    let stream_count = opus_cfg
                        .channel_mapping
                        .as_ref()
                        .map_or(NonZeroU8::MIN, OpusChannelMapping::stream_count);
                    let samples_48k = OpusAccessUnit::samples_48k(&au_bytes, stream_count).ctx(
                        MpegTsAdapterError::DecodeAudioAccessUnit,
                        |e| {
                            frame!("mpegts.demux.opus", pid = pid.get()).with_reason(e.diagnostic())
                        },
                    )?;
                    let sample_ts = self.clock.audio_sample_ns_opt(
                        anchor_pts,
                        state.pes_pts_samples_emitted,
                        48_000,
                    )?;
                    state.pes_pts_samples_emitted += u64::from(samples_48k);
                    state.drain_prefix(total_len);
                    let Some((ts_ns, ticks_rel)) = sample_ts else {
                        continue;
                    };
                    self.clock.mark_anchored();
                    let after_disc = std::mem::take(&mut state.pending_after_disc);

                    if !state.emitted_opus_config {
                        state.emitted_opus_config = true;
                        let audio_cfg = AudioConfig::Opus(opus_cfg.clone());
                        if let Ok(fmt) = audio_cfg.audio_format() {
                            on_frame(DemuxedFrame {
                                frame: MediaFrame::AudioConfig {
                                    timestamp_nano: ts_ns,
                                    audio_format: fmt,
                                    config: Box::new(audio_cfg),
                                },
                                pid,
                                physical_pid: pid,
                                vvc_config_generation: None,
                                pts_ticks_rel: ticks_rel,
                                dts_ticks_rel: ticks_rel,
                                is_inband_config: true,
                                packet_seqs: packet_seqs.clone(),
                                pes_header_ref: pes.header_slices.first().cloned(),
                                payload_slices: Vec::new(),
                                framed_slices: Vec::new(),
                                after_discontinuity: after_disc,
                                vvc_source: None,
                                is_synthesized_config: true,
                            });
                        }
                    }

                    on_frame(DemuxedFrame {
                        frame: MediaFrame::Audio {
                            frame_info: AudioFrameInfo::new(
                                AudioCodecCommon::OPUS,
                                FrameType::CodedFrames,
                                SampleRate::Hz48000,
                                SampleFormat::S16,
                                opus_cfg.channels,
                                ts_ns,
                            ),
                            payload: au_bytes,
                        },
                        pid,
                        physical_pid: pid,
                        vvc_config_generation: None,
                        pts_ticks_rel: ticks_rel,
                        dts_ticks_rel: ticks_rel,
                        is_inband_config: false,
                        packet_seqs,
                        pes_header_ref: pes.header_slices.first().cloned(),
                        payload_slices,
                        framed_slices,
                        after_discontinuity: after_disc,
                        vvc_source: None,
                        is_synthesized_config: false,
                    });
                }
                _ => break,
            }
        }
        Ok(())
    }
}

fn find_adts_sync(buf: &[u8]) -> Option<usize> {
    if buf.len() < 2 {
        return None;
    }
    for i in 0..=buf.len() - 2 {
        if codec_aac::adts::AdtsHeader::has_syncword(&buf[i..]) {
            return Some(i);
        }
    }
    None
}

fn opus_config_from_pmt(channel_config_code: u8, start_trim: Option<u16>) -> OpusConfig {
    let pre_skip = start_trim.unwrap_or(0);
    let head = match channel_config_code {
        1 => OpusHead::mono_48k(pre_skip),
        0 | 2 | 0x80 | 0x81 => OpusHead::stereo_48k(pre_skip),
        3..=8 => OpusHead::with_channels_and_sample_rate(channel_config_code, 48_000, pre_skip)
            .unwrap_or_else(|_| OpusHead::stereo_48k(pre_skip)),
        _ => OpusHead::stereo_48k(pre_skip),
    };
    OpusConfig::from_opus_head(&head)
}

fn peek_h264_pps_sps_id(rbsp_payload: &[u8]) -> Option<u8> {
    let mut br = RbspBitReader::new(rbsp_payload);
    let _pps_id = br.read_ue().ok()?;
    u8::try_from(br.read_ue().ok()?).ok()
}

fn peek_h264_slice_pps_id(rbsp_payload: &[u8]) -> Option<u8> {
    let mut br = RbspBitReader::new(rbsp_payload);
    let _first_mb_in_slice = br.read_ue().ok()?;
    let _slice_type = br.read_ue().ok()?;
    u8::try_from(br.read_ue().ok()?).ok()
}

fn peek_hevc_slice_pps_id(nal_type: HevcNaluType, rbsp_payload: &[u8]) -> Option<u8> {
    let mut br = RbspBitReader::new(rbsp_payload);
    let first_slice_segment_in_pic_flag = br.read_bit().ok()?;
    if nal_type.is_irap() {
        let _no_output_of_prior_pics_flag = br.read_bit().ok()?;
    }
    if !first_slice_segment_in_pic_flag {
        return None;
    }
    u8::try_from(br.read_ue().ok()?).ok()
}

#[allow(clippy::too_many_arguments)]
fn feed_psi(
    asm: &mut PsiAssembler,
    demuxed: &DemuxedTsPacket,
    payload_base: usize,
    max_bytes: usize,
    remaining_total: usize,
    max_total: usize,
    current_total: usize,
    strict_eof: bool,
) -> MpegTsAdapterResult<Vec<(Bytes, Vec<PacketSliceRef>)>> {
    let pkt = &demuxed.packet;
    let mut completed = Vec::new();
    let payload = &pkt.payload;

    let check_append = |add_len: usize, asm: &mut PsiAssembler| -> MpegTsAdapterResult<()> {
        let next_sec = asm.buf.len().saturating_add(add_len);
        if next_sec > max_bytes {
            asm.clear();
            return Err(MpegTsAdapterError::PsiSectionBudgetExceeded {
                pid: pkt.pid.get(),
                bytes: next_sec,
                max_bytes,
            });
        }
        if add_len > remaining_total {
            asm.clear();
            return Err(MpegTsAdapterError::TotalBufferBudgetExceeded {
                bytes: current_total.saturating_add(add_len),
                max_bytes: max_total,
            });
        }
        Ok(())
    };

    if pkt.payload_unit_start_indicator {
        let (filler, rest) =
            strip_psi_pointer(payload).ctx(MpegTsAdapterError::DecodePsi, |e| {
                frame!(
                    "mpegts.psi.pointer",
                    pid = pkt.pid.get(),
                    packet_seq = demuxed.packet_seq
                )
                .with_reason(e.diagnostic())
            })?;
        let rest_offset = payload_base + 1 + filler.len();
        if asm.active && !filler.is_empty() {
            check_append(filler.len(), asm)?;
            asm.buf.extend_from_slice(filler);
            asm.slices.push(PacketSliceRef {
                packet_seq: demuxed.packet_seq,
                byte_range: (payload_base + 1)..rest_offset,
            });
            asm.last_packet_seq = demuxed.packet_seq;
            if let Some(total) = psi_section_total_len(&asm.buf)?
                && asm.buf.len() >= total
            {
                let sec = asm.buf.split_to(total).freeze();
                let slices = sub_slices_in_payload(&asm.slices, 0..total);
                completed.push((sec, slices));
            }
        }
        if strict_eof && asm.active && !asm.buf.is_empty() {
            let buffered_bytes = asm.buf.len();
            asm.clear();
            return Err(MpegTsAdapterError::TruncatedAtEof {
                pid: pkt.pid.get(),
                buffered_bytes,
            });
        }
        asm.clear();
        if rest.is_empty() || rest[0] == 0xFF {
            return Ok(completed);
        }
        asm.active = true;
        asm.last_packet_seq = demuxed.packet_seq;
        let mut cursor = 0usize;
        while cursor < rest.len() && rest[cursor] != 0xFF {
            let avail = &rest[cursor..];
            if avail.len() < 3 {
                check_append(avail.len(), asm)?;
                asm.buf.extend_from_slice(avail);
                asm.slices.push(PacketSliceRef {
                    packet_seq: demuxed.packet_seq,
                    byte_range: (rest_offset + cursor)..(rest_offset + rest.len()),
                });
                return Ok(completed);
            }
            let total = psi_section_total_len(avail)?.expect("len >= 3");
            if total > max_bytes {
                asm.clear();
                return Err(MpegTsAdapterError::PsiSectionBudgetExceeded {
                    pid: pkt.pid.get(),
                    bytes: total,
                    max_bytes,
                });
            }
            if avail.len() >= total {
                completed.push((
                    Bytes::copy_from_slice(&avail[..total]),
                    vec![PacketSliceRef {
                        packet_seq: demuxed.packet_seq,
                        byte_range: (rest_offset + cursor)..(rest_offset + cursor + total),
                    }],
                ));
                cursor += total;
                asm.active = false;
            } else {
                check_append(avail.len(), asm)?;
                asm.active = true;
                asm.buf.extend_from_slice(avail);
                asm.slices.push(PacketSliceRef {
                    packet_seq: demuxed.packet_seq,
                    byte_range: (rest_offset + cursor)..(rest_offset + rest.len()),
                });
                return Ok(completed);
            }
        }
        return Ok(completed);
    }

    if !asm.active {
        return Ok(completed);
    }
    check_append(payload.len(), asm)?;
    asm.buf.extend_from_slice(payload);
    asm.slices.push(PacketSliceRef {
        packet_seq: demuxed.packet_seq,
        byte_range: payload_base..(payload_base + payload.len()),
    });
    asm.last_packet_seq = demuxed.packet_seq;
    if let Some(total) = psi_section_total_len(&asm.buf)?
        && asm.buf.len() >= total
    {
        let sec = asm.buf.split_to(total).freeze();
        let slices = sub_slices_in_payload(&asm.slices, 0..total);
        asm.clear();
        completed.push((sec, slices));
    }
    Ok(completed)
}

trait SpsChromaFallback {
    fn chroma_format_idc_or_default(&self) -> ChromaFormatIdc;
}

impl SpsChromaFallback for Sps {
    fn chroma_format_idc_or_default(&self) -> ChromaFormatIdc {
        self.get_chroma_format_idc()
            .unwrap_or(ChromaFormatIdc::Chroma420)
    }
}
