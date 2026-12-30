//! Pure Sans-I/O multi-codec RTP <-> `MediaFrame` track bridge engines shared across
//! RTSP (`ANNOUNCE`/`PLAY`) and WebRTC (`WHIP`/`WHEP`).

use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, Instant},
};

use codec_common::audio::{AudioConfig, AudioFormat, ChannelLayout, SampleFormat};
use codec_common::errors::CodecCommonError;
use media_core::MediaFrame;
use rtp_formats::{
    codec::{
        av1::{RtpAv1Packetizer, RtpAv1Sequencer},
        framed_audio::FramedAudioPacketizer,
        h264::packet::{packetizer::RtpH264PacketPacketizer, sequencer::RtpH264Sequencer},
        hevc::{RtpHevcPacketizer, RtpHevcSequencer},
        mpeg4_generic::packet::{
            packetizer::RtpMpeg4GenericPacketPacketizer, sequencer::RtpMpeg4GenericSequencer,
        },
        opus::{RtpOpusPacketizer, RtpOpusSequencer},
        sample_audio::{RtpSampleAudioPacketizer, RtpSampleAudioSequencer, SampleAudioKind},
        telephone_event::{DtmfToneEvent, RtpDtmfPacketizer, RtpDtmfSequencer, TelephoneEventFmtp},
        vp8::{RtpVp8Packetizer, RtpVp8Sequencer},
        vp9::{RtpVp9Packetizer, RtpVp9Sequencer},
        vvc::{RtpVvcApsSource, RtpVvcPacketizer, RtpVvcSequencer},
    },
    packet::{
        RtpTrivialPacket,
        packetizer::RtpTrivialPacketPacketizer,
        sequencer::{
            PacketOrigins, ParameterBinding, ParameterChanges, ParameterOrigins, ReorderDecision,
            RepairSlot, RtpBufferAudioItem, RtpBufferItem, RtpBufferVideoItem,
            RtpBufferedSequencer, RtpTrivialSequencer, SequencerGapWatchdog,
        },
    },
    payload_types::RtpCodec,
    rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket},
};
use sdp_formats::{
    attributes::{fmtp::FormatParameters, rtpmap::RtpMap},
    session::SDPMediaType,
};

use yams_diagnostics::{
    Diagnostic, DiagnosticReport, DiagnosticSamples, FailureCount, ResultExt, SampleLevel, frame,
    reason,
};

mod interleave;
mod vvc_clock;

pub use interleave::RtpAvInterleave;

use crate::{
    errors::{RtpAdapterError, RtpAdapterResult},
    extract_inband_video_config, frame_from_rtp,
    framed_audio::{AudioSequencer, AudioSpec},
    media_frame_to_rtp_packetizer_item,
    sdp::{PreparedPayload, RtpTrackSpec},
};

#[derive(Debug)]
pub struct RtpIngestFrame {
    pub frame: MediaFrame,
    /// Access-unit clock position. None for out-of-band SDP configuration.
    pub rtp_timestamp: Option<u32>,
    /// Original header timestamp. Never a unique packet identity.
    pub packet_timestamp: Option<u32>,
    /// Exact contributors in transmission order for a traced VVC AU.
    pub packet_sequences: Option<Arc<[u16]>>,
    /// For VVC video, the suffix APS ranges carried for later pictures.
    /// For a configuration, additional earlier ranges that supplied its
    /// active suffixes. The triggering AU keeps its own timestamp above.
    pub vvc_aps_sources: Option<Arc<[RtpVvcApsSource]>>,
    /// Traced inputs actually assembled by the payload reader, when available.
    pub origins: PacketOrigins,
    /// Independent from the picture's contributors, including for a
    /// configuration released by a later, unrelated packet.
    pub parameters: Option<RtpParameterTrace>,
}

/// The first observed ingress of the reader names its table. Gaps advance
/// only in committed order. Revisions advance only on emitted configurations.
#[derive(Debug, Clone, Copy)]
pub struct RtpParameterScope {
    pub table: u64,
    pub epoch: u64,
    pub revision: u64,
}

/// The reader has already committed its decisions, but a sample can still
/// be filtered by delivery policy. Keep those changes until the first
/// configuration or picture that can carry them in committed order.
struct ParameterDelivery {
    scope: RtpParameterScope,
    committed: u64,
    pending: ParameterChanges,
}

impl ParameterDelivery {
    fn publish(
        &mut self,
        record: RtpParameterRecord,
        binding: u64,
        changes: ParameterChanges,
    ) -> RtpParameterTrace {
        if !matches!(record, RtpParameterRecord::Picture { .. }) {
            self.scope.revision += 1;
        }
        let start = self.committed;
        self.committed += changes.total();
        RtpParameterTrace {
            scope: self.scope,
            record,
            binding,
            commits: start..self.committed,
            changes,
        }
    }

    fn configuration(&mut self, input: &mut ParameterBinding) -> RtpParameterTrace {
        self.pending.append(std::mem::take(&mut input.prefix));
        self.pending.bind(&input.config, None);
        let changes = std::mem::take(&mut self.pending);
        self.publish(
            RtpParameterRecord::Configuration(std::mem::take(&mut input.config)),
            input.version,
            changes,
        )
    }

    fn picture(&mut self, mut input: ParameterBinding) -> RtpParameterTrace {
        self.pending.append(input.prefix);
        self.pending.bind(
            &input.config,
            (input.inserted_prefix == 0).then_some(&input.sample),
        );
        if input.inserted_prefix != 0 {
            input.tail.bind(&input.config, None);
        }
        self.pending.append(input.tail);
        let changes = std::mem::take(&mut self.pending);
        self.publish(
            RtpParameterRecord::Picture {
                inserted_prefix: input.inserted_prefix,
                nals: input.sample,
            },
            input.version,
            changes,
        )
    }
}

#[derive(Debug)]
pub struct RtpParameterTrace {
    pub scope: RtpParameterScope,
    pub record: RtpParameterRecord,
    /// Applied decoder-record version, independent of configuration
    /// emission. Zero precedes any complete observed in-band installation,
    /// including SDP-only and still incomplete parameter tables.
    pub binding: u64,
    /// Receiver-local range of all committed decisions, including repeats,
    /// inactive updates and any omitted suffix.
    pub commits: std::ops::Range<u64>,
    /// Ordered effects committed by the reader, never trial changes.
    pub changes: ParameterChanges,
}

#[derive(Debug)]
pub enum RtpParameterRecord {
    Negotiated,
    Configuration(ParameterOrigins),
    Picture {
        inserted_prefix: usize,
        nals: ParameterOrigins,
    },
}

/// Deduplicated RFC 4733 DTMF event mapped onto the audio track's presentation timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpIngestDtmfEvent {
    pub event: DtmfToneEvent,
    pub timestamp_nano: u64,
}

/// One decision per input. Transport admission does not guarantee that
/// the depacketizer will use this packet or that an access unit is emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtpAdmission {
    Reorder {
        ssrc: u32,
        decision: ReorderDecision,
    },
    RetiredSource,
    UnexpectedPayloadType,
    /// Padding, repair or telephone-event traffic ineligible for this primary window.
    AuxiliaryRejected,
}

impl RtpAdmission {
    /// Preflight a repair only after validating the source and payload binding.
    /// A vacant slot still needs a successful admission to the primary window.
    pub fn rejected_repair(ssrc: u32, slot: RepairSlot) -> Option<Self> {
        let decision = match slot {
            RepairSlot::Vacant => return None,
            RepairSlot::Expired => ReorderDecision::BehindWindow,
            RepairSlot::Occupied => ReorderDecision::AlreadyBuffered,
            RepairSlot::OutsideWindow => return Some(Self::AuxiliaryRejected),
        };
        Some(Self::Reorder { ssrc, decision })
    }
}

/// This cursor belongs to exactly one primary SSRC, after reordering.
/// RTP timestamps and marker bits are picture boundaries, not proof that
/// the first slice of the next picture arrived.
pub struct RtpPacketContinuity {
    next: Option<u16>,
    media: OrderedMedia,
    recovery: VideoRecovery,
}

enum OrderedMedia {
    Audio,
    Video { primary: u8, validates_start: bool },
}

enum VideoRecovery {
    Continuous,
    /// A gap can end at a parity or padding packet. Wait for the first
    /// actual media timestamp before identifying a possibly damaged picture.
    MissingPrefix(Option<u32>),
    NeedKeyframe,
}

impl RtpPacketContinuity {
    pub fn video(codec: rtp_formats::payload_types::RtpVideoCodec, primary: u8) -> Self {
        use rtp_formats::payload_types::RtpVideoCodec;
        Self::new(OrderedMedia::Video {
            primary,
            validates_start: matches!(
                codec,
                RtpVideoCodec::Vp8 | RtpVideoCodec::Vp9 | RtpVideoCodec::H266
            ),
        })
    }

    fn from_payload(payload: &PreparedPayload, primary: u8) -> Self {
        use rtp_formats::payload_types::RtpVideoCodec;
        let codec = match payload {
            PreparedPayload::Vp8 => RtpVideoCodec::Vp8,
            PreparedPayload::Vp9 => RtpVideoCodec::Vp9,
            PreparedPayload::Av1 => RtpVideoCodec::Av1,
            PreparedPayload::H264 { .. } => RtpVideoCodec::H264,
            PreparedPayload::Hevc(_) => RtpVideoCodec::H265,
            PreparedPayload::Vvc(_) => RtpVideoCodec::H266,
            PreparedPayload::Aac { .. }
            | PreparedPayload::Opus(_)
            | PreparedPayload::SampleAudio { .. }
            | PreparedPayload::FramedAudio(_) => return Self::new(OrderedMedia::Audio),
        };
        Self::video(codec, primary)
    }

    fn new(media: OrderedMedia) -> Self {
        Self {
            next: None,
            media,
            recovery: VideoRecovery::Continuous,
        }
    }

    /// A parity or padding packet must never choose the initial cursor.
    pub fn has_primary(&self) -> bool {
        self.next.is_some()
    }

    /// Peek without consuming the packet, so callers can first deliver the
    /// valid, pre-gap prefix of a batch.
    pub fn gap_before(&self, received: u16) -> Option<rtp_formats::errors::ReassemblyError> {
        self.next
            .filter(|&expected| expected != received)
            .map(
                |expected| rtp_formats::errors::ReassemblyError::SequenceGap { expected, received },
            )
    }

    /// Commit one ordered packet. Only primary media, negotiated telephone
    /// events and verified same-SSRC repair packets may enter this path.
    /// Return true only when the packet should go to the payload reader.
    pub fn admit(
        &mut self,
        packet: &RtpTrivialPacket,
        reader: &mut dyn RtpBufferedSequencer,
    ) -> bool {
        let header = &packet.header;
        let sequence = header.sequence_number;
        let gap = self.gap_before(sequence).is_some();
        self.next = Some(sequence.wrapping_add(1));
        if let OrderedMedia::Video {
            primary,
            validates_start,
        } = self.media
        {
            if gap {
                self.recovery = if validates_start {
                    // VP8 S/PID and VP9 B identify frame starts. The VVC
                    // assembler detects loss across markers and requires a
                    // complete IDR with independently available parameter sets.
                    VideoRecovery::NeedKeyframe
                } else {
                    VideoRecovery::MissingPrefix(None)
                };
            }
            if primary != header.payload_type() || packet.is_padding_only() {
                reader.account_non_media(header.ssrc, sequence);
                return false;
            }
            if let VideoRecovery::MissingPrefix(damaged) = &mut self.recovery {
                let ambiguous = *damaged.get_or_insert(header.timestamp) == header.timestamp;
                if !ambiguous || header.marker {
                    self.recovery = VideoRecovery::NeedKeyframe;
                }
                if ambiguous {
                    // A surviving slice can itself be a well-formed IDR NAL.
                    return false;
                }
            }
        } else if packet.is_padding_only() {
            reader.account_non_media(header.ssrc, sequence);
            return false;
        }
        true
    }

    /// Never publish dependent pictures after loss, even when the rest of
    /// the next access unit is syntactically complete.
    pub fn accept_frame(&mut self, frame: &MediaFrame) -> bool {
        if matches!(self.recovery, VideoRecovery::Continuous) {
            return true;
        }
        if matches!(self.recovery, VideoRecovery::NeedKeyframe) && frame.is_video_key_frame() {
            self.recovery = VideoRecovery::Continuous;
            return true;
        }
        false
    }
}

#[derive(Debug, Default)]
pub struct RtpIngestOutput {
    /// Recoverable, rate-limited failures for the session owner. Original errors
    /// remain available independently in rejected_packets and rejected_units.
    pub diagnostics: DiagnosticSamples,
    pub frames: Vec<RtpIngestFrame>,
    /// A new source was admitted while earlier VVC pictures were still draining.
    /// All frames in this batch belong to this previous SSRC.
    pub draining_ssrc: Option<u32>,
    /// Absent on watchdog polls, explicit gap abandonment and EOF.
    pub admission: Option<RtpAdmission>,
    /// Confirmed after reordering. Always precedes all media in this batch.
    pub discontinuity: Option<rtp_formats::errors::ReassemblyError>,
    /// Further ordered input is ready. In live operation the next deadline
    /// is immediate. At EOF call finish again after delivering this batch.
    pub more: bool,
    /// Recoverable per-packet failures, alongside other completed access units.
    pub rejected_packets: Vec<(u16, rtp_formats::errors::RtpError)>,
    /// Completed units rejected before configuration or clock updates, by RTP timestamp.
    pub rejected_units: Vec<(u32, CodecCommonError)>,
    /// Deduplicated RFC 4733 DTMF tone events received on an attached `telephone-event` PT.
    pub dtmf_events: Vec<RtpIngestDtmfEvent>,
    pub inband_config_updated: bool,
}

impl RtpIngestOutput {
    pub(crate) fn rejected(admission: RtpAdmission) -> Self {
        Self {
            admission: Some(admission),
            ..Default::default()
        }
    }

    pub fn accepted_ssrc(&self) -> Option<u32> {
        match self.admission? {
            RtpAdmission::Reorder { ssrc, decision } if decision.accepted() => Some(ssrc),
            _ => None,
        }
    }

    pub fn into_media_frames(self) -> Vec<MediaFrame> {
        self.frames.into_iter().map(|item| item.frame).collect()
    }
}

/// Recently replaced RTP sources remain ineligible for one reorder window.
/// A late packet never extends a deadline. Keep the history local to a track.
#[derive(Debug, Default, Clone)]
pub struct RtpSourceRetirement {
    sources: VecDeque<(u32, Instant)>,
}

impl RtpSourceRetirement {
    const MAX_SOURCES: usize = 16;

    pub fn contains(&self, ssrc: u32, now: Instant) -> bool {
        self.sources
            .iter()
            .any(|&(id, until)| id == ssrc && now < until)
    }

    pub fn retire(&mut self, ssrc: u32, now: Instant, max_gap_wait: Duration) {
        self.sources.retain(|&(_, until)| now < until);
        if max_gap_wait.is_zero() || self.contains(ssrc, now) {
            return;
        }
        if let Some(until) = now.checked_add(max_gap_wait) {
            if self.sources.len() == Self::MAX_SOURCES {
                self.sources.pop_front();
            }
            self.sources.push_back((ssrc, until));
        }
    }
}

struct IngestSourceConfig {
    media_type: SDPMediaType,
    codec: RtpCodec,
    rtpmap: RtpMap,
    fmtp: Option<FormatParameters>,
    reorder_capacity: usize,
    max_gap_wait: Duration,
    packet_lineage: bool,
    // A new decoding schedule needs a distinct first instant even when
    // two non-reordered sources would share a presentation anchor.
    replacement_dts_ns: Option<u64>,
}

struct DtmfIngestState {
    payload_type: u8,
    sequencer: RtpDtmfSequencer,
    fallback_clock: Option<crate::RtpMediaClock>,
}

#[derive(Clone, Copy)]
enum IngestSource {
    Unbound,
    Active(u32),
    Departed(u32),
}

/// Reorder one RTP track, recover from gaps, and deliver each effective
/// out-of-band or in-band configuration before the frames that depend on it.
pub struct RtpIngestTrackEngine {
    source_config: Box<IngestSourceConfig>,
    rejected: FailureCount,
    rejected_config: FailureCount,
    invalid_time: FailureCount,
    source: IngestSource,
    // At most one previous source can be draining behind the active transport.
    // Its codec and clock stay together until the final ordered batch.
    draining: Option<Box<Self>>,
    retired: RtpSourceRetirement,
    latest_pts_ns: u64,
    pkt_sequencer: RtpTrivialSequencer,
    ordered: VecDeque<RtpTrivialPacket>,
    ordered_bytes: usize,
    continuity: RtpPacketContinuity,
    parameters: Option<ParameterDelivery>,
    resume_at: Option<Instant>,
    gap_watchdog: SequencerGapWatchdog,
    depacketizer: Box<dyn RtpBufferedSequencer + Send>,
    clock_rate: u64,
    layer_id: Option<String>,
    clock: Option<crate::RtpMediaClock>,
    video_schedule: Option<Box<vvc_clock::Clock>>,
    timestamp_offset_ns: u64,
    pending_initial_config: Option<MediaFrame>,
    aac_channels: ChannelLayout,
    last_inband_config_sig: Option<Vec<u8>>,
    last_audio_config: Option<AudioConfig>,
    last_dimensions: Option<(u32, u32)>,
    dtmf: Option<DtmfIngestState>,
}

impl RtpIngestTrackEngine {
    pub fn from_sdp(
        media_type: SDPMediaType,
        rtpmap: &RtpMap,
        fmtp: Option<&FormatParameters>,
        reorder_capacity: usize,
        max_gap_wait: Duration,
    ) -> RtpAdapterResult<Self> {
        let clock_rate = rtpmap.clock_rate;
        let (codec, payload) = RtpTrackSpec::validate(Some(&media_type), rtpmap, fmtp)?;
        let continuity = RtpPacketContinuity::from_payload(&payload, rtpmap.payload_type);
        let (depacketizer, pending_initial_config) =
            Self::prepare_reader(payload, rtpmap.payload_type)?;

        let aac_channels = match &pending_initial_config {
            Some(MediaFrame::AudioConfig { audio_format, .. }) => audio_format.channels,
            _ => rtpmap
                .encoding_params
                .and_then(|count| u8::try_from(count).ok())
                .map(ChannelLayout::from_count)
                .unwrap_or(ChannelLayout::Mono),
        };
        let last_dimensions = match &pending_initial_config {
            Some(MediaFrame::VideoConfig { config, .. }) => config.dimensions(),
            _ => None,
        };

        Ok(Self {
            source_config: Box::new(IngestSourceConfig {
                media_type,
                codec,
                rtpmap: rtpmap.clone(),
                fmtp: fmtp.cloned(),
                reorder_capacity,
                max_gap_wait,
                packet_lineage: false,
                replacement_dts_ns: None,
            }),
            source: IngestSource::Unbound,
            draining: None,
            rejected: FailureCount::default(),
            rejected_config: FailureCount::default(),
            invalid_time: FailureCount::default(),
            retired: RtpSourceRetirement::default(),
            latest_pts_ns: 0,
            pkt_sequencer: RtpTrivialSequencer::new_realtime(reorder_capacity.max(16)),
            ordered: VecDeque::new(),
            ordered_bytes: 0,
            continuity,
            parameters: None,
            resume_at: None,
            gap_watchdog: SequencerGapWatchdog::new(max_gap_wait),
            depacketizer,
            clock_rate,
            layer_id: None,
            clock: None,
            video_schedule: None,
            timestamp_offset_ns: 0,
            pending_initial_config,
            aac_channels,
            last_inband_config_sig: None,
            last_audio_config: None,
            last_dimensions,
            dtmf: None,
        })
    }

    /// Attach a secondary RFC 4733 `telephone-event` payload type on this audio track.
    pub fn with_telephone_event_pt(mut self, payload_type: u8, clock_rate: u32) -> Self {
        self.dtmf = Some(DtmfIngestState {
            payload_type,
            sequencer: RtpDtmfSequencer::new(clock_rate),
            fallback_clock: None,
        });
        self
    }

    /// Configured secondary RFC 4733 `telephone-event` payload type, if any.
    #[inline]
    pub fn telephone_event_pt(&self) -> Option<u8> {
        self.dtmf.as_ref().map(|state| state.payload_type)
    }

    /// Convert a deduplicated RFC 4733 tone event into a `MediaFrame::Metadata` item.
    pub fn dtmf_event_to_frame(event: DtmfToneEvent, timestamp_nano: u64) -> MediaFrame {
        MediaFrame::Metadata {
            timestamp_nano,
            metadata: Box::new(media_core::StreamMetadata {
                dtmf: Some(media_core::DtmfEventInfo {
                    event: event.event,
                    volume_dbm0: event.volume_dbm0,
                    duration_ticks: event.duration_ticks,
                    clock_rate: event.clock_rate,
                    end: event.end,
                }),
                ..Default::default()
            }),
        }
    }

    pub fn with_layer_id(mut self, layer_id: Option<String>) -> Self {
        self.layer_id = layer_id.clone();
        if let Some(cfg) = self.pending_initial_config.take() {
            self.pending_initial_config = Some(cfg.with_video_layer(layer_id));
        }
        self
    }

    pub fn set_timestamp_offset_ns(&mut self, offset_ns: u64) {
        self.timestamp_offset_ns = offset_ns;
    }

    /// Receiving RFC 4733 before the first audio AU does not consume
    /// the decoder configuration. A replacement reader must preserve it.
    pub fn has_pending_initial_config(&self) -> bool {
        self.pending_initial_config.is_some()
    }

    /// Transfer the SDP configuration to a publisher that announces it before
    /// the first AU. Otherwise it is emitted with that AU as usual.
    pub fn take_initial_config(&mut self) -> Option<MediaFrame> {
        self.pending_initial_config.take()
    }

    /// Test a possible source before allocating an independent candidate reader.
    pub fn is_retired_source(&self, ssrc: u32, now: Instant) -> bool {
        matches!(self.source, IngestSource::Departed(id) if id == ssrc)
            || self
                .draining
                .as_ref()
                .is_some_and(|old| old.primary_ssrc() == Some(ssrc))
            || self.retired.contains(ssrc, now)
    }

    /// Only missing slots bracketed by delivered and pending RTP packets are
    /// eligible to teach a receiver a previously unknown RTX association.
    pub fn is_missing_sequence(&self, seq: u16) -> bool {
        self.pkt_sequencer.is_missing_sequence(seq)
    }

    /// Classify a repair against the primary reorder window before updating feedback.
    pub fn repair_slot(&self, sequence: u16) -> RepairSlot {
        self.pkt_sequencer.repair_slot(sequence)
    }

    /// The caller must first validate the repair source and payload binding.
    pub fn can_accept_repair(&self, sequence: u16) -> bool {
        self.pkt_sequencer.can_accept_repair(sequence)
    }

    /// Prepare a fresh reader without invalidating the current reorder window.
    /// A caller can validate a new source's first access unit before committing.
    pub fn prepare_source(&self) -> RtpAdapterResult<Self> {
        if self.draining.is_some() {
            return Err(rtp_formats::errors::RtpError::ReorderCapacity.into());
        }
        let cfg = &self.source_config;
        let mut next = Self::from_sdp(
            cfg.media_type.clone(),
            &cfg.rtpmap,
            cfg.fmtp.as_ref(),
            cfg.reorder_capacity,
            cfg.max_gap_wait,
        )?
        .with_layer_id(self.layer_id.clone());
        if cfg.packet_lineage {
            next.enable_packet_lineage();
        }
        (
            next.timestamp_offset_ns,
            next.source_config.replacement_dts_ns,
        ) = self.source_boundary_ns();
        if let Some(state) = &self.dtmf {
            next = next.with_telephone_event_pt(state.payload_type, state.sequencer.clock_rate());
        }
        Ok(next)
    }

    /// Preserve retirement and diagnostic budgets across a switch. Ordered
    /// VVC output drains on the old reader, never in the replacement window.
    pub fn commit_source(&mut self, now: Instant, mut candidate: Self) {
        debug_assert_eq!(
            candidate.source_config.rtpmap.payload_type,
            self.source_config.rtpmap.payload_type
        );
        debug_assert_eq!(candidate.clock_rate, self.clock_rate);
        debug_assert!(candidate.primary_ssrc().is_some());
        if let Some(previous) = self.primary_ssrc()
            && candidate.primary_ssrc() != Some(previous)
        {
            self.retired
                .retire(previous, now, self.source_config.max_gap_wait);
        }
        candidate.retired = std::mem::take(&mut self.retired);
        candidate.rejected = std::mem::take(&mut self.rejected);
        candidate.rejected_config = std::mem::take(&mut self.rejected_config);
        candidate.invalid_time = std::mem::take(&mut self.invalid_time);
        if (self.has_pending_batch() && self.depacketizer.drain_on_bye())
            || self
                .video_schedule
                .as_ref()
                .is_some_and(|clock| clock.pending())
        {
            let previous = std::mem::replace(self, candidate);
            self.draining = Some(Box::new(previous));
        } else {
            *self = candidate;
        }
    }

    /// Primary source of the current reorder/depacketization generation.
    pub fn primary_ssrc(&self) -> Option<u32> {
        match self.source {
            IngestSource::Unbound => None,
            IngestSource::Active(ssrc) | IngestSource::Departed(ssrc) => Some(ssrc),
        }
    }

    /// Primary binding actually used to construct this receiver. The mapping
    /// can include a profile default even when there was no rtpmap attribute.
    pub fn primary_mapping(&self) -> (RtpCodec, &RtpMap) {
        (self.source_config.codec, &self.source_config.rtpmap)
    }

    #[inline]
    pub fn clock_rate(&self) -> u64 {
        self.clock_rate
    }

    #[inline]
    pub fn last_dimensions(&self) -> Option<(u32, u32)> {
        self.last_dimensions
    }

    /// Resume an incomplete batch immediately, or wait for a transport gap.
    #[inline]
    pub fn poll_timeout(&self) -> Option<Instant> {
        self.resume_at.or_else(|| self.gap_watchdog.next_timeout())
    }

    /// A driver waiting for its sink can defer this batch while continuing
    /// to run protocol timers on the same track.
    pub fn has_pending_batch(&self) -> bool {
        self.draining.is_some()
            || !self.ordered.is_empty()
            || self.depacketizer.has_pending_output()
    }

    /// Call before the first packet when a WireTap needs exact membership
    /// across interleaved or reused timestamps. Preserve it on SSRC changes.
    pub fn enable_packet_lineage(&mut self) {
        if !self.source_config.packet_lineage {
            self.source_config.packet_lineage = true;
            self.depacketizer.enable_packet_lineage();
        }
    }

    /// Resume only packets already released by the reorder window. A driver
    /// with buffered input can then process it before considering a later
    /// gap. Its original watchdog deadline is unchanged, even when overdue.
    pub fn resume_batch(&mut self, now: Instant) -> Option<RtpIngestOutput> {
        self.has_pending_batch()
            .then(|| self.feed_live(now, Vec::new()))
    }

    /// Visit the original RTP timestamps still needed by either reorder
    /// window. These are clock positions, never packet-to-frame identities.
    pub fn visit_pending_packet_timestamps(&self, mut visit: impl FnMut(u32)) {
        if let Some(previous) = &self.draining {
            previous.visit_source_timestamps(&mut visit);
        }
        self.visit_source_timestamps(&mut visit);
    }

    fn visit_source_timestamps(&self, mut visit: &mut dyn FnMut(u32)) {
        for packet in &self.ordered {
            visit(packet.header.timestamp);
        }
        self.pkt_sequencer
            .pending_packet_timestamps()
            .for_each(&mut visit);
        self.depacketizer.visit_pending_packet_timestamps(visit);
        if let Some(clock) = &self.video_schedule {
            clock.visit(visit);
        }
    }

    /// Push a newly received (or RTX-recovered) RTP packet into the reorder buffer + depacketizer.
    pub fn push_rtp(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
    ) -> RtpAdapterResult<RtpIngestOutput> {
        let expected = self.source_config.rtpmap.payload_type;
        let received = packet.header.payload_type();
        let is_dtmf = self
            .dtmf
            .as_ref()
            .is_some_and(|state| received == state.payload_type);
        if received != expected && !is_dtmf {
            let error = rtp_formats::errors::RtpError::UnexpectedPayloadType { expected, received };
            let mut out = RtpIngestOutput::rejected(RtpAdmission::UnexpectedPayloadType);
            if let Some(count) = self.rejected.record() {
                out.diagnostics.record(
                    SampleLevel::Detail,
                    frame!(
                        "rtp.ingest",
                        sequence = packet.header.sequence_number,
                        expected,
                        received
                    ),
                    DiagnosticReport::from_reason(reason!("rtp.unexpected_payload_type")),
                    count,
                );
            }
            out.rejected_packets
                .push((packet.header.sequence_number, error));
            return Ok(out);
        }
        let ssrc = packet.header.ssrc;
        if matches!(self.source, IngestSource::Departed(id) if id == ssrc) {
            return Ok(RtpIngestOutput::rejected(RtpAdmission::RetiredSource));
        }
        if self.primary_ssrc() != Some(ssrc) {
            // Late packets from the old source cannot switch the reorder window
            // back while an outstanding gap could still be repaired.
            if self.is_retired_source(ssrc, now) {
                return Ok(RtpIngestOutput::rejected(RtpAdmission::RetiredSource));
            }
            // An event may precede the first audio packet but cannot replace a source.
            if packet.is_padding_only() || (is_dtmf && self.primary_ssrc().is_some()) {
                return Ok(RtpIngestOutput::rejected(RtpAdmission::AuxiliaryRejected));
            }
            if self.draining.is_some() {
                // Never chain three generations, even when the old source's
                // retirement deadline has elapsed before its last batch.
                let mut out = RtpIngestOutput::rejected(RtpAdmission::AuxiliaryRejected);
                self.reject_packet(
                    &mut out,
                    ssrc,
                    received,
                    packet.header.timestamp,
                    packet.header.sequence_number,
                    rtp_formats::errors::RtpError::ReorderCapacity,
                );
                return Ok(out);
            }
            if self.primary_ssrc().is_some() {
                let mut next = self.prepare_source()?;
                next.source = IngestSource::Active(ssrc);
                self.commit_source(now, next);
            } else {
                self.source = IngestSource::Active(ssrc);
            }
        }
        self.enqueue_packet(now, packet)
    }

    /// A validated RED/ULPFEC parity-only packet or a negotiated padding
    /// probe consumes a sequence number on its primary SSRC.
    /// FlexFEC uses a different SSRC and must not enter
    /// this window. Repair traffic cannot establish or replace a source.
    pub fn push_repair(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
    ) -> RtpAdapterResult<RtpIngestOutput> {
        let video_parity = self.source_config.media_type == SDPMediaType::Video
            && packet.header.payload_type() != self.source_config.rtpmap.payload_type;
        if !matches!(self.source, IngestSource::Active(ssrc) if ssrc == packet.header.ssrc)
            || !(packet.is_padding_only() || video_parity)
        {
            let admission = if self.is_retired_source(packet.header.ssrc, now) {
                RtpAdmission::RetiredSource
            } else {
                RtpAdmission::AuxiliaryRejected
            };
            return Ok(RtpIngestOutput::rejected(admission));
        }
        if let Some(rejected) = RtpAdmission::rejected_repair(
            packet.header.ssrc,
            self.repair_slot(packet.header.sequence_number),
        ) {
            return Ok(RtpIngestOutput::rejected(rejected));
        }
        self.enqueue_packet(now, packet)
    }

    fn enqueue_packet(
        &mut self,
        now: Instant,
        packet: RtpTrivialPacket,
    ) -> RtpAdapterResult<RtpIngestOutput> {
        let ssrc = packet.header.ssrc;
        let decision = self
            .pkt_sequencer
            .enqueue_with_reserved_bytes(packet, self.ordered_bytes)?;
        let mut ordered = self.pkt_sequencer.try_dump();
        ordered.extend(
            self.gap_watchdog
                .observe_and_poll(now, &mut self.pkt_sequencer),
        );
        let mut out = self.feed_live(now, ordered);
        out.admission = Some(RtpAdmission::Reorder { ssrc, decision });
        Ok(out)
    }

    /// Match the active primary source before applying the BYE. Session
    /// delivery can also use this for tracks without a codec drain window.
    pub fn matches_bye(&self, compound: &RtcpCompoundPacket) -> bool {
        matches!(self.source, IngestSource::Active(ssrc) if compound.packets().iter().any(
            |p| matches!(p, RtcpPacket::Bye(bye) if bye.ssrc_list.contains(&ssrc))
        ))
    }

    /// Close the matching source even when its first ordered packet is
    /// still waiting for a previous source's last batch to be delivered.
    pub fn on_rtcp_bye(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> Option<RtpIngestOutput> {
        let IngestSource::Active(ssrc) = self.source else {
            return None;
        };
        if !self.depacketizer.drain_on_bye() || !self.matches_bye(compound) {
            return None;
        }
        self.source = IngestSource::Departed(ssrc);
        Some(self.drain_departed(now))
    }

    fn drain_departed(&mut self, now: Instant) -> RtpIngestOutput {
        let out = self.finish();
        self.resume_at = out.more.then_some(now);
        out
    }

    /// Advance the gap watchdog at `now`, flushing any buffered packets held behind an expired gap.
    pub fn poll_watchdog(&mut self, now: Instant) -> RtpAdapterResult<RtpIngestOutput> {
        if matches!(self.source, IngestSource::Departed(_)) && self.has_pending_batch() {
            return Ok(self.drain_departed(now));
        }
        let ordered = self
            .gap_watchdog
            .observe_and_poll(now, &mut self.pkt_sequencer);
        if ordered.is_empty() && !self.has_pending_batch() {
            return Ok(RtpIngestOutput::default());
        }
        Ok(self.feed_live(now, ordered))
    }

    /// Skip sequence numbers permanently abandoned by NACK loss detection.
    pub fn mark_abandoned(
        &mut self,
        now: Instant,
        abandoned_seqs: &[u16],
    ) -> RtpAdapterResult<RtpIngestOutput> {
        if abandoned_seqs.is_empty() || matches!(self.source, IngestSource::Departed(_)) {
            return Ok(RtpIngestOutput::default());
        }
        let mut ordered = self.pkt_sequencer.mark_abandoned(abandoned_seqs);
        ordered.extend(
            self.gap_watchdog
                .observe_and_poll(now, &mut self.pkt_sequencer),
        );
        if ordered.is_empty() && !self.has_pending_batch() {
            return Ok(RtpIngestOutput::default());
        }
        Ok(self.feed_live(now, ordered))
    }

    fn feed_live(&mut self, now: Instant, ordered: Vec<RtpTrivialPacket>) -> RtpIngestOutput {
        let out = self.feed_ordered_packets(ordered);
        self.resume_at = out.more.then_some(now);
        out
    }

    fn feed_ordered_packets(&mut self, packets: Vec<RtpTrivialPacket>) -> RtpIngestOutput {
        if let Some(previous) = &mut self.draining {
            let (ssrc, mut out) = match previous.source {
                IngestSource::Departed(ssrc) => (ssrc, previous.finish()),
                IngestSource::Active(ssrc) => {
                    // Deliver the already ordered prefix even across two
                    // switches in one read. A switch alone cannot close a
                    // transport gap or force the remaining DON window out.
                    let mut out = previous.feed_ordered_packets(Vec::new());
                    if !out.more {
                        previous.flush_video_schedule(&mut out);
                    }
                    (ssrc, out)
                }
                IngestSource::Unbound => unreachable!("only a bound source can drain"),
            };
            out.draining_ssrc = Some(ssrc);
            if !out.more {
                let (offset, dts) = previous.source_boundary_ns();
                self.timestamp_offset_ns = self.timestamp_offset_ns.max(offset);
                self.source_config.replacement_dts_ns = dts;
                self.draining = None;
            }
            // The replacement shares the normal bounded transport queue.
            // Do not mix two generations of packet lineage in one batch.
            self.defer_ordered(packets);
            out.more = self.has_pending_batch();
            return out;
        }
        let mut out = RtpIngestOutput::default();
        let mut packets = packets.into_iter();
        let mut remaining = self.depacketizer.output_batch_limit();
        let mut started = self.depacketizer.has_pending_output();
        if started {
            let count = self.drain_codec(false, &mut out);
            if let Some(left) = &mut remaining {
                *left = left.saturating_sub(count);
            }
        }
        while remaining != Some(0)
            && !self.depacketizer.has_pending_output()
            && let Some(pkt) = self
                .ordered
                .pop_front()
                .inspect(|packet| {
                    self.ordered_bytes -= packet.encoded_len();
                })
                .or_else(|| packets.next())
        {
            let sequence = pkt.header.sequence_number;
            let timestamp = pkt.header.timestamp;
            let ssrc = pkt.header.ssrc;
            let pt = pkt.header.payload_type();
            // Observe only committed order, including repaired RTX and DTMF,
            // across marker and timestamp changes. The source owns this cursor.
            if let Some(gap) = self.continuity.gap_before(sequence) {
                if started {
                    // Settle the entire valid prefix before reporting loss.
                    self.ordered_bytes += pkt.encoded_len();
                    self.ordered.push_front(pkt);
                    break;
                }
                out.discontinuity = Some(gap);
            }
            // Admission, a sequence high-water mark and an RTX arrival are
            // not discontinuities. Only the ordered cursor can start an epoch.
            if let Some(state) = &mut self.parameters {
                if !started && out.discontinuity.is_some() {
                    state.scope.epoch += 1;
                    self.depacketizer.begin_parameter_epoch(state.scope.epoch);
                }
            } else if let Some(table) = pkt.header.origins.observation() {
                self.depacketizer.begin_parameter_epoch(0);
                self.parameters = Some(ParameterDelivery {
                    committed: 0,
                    scope: RtpParameterScope {
                        table,
                        epoch: 0,
                        revision: 0,
                    },
                    pending: ParameterChanges::default(),
                });
            }
            started = true;
            if !self.continuity.admit(&pkt, self.depacketizer.as_mut()) {
                continue;
            }
            if let Some(state) = self.dtmf.as_mut().filter(|state| pt == state.payload_type) {
                self.depacketizer.account_non_media(ssrc, sequence);
                match state.sequencer.push(&pkt) {
                    Ok(_) => {
                        // An unfinished tone can precede the first audio sample.
                        // Remember its start even though it is not yet deliverable.
                        if self.clock.is_none()
                            && u64::from(state.sequencer.clock_rate()) == self.clock_rate
                            && let Some(start) = state.sequencer.active_timestamp()
                        {
                            self.clock =
                                Some(crate::RtpMediaClock::new(start, self.timestamp_offset_ns));
                        }
                        while let Some(ev) = state.sequencer.pop_event() {
                            let pts_ns = if ev.clock_rate == 0
                                || u64::from(ev.clock_rate) == self.clock_rate
                            {
                                let mut clock = *self.clock.get_or_insert_with(|| {
                                    crate::RtpMediaClock::new(
                                        ev.rtp_timestamp,
                                        self.timestamp_offset_ns,
                                    )
                                });
                                clock.presentation_ns(ev.rtp_timestamp, self.clock_rate)
                            } else {
                                let origin = self.latest_pts_ns.max(self.timestamp_offset_ns);
                                let fallback = state.fallback_clock.get_or_insert_with(|| {
                                    crate::RtpMediaClock::new(ev.rtp_timestamp, origin)
                                });
                                fallback.presentation_ns(ev.rtp_timestamp, u64::from(ev.clock_rate))
                            };
                            match pts_ns {
                                Some(timestamp_nano) => {
                                    self.latest_pts_ns = self.latest_pts_ns.max(timestamp_nano);
                                    out.dtmf_events.push(RtpIngestDtmfEvent {
                                        event: ev,
                                        timestamp_nano,
                                    });
                                }
                                None => {
                                    if let Some(count) = self.invalid_time.record() {
                                        out.diagnostics.record(
                                            SampleLevel::Detail,
                                            frame!(
                                                "rtp.presentation_time",
                                                item_rtp_ts = ev.rtp_timestamp,
                                                clock_rate = ev.clock_rate
                                            ),
                                            DiagnosticReport::from_reason(reason!(
                                                "rtp.dtmf_time_range"
                                            )),
                                            count,
                                        );
                                    }
                                }
                            }
                        }
                    }
                    Err(error) => {
                        if let Some(count) = self.rejected.record() {
                            out.diagnostics.record(
                                SampleLevel::Detail,
                                frame!("rtp.dtmf", ssrc, pt, rtp_timestamp = timestamp, sequence),
                                DiagnosticReport::capture(&error)
                                    .with_fallback(error.diagnostic_or("rtp.dtmf")),
                                count,
                            );
                        }
                        out.rejected_packets.push((sequence, error));
                    }
                }
                if let Some(left) = &mut remaining {
                    *left = left.saturating_sub(1);
                    if *left == 0 {
                        break;
                    }
                }
                continue;
            }
            let result = self.depacketizer.enqueue(pkt);
            if remaining.is_none() && result.is_ok() {
                continue;
            }
            // Keep the packet and the early AUs it unlocks atomic. A hole
            // can invalidate an earlier AU and this packet in one step.
            // Report the earlier failure first, including at sequence wrap.
            let mut count = self.drain_codec(false, &mut out);
            if let Err(error) = result {
                self.reject_packet(&mut out, ssrc, pt, timestamp, sequence, error);
                count += 1;
            }
            if let Some(left) = &mut remaining {
                *left = left.saturating_sub(count.max(1));
            }
        }
        if remaining.is_none() {
            self.drain_codec(false, &mut out);
        }
        self.defer_ordered(packets);
        out.more = self.has_pending_batch();
        out
    }

    fn defer_ordered(&mut self, packets: impl IntoIterator<Item = RtpTrivialPacket>) {
        for packet in packets {
            self.ordered_bytes += packet.encoded_len();
            self.ordered.push_back(packet);
        }
    }

    fn reject_packet(
        &mut self,
        out: &mut RtpIngestOutput,
        ssrc: u32,
        pt: u8,
        timestamp: u32,
        sequence: u16,
        error: rtp_formats::errors::RtpError,
    ) {
        if let Some(count) = self.rejected.record() {
            out.diagnostics.record(
                SampleLevel::Detail,
                frame!(
                    "rtp.depacketize",
                    ssrc,
                    pt,
                    rtp_timestamp = timestamp,
                    sequence
                ),
                DiagnosticReport::capture(&error)
                    .with_fallback(error.diagnostic_or("rtp.rejected")),
                count,
            );
        }
        out.rejected_packets.push((sequence, error));
    }

    fn drain_codec(&mut self, eof: bool, out: &mut RtpIngestOutput) -> usize {
        let units = if eof {
            self.depacketizer.finish()
        } else {
            self.depacketizer.try_dump()
        };
        let rejected = self.depacketizer.take_rejections();
        let count = units.len() + rejected.len();
        for (h, error) in rejected {
            self.reject_packet(
                out,
                h.ssrc,
                h.payload_type(),
                h.timestamp,
                h.sequence_number,
                error,
            );
        }
        self.emit_units(units, out);
        count
    }

    /// At a clean end of input both the transport window and the codec's
    /// reordering window can contain complete, independently usable AUs.
    /// Deliver each batch and repeat while `RtpIngestOutput::more` is set.
    pub fn finish(&mut self) -> RtpIngestOutput {
        let ordered = std::mem::replace(
            &mut self.pkt_sequencer,
            RtpTrivialSequencer::new_realtime(self.source_config.reorder_capacity.max(16)),
        )
        .finish();
        self.gap_watchdog = SequencerGapWatchdog::new(self.source_config.max_gap_wait);
        self.resume_at = None;
        let mut out = self.feed_ordered_packets(ordered);
        if !out.more {
            self.drain_codec(true, &mut out);
            out.more = self.depacketizer.has_pending_output();
            if !out.more {
                self.flush_video_schedule(&mut out);
            }
        }
        out
    }

    fn emit_units(&mut self, units: Vec<RtpBufferItem>, out: &mut RtpIngestOutput) {
        for mut item in units {
            let item_rtp_ts = item.rtp_timestamp();
            let reorder = self.reorder_stamp(&item);
            let mut parameters = self.parameters.as_mut().and_then(|state| {
                let binding = match &mut item {
                    RtpBufferItem::Video(RtpBufferVideoItem::H264(avc)) => &mut avc.parameters,
                    RtpBufferItem::Video(RtpBufferVideoItem::Hevc(hevc)) => &mut hevc.parameters,
                    _ => return None,
                };
                Some((state, std::mem::take(binding)))
            });
            let inband =
                match extract_inband_video_config(&item, self.last_inband_config_sig.as_deref()) {
                    Ok(config) => config,
                    Err(error) => {
                        if let Some(count) = self.rejected_config.record() {
                            out.diagnostics.record(
                                SampleLevel::Warning,
                                frame!("rtp.read_configuration", rtp_timestamp = item_rtp_ts),
                                DiagnosticReport::capture(&error)
                                    .with_fallback(error.diagnostic_or("rtp.configuration")),
                                count,
                            );
                        }
                        out.rejected_units.push((item_rtp_ts, error));
                        if let Some((state, input)) = parameters {
                            state.pending.defer(input);
                        }
                        continue;
                    }
                };
            let pts_ns = if reorder.is_some() {
                // Assigned from the unwrapped RTP clock at release.
                self.timestamp_offset_ns
            } else {
                let clock = self.clock.get_or_insert_with(|| {
                    crate::RtpMediaClock::new(item_rtp_ts, self.timestamp_offset_ns)
                });
                let Some(pts_ns) = clock.presentation_ns(item_rtp_ts, self.clock_rate) else {
                    if let Some(count) = self.invalid_time.record() {
                        out.diagnostics.record(
                            SampleLevel::Detail,
                            frame!(
                                "rtp.presentation_time",
                                item_rtp_ts = item_rtp_ts,
                                clock_rate = self.clock_rate
                            ),
                            DiagnosticReport::from_reason(reason!("rtp.time_range")),
                            count,
                        );
                    }
                    if let Some((state, input)) = parameters {
                        state.pending.defer(input);
                    }
                    continue;
                };
                self.latest_pts_ns = self.latest_pts_ns.max(pts_ns);
                pts_ns
            };
            let packet_timestamp = item.packet_timestamp();
            let origins = item.origins().clone();
            let vvc_item = match &item {
                RtpBufferItem::Video(RtpBufferVideoItem::Vvc(vvc)) => Some(vvc),
                _ => None,
            };
            let packet_sequences = vvc_item.and_then(|vvc| vvc.packet_sequences.clone());
            let supplied = vvc_item.and_then(|vvc| vvc.supplied_suffixes.clone());
            let inherited = vvc_item.and_then(|vvc| vvc.inherited_suffixes.clone());
            let inherited_origins = vvc_item.and_then(|vvc| vvc.inherited_origins.clone());
            let from_packet = |frame: MediaFrame| RtpIngestFrame {
                vvc_aps_sources: if frame.is_sequence_header() {
                    inherited.clone()
                } else {
                    supplied.clone()
                },
                frame,
                rtp_timestamp: Some(item_rtp_ts),
                packet_timestamp: Some(packet_timestamp),
                packet_sequences: packet_sequences.clone(),
                origins: origins.clone(),
                parameters: None,
            };
            if let RtpBufferItem::Audio(RtpBufferAudioItem::Inband { config, format, .. }) = &item
                && !self
                    .last_audio_config
                    .as_ref()
                    .is_some_and(|old| old.same_stream_config(config))
            {
                self.last_audio_config = Some(config.clone());
                out.inband_config_updated = true;
                out.frames.push(from_packet(MediaFrame::AudioConfig {
                    timestamp_nano: pts_ns,
                    audio_format: *format,
                    config: Box::new(config.clone()),
                }));
            }
            // RFC 9328 does not signal APS in SDP. If the first VVC AU
            // completes the snapshot, publish only the configuration it uses.
            let vvc = matches!(&item, RtpBufferItem::Video(RtpBufferVideoItem::Vvc(_)));
            if let Some(initial_cfg) = self.pending_initial_config.take()
                && !(vvc && inband.is_some())
            {
                out.frames.push(RtpIngestFrame {
                    frame: initial_cfg,
                    rtp_timestamp: None,
                    packet_timestamp: None,
                    packet_sequences: None,
                    vvc_aps_sources: None,
                    origins: PacketOrigins::default(),
                    parameters: parameters.as_mut().map(|(state, _)| {
                        state.publish(
                            RtpParameterRecord::Negotiated,
                            0,
                            ParameterChanges::default(),
                        )
                    }),
                });
            }
            let config = inband.map(|(sig, mut config_frame)| {
                if let MediaFrame::VideoConfig {
                    config,
                    timestamp_nano,
                    ..
                } = &mut config_frame
                {
                    if vvc {
                        *timestamp_nano = pts_ns;
                    }
                    if reorder.is_none()
                        && let Some(dims) = config.dimensions()
                    {
                        self.last_dimensions = Some(dims);
                    }
                }
                self.last_inband_config_sig = Some(sig);
                // VVC may also activate a previous suffix APS. AVC/HEVC
                // derive the configuration's origins from bound parameter sets.
                let mut config = from_packet(config_frame.with_video_layer(self.layer_id.clone()));
                // A bare origin tag identifies a picture only. Configuration
                // contributors require the optional VVC membership trace.
                if vvc && config.packet_sequences.is_some() {
                    if let Some(mut earlier) = inherited_origins {
                        earlier.append(&origins);
                        config.origins = earlier;
                    }
                } else {
                    config.origins = PacketOrigins::default();
                    config.parameters = parameters
                        .as_mut()
                        .map(|(state, input)| state.configuration(input));
                }
                config
            });

            let frame = frame_from_rtp(item, pts_ns, self.clock_rate, self.aac_channels)
                .with_video_layer(self.layer_id.clone());
            let accepted = self.continuity.accept_frame(&frame);
            if let Some(stamp) = reorder {
                if accepted {
                    self.schedule_picture(stamp, config, from_packet(frame), out);
                }
            } else {
                if let Some(config) = config {
                    out.inband_config_updated = true;
                    out.frames.push(config);
                }
                if accepted {
                    out.frames.push(RtpIngestFrame {
                        parameters: parameters.map(|(state, input)| state.picture(input)),
                        ..from_packet(frame)
                    });
                } else if let Some((state, input)) = parameters {
                    state.pending.defer(input);
                }
            }
        }
    }

    /// Build the same validated payload reader used by [`Self::from_sdp`].
    /// Use this when the caller owns packet ordering and needs the original
    /// RTP sequence numbers and timestamps of the completed access units.
    /// Feed only ordered packets of the bound PT and SSRC to each reader.
    pub fn depacketizer_and_initial_config(
        media_type: &SDPMediaType,
        rtpmap: &RtpMap,
        fmtp: Option<&FormatParameters>,
    ) -> RtpAdapterResult<(Box<dyn RtpBufferedSequencer + Send>, Option<MediaFrame>)> {
        let (_, payload) = RtpTrackSpec::validate(Some(media_type), rtpmap, fmtp)?;
        Self::prepare_reader(payload, rtpmap.payload_type)
    }

    fn prepare_reader(
        payload: PreparedPayload,
        payload_type: u8,
    ) -> RtpAdapterResult<(Box<dyn RtpBufferedSequencer + Send>, Option<MediaFrame>)> {
        let video = |config| MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config,
            layer_id: None,
        };
        let audio = |audio_format, config| {
            Some(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format,
                config: Box::new(config),
            })
        };
        match payload {
            PreparedPayload::FramedAudio(spec) => Ok((Box::new(AudioSequencer::new(spec)), None)),
            PreparedPayload::H264 { params, config } => Ok((
                Box::new(RtpH264Sequencer::try_from(params.as_ref())?),
                config.map(video),
            )),
            PreparedPayload::Hevc(config) => Ok((
                Box::new(RtpHevcSequencer::new_passthru()),
                config.map(video),
            )),
            PreparedPayload::Vvc(binding) => {
                let initial = binding
                    .config()
                    .cloned()
                    .map(|cfg| video(Box::new(cfg.into())));
                Ok((Box::new(RtpVvcSequencer::from_binding(binding)?), initial))
            }
            PreparedPayload::Vp8 => Ok((Box::new(RtpVp8Sequencer::new_passthru()), None)),
            PreparedPayload::Vp9 => Ok((Box::new(RtpVp9Sequencer::new_passthru()), None)),
            PreparedPayload::Av1 => Ok((Box::new(RtpAv1Sequencer::new_passthru()), None)),
            PreparedPayload::Aac {
                mut params,
                asc,
                format,
            } => {
                if params.constant_duration.is_none() {
                    params.constant_duration = asc.output_samples_per_frame().map(u64::from);
                }
                Ok((
                    Box::new(RtpMpeg4GenericSequencer::try_from(*params)?),
                    audio(format, AudioConfig::AAC(asc)),
                ))
            }
            PreparedPayload::Opus(cfg) => {
                let format = AudioFormat {
                    sample_rate: cfg.sample_rate,
                    sample_format: SampleFormat::S16,
                    channels: cfg.channels,
                };
                Ok((
                    Box::new(RtpOpusSequencer::new_passthru()),
                    audio(format, AudioConfig::Opus(cfg)),
                ))
            }
            PreparedPayload::SampleAudio {
                kind,
                clock_rate,
                channels,
            } => {
                let cfg = match kind {
                    SampleAudioKind::Pcmu => AudioConfig::G711(
                        codec_common::audio::G711Config::try_new(
                            codec_common::audio::G711Law::MuLaw,
                            clock_rate as u32,
                            channels,
                        )
                        .map_err(|_| RtpAdapterError::InvalidMapping {
                            field: "g711.pcmu",
                            payload_type,
                            clock_rate,
                        })?,
                    ),
                    SampleAudioKind::Pcma => AudioConfig::G711(
                        codec_common::audio::G711Config::try_new(
                            codec_common::audio::G711Law::ALaw,
                            clock_rate as u32,
                            channels,
                        )
                        .map_err(|_| RtpAdapterError::InvalidMapping {
                            field: "g711.pcma",
                            payload_type,
                            clock_rate,
                        })?,
                    ),
                    SampleAudioKind::G722 => {
                        AudioConfig::G722(codec_common::audio::G722Config::default())
                    }
                };
                let format = cfg.audio_format()?;
                Ok((
                    Box::new(RtpSampleAudioSequencer::new(kind, channels)),
                    audio(format, cfg),
                ))
            }
        }
    }
}

/// Maximum payload bytes for a single RTP sample, or retained bytes for its configuration.
pub const MAX_SAMPLE_BYTES: usize = 8 * 1024 * 1024;
const MAX_SAMPLE_PACKETS: usize = 8192;

/// A single correspondence for a primary RTP clock, including a negotiated
/// same-rate telephone event. The packetizer supplies the media coordinates,
/// not a send time or evidence of a successful transport write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpClockSample {
    pub ssrc: u32,
    pub pts_ns: u64,
    pub rtp_timestamp: u32,
}

/// Only the first successful handoff of a sample can establish its clock.
/// Later batches can start with a nonzero PCM or RFC 4733 segment offset.
#[derive(Default)]
pub struct RtpEgressBatch {
    pub packets: Vec<RtpTrivialPacket>,
    pub clock: Option<RtpClockSample>,
}

struct PendingSample {
    packets: std::vec::IntoIter<RtpTrivialPacket>,
    handed_off: usize,
    kind: PendingKind,
    first_pts_ns: Option<u64>,
}

enum PendingKind {
    Video {
        switch: Option<Option<String>>,
        offset: u32,
    },
    Audio,
    Dtmf {
        sender: RtpDtmfPacketizer,
        anchor: (u64, u32),
        start: u32,
    },
}

struct DtmfEgressState {
    packetizer: RtpDtmfPacketizer,
    clock_rate: u32,
    allowed_events: TelephoneEventFmtp,
    audio_offset: Option<u32>,
}

#[derive(Clone, Copy)]
struct LastVideoPacket {
    timestamp: u32,
    marker: bool,
}

/// Pure Sans-I/O `MediaFrame` -> RTP packetization engine.
pub struct RtpEgressTrackEngine {
    packetizer: Box<dyn RtpTrivialPacketPacketizer + Send + Sync>,
    framed_audio: Option<AudioSpec>,
    ssrc: u32,
    payload_type: u8,
    clock_rate: u64,
    audio_clock_anchor: Option<(u64, u32)>,
    dtmf: Option<Box<DtmfEgressState>>,
    active_layer: Option<String>,
    last_video: Option<LastVideoPacket>,
    layer_offset: u32,
    mtu: usize,
    next_sequence: u16,
    pending: Option<Box<PendingSample>>,
}

impl RtpEgressTrackEngine {
    /// One bounded media or deferred repair handoff to the transport.
    pub const TRANSPORT_BATCH_PACKETS: usize = 32;

    pub fn from_sdp(
        ssrc: u32,
        rtpmap: &RtpMap,
        fmtp: Option<&FormatParameters>,
        mtu: usize,
    ) -> RtpAdapterResult<Self> {
        if mtu < 16 {
            return Err(rtp_formats::errors::RtpError::MTUTooSmall(mtu).into());
        }
        let mtu = mtu & !3; // generated RTP packets are word-aligned
        let payload_type = rtp_formats::header::PayloadType::try_from(rtpmap.payload_type)?;
        let clock_rate = rtpmap.clock_rate;
        let (_, payload) = RtpTrackSpec::validate(None, rtpmap, fmtp)?;
        let mut framed_audio = None;
        let packetizer: Box<dyn RtpTrivialPacketPacketizer + Send + Sync> = match payload {
            PreparedPayload::FramedAudio(spec) => {
                framed_audio = Some(spec);
                Box::new(FramedAudioPacketizer::try_new(
                    spec.format,
                    mtu,
                    ssrc,
                    payload_type,
                    clock_rate,
                )?)
            }
            PreparedPayload::H264 { params, .. } => {
                let mode = params.packetization_mode.unwrap_or_default();
                let mut p = RtpH264PacketPacketizer::new(mtu, mode, ssrc);
                let mut hdr = p.rtp_header().clone();
                hdr.set_payload_type(payload_type);
                p.set_rtp_header(hdr);
                Box::new(p)
            }
            PreparedPayload::Hevc(_) => Box::new(RtpHevcPacketizer::new(mtu, ssrc, payload_type)),
            PreparedPayload::Vvc(binding) => {
                Box::new(RtpVvcPacketizer::new(mtu, ssrc, payload_type).with_binding(binding)?)
            }
            PreparedPayload::Vp8 => Box::new(RtpVp8Packetizer::new(mtu, ssrc, payload_type)),
            PreparedPayload::Vp9 => Box::new(RtpVp9Packetizer::new(mtu, ssrc, payload_type)),
            PreparedPayload::Av1 => Box::new(RtpAv1Packetizer::new(mtu, ssrc, payload_type)),
            PreparedPayload::Aac { params, .. } => Box::new(
                RtpMpeg4GenericPacketPacketizer::new(mtu, *params, ssrc)
                    .with_payload_type_and_clockrate(payload_type, clock_rate),
            ),
            PreparedPayload::Opus(_) => Box::new(RtpOpusPacketizer::with_ssrc_and_payload_type(
                ssrc,
                payload_type,
            )),
            PreparedPayload::SampleAudio {
                kind,
                clock_rate,
                channels,
            } => Box::new(RtpSampleAudioPacketizer::try_new(
                kind,
                channels,
                mtu,
                ssrc,
                payload_type,
                clock_rate,
            )?),
        };

        Ok(Self {
            mtu,
            next_sequence: packetizer.rtp_header().sequence_number,
            pending: None,
            packetizer,
            framed_audio,
            ssrc,
            payload_type: payload_type.into(),
            clock_rate,
            audio_clock_anchor: None,
            dtmf: None,
            active_layer: None,
            last_video: None,
            layer_offset: 0,
        })
    }

    #[inline]
    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    #[inline]
    pub fn payload_type(&self) -> u8 {
        self.payload_type
    }

    #[inline]
    pub fn clock_rate(&self) -> u64 {
        self.clock_rate
    }

    /// Attach a secondary RFC 4733 `telephone-event` payload type on this audio track,
    /// assuming the implicit RFC 4733 §2.5.1.1 event list (digits 0–15).
    pub fn with_telephone_event_pt(
        self,
        payload_type: u8,
        clock_rate: u32,
    ) -> RtpAdapterResult<Self> {
        self.with_telephone_event_fmtp(payload_type, clock_rate, None)
    }

    /// Attach a secondary RFC 4733 `telephone-event` payload type with negotiated `a=fmtp`.
    pub fn with_telephone_event_fmtp(
        mut self,
        payload_type: u8,
        clock_rate: u32,
        fmtp: Option<TelephoneEventFmtp>,
    ) -> RtpAdapterResult<Self> {
        let pt = rtp_formats::header::PayloadType::try_from(payload_type)?;
        let rate = if clock_rate == 0 { 8_000 } else { clock_rate };
        let allowed_events = fmtp.unwrap_or_else(TelephoneEventFmtp::implicit_dtmf);
        self.dtmf = Some(Box::new(DtmfEgressState {
            packetizer: RtpDtmfPacketizer::new(self.ssrc, pt, self.next_sequence),
            clock_rate: rate,
            allowed_events,
            audio_offset: None,
        }));
        Ok(self)
    }

    /// Configured secondary RFC 4733 `telephone-event` payload type, if any.
    #[inline]
    pub fn telephone_event_pt(&self) -> Option<u8> {
        self.dtmf
            .as_ref()
            .map(|state| state.packetizer.payload_type().into())
    }

    /// Prepare one RFC 4733 report on the same bounded, resumable transport
    /// cursor as the audio samples. No sequence or clock changes on failure.
    pub fn begin_dtmf(
        &mut self,
        dtmf: media_core::DtmfEventInfo,
        timestamp_nano: u64,
    ) -> RtpAdapterResult<()> {
        if self.pending.is_some() {
            return Err(RtpAdapterError::PendingSample);
        }
        let Some(state) = self.dtmf.as_ref() else {
            return Ok(());
        };
        if !state.allowed_events.supports_event(dtmf.event) {
            return Err(RtpAdapterError::UnsupportedDtmfEvent { event: dtmf.event });
        }
        let rate = state.clock_rate;
        let anchor = self
            .audio_clock_anchor
            .unwrap_or((timestamp_nano, self.packetizer.rtp_header().timestamp));
        let start = rtp_formats::packet::packetizer::rtp_timestamp_from_pts_ns(
            timestamp_nano,
            anchor.0,
            u64::from(anchor.1),
            u64::from(rate),
        );
        let ticks = if dtmf.clock_rate == 0 || dtmf.clock_rate == rate {
            dtmf.duration_ticks
        } else {
            let denominator = u64::from(dtmf.clock_rate);
            let scaled =
                (u64::from(dtmf.duration_ticks) * u64::from(rate) + denominator / 2) / denominator;
            u32::try_from(scaled).map_err(|_| RtpAdapterError::SampleTooLarge)?
        };
        let tone = DtmfToneEvent {
            rtp_timestamp: start,
            clock_rate: rate,
            event: dtmf.event,
            volume_dbm0: dtmf.volume_dbm0,
            duration_ticks: ticks,
            end: dtmf.end,
        };
        // Nominal 20 ms reports in the negotiated telephone-event clock.
        let step = (rate / 50).clamp(1, u32::from(u16::MAX)) as u16;
        let mut sender = state.packetizer.clone();
        let packets = sender.packetize_tone(tone, step, MAX_SAMPLE_PACKETS)?;
        self.pending = Some(Box::new(PendingSample {
            packets: packets.into_iter(),
            handed_off: 0,
            kind: PendingKind::Dtmf {
                sender,
                anchor,
                start,
            },
            first_pts_ns: (u64::from(rate) == self.clock_rate).then_some(timestamp_nano),
        }));
        Ok(())
    }

    fn sync_packetizer_sequence(&mut self) {
        let mut hdr = self.packetizer.rtp_header().clone();
        if hdr.sequence_number != self.next_sequence {
            hdr.sequence_number = self.next_sequence;
            self.packetizer.set_rtp_header(hdr);
        }
    }

    /// Reserves the next RTP sequence number on this track's SSRC so interleaved
    /// auxiliary payload types (e.g. RFC 4733 `telephone-event` DTMF, RFC 2198 RED+ULPFEC)
    /// share the single monotonic sequence space.
    #[inline]
    pub fn alloc_sequence(&mut self) -> u16 {
        let seq = self.next_sequence;
        self.next_sequence = self.next_sequence.wrapping_add(1);
        self.sync_packetizer_sequence();
        seq
    }

    /// Cache out-of-band `MediaFrame::VideoConfig` sequence headers (`SPS`/`PPS`/`VPS`/AV1 `SequenceHeader`)
    /// inside the underlying codec packetizer without emitting packets or advancing RTP sequence numbers.
    pub fn cache_config(&mut self, frame: MediaFrame) -> RtpAdapterResult<()> {
        if self.pending.is_some() {
            return Err(RtpAdapterError::PendingSample);
        }
        if !frame.is_sequence_header() {
            return Err(RtpAdapterError::ExpectedConfiguration);
        }
        if frame.retained_bytes() > MAX_SAMPLE_BYTES {
            return Err(RtpAdapterError::SampleTooLarge);
        }
        if let Some(spec) = self.framed_audio {
            spec.check_egress(&frame)
                .diagnose(RtpAdapterError::ConfigureTrack)?;
            return Ok(());
        }
        let item = media_frame_to_rtp_packetizer_item(frame).ctx(
            RtpAdapterError::ConfigureTrack,
            |error| {
                frame!(
                    "rtp.convert_configuration",
                    ssrc = self.ssrc,
                    pt = self.payload_type
                )
                .with_reason(error.diagnostic())
            },
        )?;
        if let Some(item) = item {
            self.packetizer
                .packetize(item)
                .ctx(RtpAdapterError::ConfigureTrack, |error| {
                    frame!(
                        "rtp.cache_configuration",
                        ssrc = self.ssrc,
                        pt = self.payload_type
                    )
                    .with_reason(error.diagnostic())
                })?;
        }
        Ok(())
    }

    /// Prepare one bounded sample. Only handing packets to the caller commits
    /// transport sequence numbers, including when the rest of a batch is cancelled.
    pub fn begin_frame(&mut self, frame: MediaFrame) -> RtpAdapterResult<()> {
        if self.pending.is_some() {
            return Err(RtpAdapterError::PendingSample);
        }
        if frame.is_sequence_header() {
            return self.cache_config(frame);
        }
        let bytes = frame.payload_bytes_len();
        if bytes > MAX_SAMPLE_BYTES
            || bytes
                > self
                    .mtu
                    .saturating_sub(16)
                    .max(1)
                    .saturating_mul(MAX_SAMPLE_PACKETS)
        {
            return Err(RtpAdapterError::SampleTooLarge);
        }
        if let Some(spec) = self.framed_audio {
            spec.check_egress(&frame)
                .ctx(RtpAdapterError::PacketizeSample, |e| {
                    frame!(
                        "rtp.audio_packetize",
                        ssrc = self.ssrc,
                        pt = self.payload_type,
                        pts_ns = frame.get_presentation_timestamp_ns(),
                        bytes = bytes
                    )
                    .with_reason(e.diagnostic())
                })?;
        } else if let MediaFrame::Audio { frame_info, .. } = &frame
            && !matches!(
                frame_info.codec_id,
                codec_common::audio::AudioCodecCommon::OPUS
                    | codec_common::audio::AudioCodecCommon::AAC
                    | codec_common::audio::AudioCodecCommon::G711MULawLogarithmicPCM
                    | codec_common::audio::AudioCodecCommon::G711ALawLogarithmicPCM
                    | codec_common::audio::AudioCodecCommon::G722
            )
        {
            return Err(
                rtp_formats::errors::RtpError::UnsupportedAudioCodec(frame_info.codec_id).into(),
            );
        }
        if matches!(&frame,MediaFrame::Audio{frame_info,..} if frame_info.codec_id==codec_common::audio::AudioCodecCommon::OPUS)
            && bytes > self.mtu - 12
        {
            return Err(rtp_formats::errors::RtpError::MTUTooSmall(self.mtu).into());
        }
        // A partial handoff leaves an open AU on the wire. An IDR may
        // restart it only at a distinguishable sampling instant (§4.1).
        let interrupted = if let Some(LastVideoPacket {
            timestamp,
            marker: false,
        }) = self.last_video
            && let MediaFrame::Video {
                payload: codec_common::video::VideoFrameUnit::Vvc { unit },
                ..
            } = &frame
        {
            if !unit.can_start_stream() {
                return Err(rtp_formats::errors::RtpError::VvcConfiguration(
                    "partial handoff requires an independent IDR",
                )
                .into());
            }
            Some(timestamp)
        } else {
            None
        };
        let video = matches!(frame, MediaFrame::Video { .. });
        let switch = (video && frame.video_layer() != self.active_layer.as_deref())
            .then(|| frame.video_layer().map(str::to_owned));
        let timestamp = frame.get_presentation_timestamp_ns();
        let Some(item) = media_frame_to_rtp_packetizer_item(frame)? else {
            return Ok(());
        };
        self.packetizer.set_frame_timestamp_ns(timestamp);
        let ssrc = self.ssrc;
        let pt = self.payload_type;
        let mtu = self.mtu;
        self.packetizer
            .packetize(item)
            .ctx(RtpAdapterError::PacketizeSample, |error| {
                frame!(
                    "rtp.packetize_sample",
                    ssrc,
                    pt,
                    mtu,
                    pts_ns = timestamp,
                    bytes
                )
                .with_reason(error.diagnostic())
            })?;
        let packets = self
            .packetizer
            .build()
            // The caller retries begin_frame() with fresh input, even at the same PTS.
            .inspect_err(|_| self.packetizer.discard_unbuilt())
            .ctx(RtpAdapterError::BuildPackets, |error| {
                frame!(
                    "rtp.build_packets",
                    ssrc,
                    pt,
                    mtu,
                    pts_ns = timestamp,
                    bytes
                )
                .with_reason(error.diagnostic())
            })?;
        let Some(first) = packets.first() else {
            return Ok(());
        };
        if packets.len() > MAX_SAMPLE_PACKETS {
            self.packetizer.discard_built(0);
            return Err(RtpAdapterError::SampleTooLarge);
        }
        if packets.iter().any(|packet| packet.encoded_len() > self.mtu) {
            self.packetizer.discard_built(0);
            return Err(rtp_formats::errors::RtpError::MTUTooSmall(self.mtu).into());
        }
        // Correct continuity only at layer splices. Negative PTS deltas within a layer are valid.
        let mut offset = self.layer_offset;
        if switch.is_some()
            && let Some(LastVideoPacket {
                timestamp: last, ..
            }) = self.last_video
            && first
                .header
                .timestamp
                .wrapping_add(offset)
                .wrapping_sub(last) as i32
                <= 0
        {
            offset = last.wrapping_add(1).wrapping_sub(first.header.timestamp);
        }
        // Compare the actual 90 kHz value after any layer splice. A new
        // nanosecond PTS can still produce the same timestamp.
        if interrupted == Some(first.header.timestamp.wrapping_add(offset)) {
            self.packetizer.discard_built(0);
            return Err(rtp_formats::errors::RtpError::VvcConfiguration(
                "partial handoff requires a different RTP timestamp",
            )
            .into());
        }
        self.pending = Some(Box::new(PendingSample {
            first_pts_ns: Some(timestamp),
            packets: packets.into_iter(),
            handed_off: 0,
            kind: if video {
                PendingKind::Video { switch, offset }
            } else {
                PendingKind::Audio
            },
        }));
        Ok(())
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Limit the handoff to 32 packets and 64 KiB. A single negotiated jumbo
    /// packet must still be deliverable when the outer transport permits it.
    pub fn take_transport_batch(&mut self) -> RtpAdapterResult<RtpEgressBatch> {
        self.take_batch(Self::TRANSPORT_BATCH_PACKETS, self.mtu.max(64 * 1024))
    }

    pub fn cancel_pending(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.packetizer.discard_built(pending.handed_off);
            self.sync_packetizer_sequence();
        }
    }

    /// A budget failure is retryable. The first packet and the sequence counter
    /// are unchanged until both limits allow at least one whole packet.
    pub fn take_batch(
        &mut self,
        max_packets: usize,
        max_bytes: usize,
    ) -> RtpAdapterResult<RtpEgressBatch> {
        let Some(pending) = self.pending.as_mut() else {
            return Ok(RtpEgressBatch::default());
        };
        let mut available = max_bytes;
        let count = pending
            .packets
            .as_slice()
            .iter()
            .take(max_packets)
            .take_while(|p| {
                if let Some(left) = available.checked_sub(p.encoded_len()) {
                    available = left;
                    true
                } else {
                    false
                }
            })
            .count();
        if count == 0 {
            return Err(RtpAdapterError::BatchTooSmall(
                pending.packets.as_slice()[0].encoded_len(),
            ));
        }
        let mut packets: Vec<_> = if count == pending.packets.len() {
            std::mem::take(&mut pending.packets).collect()
        } else {
            pending.packets.by_ref().take(count).collect()
        };
        let first_pts_ns = pending.first_pts_ns.take();
        let rtp_timestamp = match &mut pending.kind {
            PendingKind::Video { switch, offset } => {
                if let Some(layer) = switch.take() {
                    self.active_layer = layer;
                    self.layer_offset = *offset;
                }
                for packet in &mut packets {
                    packet.header.timestamp = packet.header.timestamp.wrapping_add(*offset);
                    self.last_video = Some(LastVideoPacket {
                        timestamp: packet.header.timestamp,
                        marker: packet.header.marker,
                    });
                }
                packets[0].header.timestamp
            }
            PendingKind::Audio => {
                if let Some(pts_ns) = first_pts_ns {
                    let (origin, initial) = *self
                        .audio_clock_anchor
                        .get_or_insert((pts_ns, packets[0].header.timestamp));
                    if let Some(state) = self.dtmf.as_mut()
                        && u64::from(state.clock_rate) == self.clock_rate
                    {
                        // If an event came first, shift the codec packetizer's
                        // origin once. Later batches keep their PCM offsets.
                        state.audio_offset.get_or_insert_with(|| {
                            rtp_formats::packet::packetizer::rtp_timestamp_from_pts_ns(
                                pts_ns,
                                origin,
                                u64::from(initial),
                                self.clock_rate,
                            )
                            .wrapping_sub(packets[0].header.timestamp)
                        });
                    }
                }
                if let Some(offset) = self.dtmf.as_ref().and_then(|state| state.audio_offset)
                    && offset != 0
                {
                    for packet in &mut packets {
                        packet.header.timestamp = packet.header.timestamp.wrapping_add(offset);
                    }
                }
                packets[0].header.timestamp
            }
            PendingKind::Dtmf {
                sender,
                anchor,
                start,
            } => {
                self.audio_clock_anchor.get_or_insert(*anchor);
                if pending.packets.len() == 0 {
                    let state = self.dtmf.as_mut().expect("negotiated DTMF track");
                    state.packetizer = sender.clone();
                }
                // A partial update may start on a continuation segment. Its
                // first packet is then later than the event's original PTS.
                *start
            }
        };
        let clock = first_pts_ns.map(|pts_ns| RtpClockSample {
            ssrc: packets[0].header.ssrc,
            pts_ns,
            rtp_timestamp,
        });
        for packet in &mut packets {
            packet.header.sequence_number = self.next_sequence;
            self.next_sequence = self.next_sequence.wrapping_add(1);
        }
        if pending.packets.len() == 0 {
            self.pending = None;
        } else {
            pending.handed_off += count;
        }
        self.sync_packetizer_sequence();
        Ok(RtpEgressBatch { packets, clock })
    }

    #[cfg(test)]
    fn packetize_frame(&mut self, frame: MediaFrame) -> RtpAdapterResult<Vec<RtpTrivialPacket>> {
        self.begin_frame(frame)?;
        Ok(self.take_batch(MAX_SAMPLE_PACKETS, usize::MAX)?.packets)
    }
}

#[cfg(test)]
mod tests {
    mod parameter_origins;

    use bytes::Bytes;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
    use codec_h264::{
        errors::H264CodecError,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use rtp_formats::codec::telephone_event::DtmfEventPayload;
    use wire_codec::{TextInspect, WireDecode, WireEncode};
    use yams_diagnostics::{DiagnosticReport, find_source};

    use super::*;

    fn rtp_packet(
        ssrc: u32,
        seq: u16,
        ts: u32,
        pt: u8,
        payload: &'static [u8],
    ) -> RtpTrivialPacket {
        let header = rtp_formats::header::RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(ssrc)
            .sequence_number(seq)
            .timestamp(ts)
            .marker(true)
            .build();
        RtpTrivialPacket::new(header, Bytes::from_static(payload))
    }

    #[test]
    fn ordered_reader_validates_mapping_and_preserves_audio_packet_identity() {
        let mut map = RtpMap {
            payload_type: 14,
            encoding_name: "MPA".into(),
            clock_rate: 90_000,
            encoding_params: None,
        };
        let reader = |map: &RtpMap| {
            RtpIngestTrackEngine::depacketizer_and_initial_config(&SDPMediaType::Audio, map, None)
        };
        let (mut depacketizer, initial) = reader(&map).unwrap();
        assert!(initial.is_none());
        let mut packet = rtp_packet(1, 71, 30_000, 14, &[]);
        let mut payload = vec![0; 4 + 417 * 2];
        for offset in [4, 4 + 417] {
            payload[offset..offset + 4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        }
        packet.payload = payload.into();
        depacketizer.enqueue(packet).unwrap();
        let units = depacketizer.try_dump();
        assert_eq!(units.len(), 2);
        for (unit, ts) in units.iter().zip([30_000, 32_351]) {
            assert_eq!(unit.get_sequence_number(), 71);
            assert_eq!(unit.packet_timestamp(), 30_000);
            assert_eq!(unit.rtp_timestamp(), ts);
        }
        map.clock_rate = 44_100;
        assert!(matches!(
            reader(&map),
            Err(RtpAdapterError::InvalidPayload(_))
        ));
    }

    #[test]
    fn ac3_refreshes_the_stream_record_for_bitrate_or_bitstream_mode_changes() {
        use codec_common::audio::Ac3Config;
        use rtp_formats::codec::framed_audio::{Ac3FrameType, Ac3Payload};
        let data = Bytes::from_static(include_bytes!("../../../codec/ac3/tests/surround.ac3"));
        let config = AudioConfig::from_inband_frame(AudioCodecCommon::AC3, data.clone()).unwrap();
        let map = crate::sdp::RtpMediaParameters::from_audio_config(&config)
            .unwrap()
            .rtpmap;
        let payload = Ac3Payload {
            ft: Ac3FrameType::Complete,
            nf: 1,
            data,
        }
        .encode_to_bytes()
        .unwrap();
        for (bsmod, bit_rate_code) in [(0, 8), (1, 6)] {
            let old =
                AudioConfig::Ac3(Ac3Config::try_new(0, 8, bsmod, 7, true, bit_rate_code).unwrap());
            assert!(old.same_decoder_config(&config));
            let mut ingest = RtpIngestTrackEngine::from_sdp(
                SDPMediaType::Audio,
                &map,
                None,
                64,
                Duration::from_millis(20),
            )
            .unwrap();
            ingest.last_audio_config = Some(old);
            let mut packet = rtp_packet(1, 1, 0, map.payload_type, &[]);
            packet.payload = payload.clone();
            let out = ingest.push_rtp(Instant::now(), packet).unwrap();
            assert!(out.inband_config_updated);
            assert!(matches!(
                out.into_media_frames().as_slice(),
                [MediaFrame::AudioConfig { config: current, .. }, MediaFrame::Audio { .. }]
                    if current.same_stream_config(&config)
            ));
        }
    }

    #[test]
    fn retired_rtp_sources_survive_multiple_switches_until_their_own_deadlines() {
        let now = Instant::now();
        let map = RtpMap {
            payload_type: 111,
            encoding_name: "opus".into(),
            clock_rate: 48_000,
            encoding_params: Some(2),
        };
        let mut rx = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &map,
            None,
            64,
            Duration::from_millis(100),
        )
        .unwrap();
        let packet = |ssrc, seq| rtp_packet(ssrc, seq, 0, 111, &[0xf8, 0, 0xfe]);
        for (ssrc, at) in [(1, 0), (2, 5), (3, 10)] {
            rx.push_rtp(now + Duration::from_millis(at), packet(ssrc, 1))
                .unwrap();
        }
        for (ssrc, at) in [(1, 99), (2, 104)] {
            let out = rx
                .push_rtp(now + Duration::from_millis(at), packet(ssrc, 2))
                .unwrap();
            assert_eq!(out.admission, Some(RtpAdmission::RetiredSource));
            assert_eq!(out.accepted_ssrc(), None);
            let padding = rtp_packet(ssrc, 2, 0, 111, &[]).with_padding(4);
            let when = now + Duration::from_millis(at);
            for rejected in [
                rx.push_repair(when, padding.clone()).unwrap(),
                rx.push_rtp(when, padding).unwrap(),
            ] {
                assert_eq!(rejected.admission, Some(RtpAdmission::RetiredSource));
                assert!(rejected.frames.is_empty() && rejected.discontinuity.is_none());
            }
            assert_eq!(rx.primary_ssrc(), Some(3));
        }
        let out = rx
            .push_rtp(now + Duration::from_millis(105), packet(1, 3))
            .unwrap();
        assert_eq!(out.accepted_ssrc(), Some(1));
    }

    #[test]
    fn switching_ssrc_resets_pending_gaps_and_clock_without_reanchoring_same_source() {
        let now = Instant::now();
        let map = RtpMap {
            payload_type: 111,
            encoding_name: "opus".into(),
            clock_rate: 48_000,
            encoding_params: Some(2),
        };
        let mut ingress = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &map,
            None,
            64,
            Duration::from_millis(100),
        )
        .unwrap();
        let packet = |ssrc, seq, ts| rtp_packet(ssrc, seq, ts, 111, &[0xf8, 0, 0xfe]);
        ingress.push_rtp(now, packet(1, 300, 1_000_000)).unwrap();
        let first = ingress.push_rtp(now, packet(1, 301, 1_000_960)).unwrap();
        assert_eq!(first.accepted_ssrc(), Some(1));
        assert_eq!(
            first.frames[0].frame.get_presentation_timestamp_ns(),
            20_000_000
        );
        let pending = ingress.push_rtp(now, packet(1, 303, 1_002_880)).unwrap();
        assert_eq!(pending.accepted_ssrc(), Some(1));
        let duplicate = ingress.push_rtp(now, packet(1, 303, 1_002_880)).unwrap();
        assert_eq!(duplicate.accepted_ssrc(), None);
        assert!(ingress.poll_timeout().is_some());
        let changed = ingress.push_rtp(now, packet(2, 9, 400)).unwrap();
        assert_eq!(changed.accepted_ssrc(), Some(2));
        assert_eq!(
            changed
                .frames
                .last()
                .unwrap()
                .frame
                .get_presentation_timestamp_ns(),
            20_000_000
        );
        assert!(ingress.poll_timeout().is_none());
        let retired = ingress.push_rtp(now, packet(1, 302, 1_001_920)).unwrap();
        assert!(retired.frames.is_empty());
        assert_eq!(retired.accepted_ssrc(), None);
        let next = ingress.push_rtp(now, packet(2, 10, 1360)).unwrap();
        assert_eq!(
            next.frames[0].frame.get_presentation_timestamp_ns(),
            40_000_000
        );
    }

    #[test]
    fn a_broken_out_of_band_pair_fails_both_engines_before_delivery() {
        use codec_h264::errors::H264CodecError;
        use rtp_formats::codec::h264::paramters::errors::H264SDPError;
        use yams_diagnostics::{DiagnosticReport, find_source};

        let map = RtpMap {
            payload_type: 100,
            encoding_name: "H264".into(),
            clock_rate: 90_000,
            encoding_params: None,
        };
        // High-profile fields are absent from this baseline SPS.
        let mut f = FormatParameters {
            fmt: 100, params: "profile-level-id=64001e;sprop-parameter-sets=Z0LAHtkBAfsBEAAAAwAQAAADA8DxQplg,aMuDyyA=".into(),
        };
        for error in [
            RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &map, Some(&f), 64, Duration::ZERO)
                .err()
                .unwrap(),
            RtpEgressTrackEngine::from_sdp(5, &map, Some(&f), 1200)
                .err()
                .unwrap(),
        ] {
            assert!(matches!(error, RtpAdapterError::InvalidPayload(_)));
            assert!(matches!(
                find_source::<H264SDPError>(&error),
                Some(H264SDPError::BuildDecoderConfig(_))
            ));
            assert!(find_source::<H264CodecError>(&error).is_some());
            let report = DiagnosticReport::capture(&error).to_string();
            for part in ["rtp.validate_payload", "pt=100", "h264.build_avcc"] {
                assert!(report.contains(part), "{report}");
            }
            assert!(!report.contains("Z0LAHtkB"));
        }
        f.params = f.params.replace("64001e", "42c01e");
        let engine =
            RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &map, Some(&f), 64, Duration::ZERO)
                .unwrap();
        assert!(matches!(
            engine.pending_initial_config,
            Some(MediaFrame::VideoConfig { .. })
        ));
        f.params.truncate(f.params.find(',').unwrap());
        let engine =
            RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &map, Some(&f), 64, Duration::ZERO)
                .unwrap();
        assert!(engine.pending_initial_config.is_none());
    }

    #[test]
    fn malformed_fmtp_and_damaged_packets_are_reported() {
        let map = RtpMap {
            payload_type: 96,
            encoding_name: "H264".into(),
            clock_rate: 90_000,
            encoding_params: None,
        };
        let bad = FormatParameters {
            fmt: 96,
            params: "packetization-mode=2".into(),
        };
        assert!(RtpEgressTrackEngine::from_sdp(5, &map, Some(&bad), 1200).is_err());
        assert!(
            RtpIngestTrackEngine::from_sdp(
                SDPMediaType::Video,
                &map,
                Some(&bad),
                64,
                Duration::ZERO
            )
            .is_err()
        );
        let mut ingest =
            RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &map, None, 64, Duration::ZERO)
                .unwrap();
        let out = ingest
            .push_rtp(Instant::now(), rtp_packet(5, 10, 9000, 96, &[0x7c]))
            .unwrap();
        assert!(out.frames.is_empty());
        assert_eq!(out.rejected_packets.len(), 1);
        assert_eq!(out.rejected_packets[0].0, 10);
    }

    #[test]
    fn hevc_configuration_survives_a_rejected_update_in_the_same_drain() {
        use codec_hevc::params::{HevcPps, HevcSps, HevcSpsId};
        use std::num::NonZeroU32;
        use wire_codec::WireEncode;

        let map = RtpMap {
            payload_type: 96,
            encoding_name: "H265".into(),
            clock_rate: 90_000,
            encoding_params: None,
        };
        let mut ingest =
            RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &map, None, 64, Duration::ZERO)
                .unwrap();
        let parameter = |seq, ts, payload| {
            let mut pkt = rtp_packet(5, seq, ts, 96, &[]);
            pkt.header.marker = false;
            pkt.payload = payload;
            pkt
        };
        let size = NonZeroU32::new(128).unwrap();
        let sps = HevcSps::minimal_main(size, size, Default::default());
        let pps = HevcPps::default();
        let invalid = HevcPps {
            sps_id: HevcSpsId::try_new(1).unwrap(),
            ..pps
        };
        let idr = |seq, ts| rtp_packet(5, seq, ts, 96, &[0x26, 1, 0xaa]);
        let out = ingest.feed_ordered_packets(vec![
            parameter(4, 100, sps.to_nalu().encode_to_bytes().unwrap()),
            parameter(5, 100, pps.to_nalu().encode_to_bytes().unwrap()),
            idr(6, 100),
            parameter(7, 200, invalid.to_nalu().encode_to_bytes().unwrap()),
            idr(8, 200),
            idr(9, 300),
        ]);
        assert_eq!(out.rejected_packets.len(), 1);
        let (seq, error) = &out.rejected_packets[0];
        assert_eq!(*seq, 8);
        assert_eq!(error.diagnostic().unwrap().code(), "codec.hevc_reference");
        assert!(out.rejected_units.is_empty());
        assert_eq!(ingest.last_dimensions(), Some((128, 128)));
        assert_eq!(out.frames.len(), 3);
        assert!(matches!(
            out.frames[0].frame,
            MediaFrame::VideoConfig { .. }
        ));
        for (frame, ts) in out.frames[1..].iter().zip([100, 300]) {
            assert_eq!(frame.rtp_timestamp, Some(ts));
            assert!(matches!(&frame.frame, MediaFrame::Video {
                payload: VideoFrameUnit::Hevc { nal_units }, ..
            } if nal_units.len() == 3 && nal_units[1] == pps.to_nalu()));
        }
    }

    fn avc_map() -> RtpMap {
        RtpMap {
            payload_type: 96,
            encoding_name: "H264".into(),
            clock_rate: 90_000,
            encoding_params: None,
        }
    }

    fn avc_receiver(fmtp: Option<&FormatParameters>) -> RtpAdapterResult<RtpIngestTrackEngine> {
        RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &avc_map(), fmtp, 64, Duration::ZERO)
    }

    fn avc_pps() -> Pps {
        Pps::try_from((
            ChromaFormatIdc::Chroma420,
            &NalUnit::decode_exact(PPS).unwrap(),
        ))
        .unwrap()
    }

    const SPS: &[u8] = &[
        0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x01, 0xfb, 0x01, 0x10, 0, 0, 3, 0, 0x10, 0, 0, 3, 3,
        0xc0, 0xf1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xcb, 0x83, 0xcb, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0, 0x10];

    #[test]
    fn bad_avc_update_cannot_poison_the_following_idr() {
        let mut foreign = avc_pps();
        foreign.seq_parameter_set_id = 1;
        let wrong_ref = foreign.try_to_nalu().unwrap().encode_to_bytes().unwrap();
        let parameter = |seq, ts, bytes| {
            let mut packet = rtp_packet(5, seq, ts, 96, &[]);
            packet.header.marker = false;
            packet.payload = bytes;
            packet
        };
        for batch in [true, false] {
            for (invalid, kind) in [
                (Bytes::from_static(&[0x67, 0x42]), "sps"),
                (wrong_ref.clone(), "pps"),
            ] {
                let mut ingest = avc_receiver(None).unwrap();
                let packets = vec![
                    parameter(1, 100, Bytes::from_static(SPS)),
                    parameter(2, 100, Bytes::from_static(PPS)),
                    rtp_packet(5, 3, 100, 96, IDR),
                    parameter(4, 200, invalid),
                    rtp_packet(5, 5, 200, 96, IDR),
                    rtp_packet(5, 6, 300, 96, IDR),
                ];
                let mut out = RtpIngestOutput::default();
                if batch {
                    out = ingest.feed_ordered_packets(packets);
                } else {
                    for packet in packets {
                        let next = ingest.push_rtp(Instant::now(), packet).unwrap();
                        out.frames.extend(next.frames);
                        out.rejected_packets.extend(next.rejected_packets);
                        out.rejected_units.extend(next.rejected_units);
                    }
                }
                assert_eq!(out.frames.len(), 3, "batch={batch} bad={kind}");
                assert_eq!(out.rejected_packets.len(), 1);
                assert!(out.rejected_units.is_empty());
                let (_, error) = &out.rejected_packets[0];
                let source = find_source::<H264CodecError>(error).unwrap();
                if kind == "pps" {
                    assert!(matches!(source, H264CodecError::MissingSps { id: 1 }));
                }
                let report = DiagnosticReport::capture(error).to_string();
                for part in [
                    "rtp.h264_sequence",
                    "codec.avc_parameter",
                    "timestamp=200",
                    &format!("kind={kind}"),
                ] {
                    assert!(report.contains(part), "{report}");
                }
                assert!(out.frames[0].frame.is_sequence_header());
                for (item, ts) in out.frames[1..].iter().zip([100, 300]) {
                    assert_eq!(item.rtp_timestamp, Some(ts));
                    let MediaFrame::Video {
                        payload: VideoFrameUnit::H264 { nal_units },
                        ..
                    } = &item.frame
                    else {
                        panic!("expected video")
                    };
                    assert_eq!(nal_units.len(), 3);
                    for (unit, bytes) in nal_units.iter().zip([SPS, PPS, IDR]) {
                        assert_eq!(unit.body.as_ref(), &bytes[1..]);
                    }
                }
            }
        }
    }

    #[test]
    fn malformed_sps_rejects_only_its_access_unit_without_starting_the_clock() {
        let mut ingest = avc_receiver(None).unwrap();
        let mut sps = rtp_packet(5, 10, 9000, 96, &[0x67, 0x42]);
        let mut pps = rtp_packet(5, 11, 9000, 96, &[0x68, 0xcb, 0x83, 0xcb, 0x20]);
        sps.header.marker = false;
        pps.header.marker = false;
        let bad = rtp_packet(5, 12, 9000, 96, &[0x65, 0x88, 0x84]);
        let good = rtp_packet(5, 13, 12000, 96, &[0x41, 0x80]);
        let out = ingest.feed_ordered_packets(vec![sps, pps, bad, good]);
        assert!(!out.inband_config_updated);
        assert_eq!(ingest.last_dimensions(), None);
        assert_eq!(out.rejected_packets.len(), 1);
        assert!(out.rejected_units.is_empty());
        let (seq, error) = &out.rejected_packets[0];
        assert_eq!(*seq, 12);
        let report = yams_diagnostics::DiagnosticReport::capture(error).to_string();
        assert!(report.contains("timestamp=9000"), "{report}");
        assert!(
            yams_diagnostics::find_source::<codec_h264::errors::H264CodecError>(error).is_some()
        );
        assert_eq!(ingest.rejected.total(), 1);
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0].rtp_timestamp, Some(12000));
        assert_eq!(out.frames[0].frame.get_presentation_timestamp_ns(), 0);
    }

    #[test]
    fn earlier_invalid_announced_pps_cannot_be_hidden_by_a_valid_last_pps() {
        use rtp_formats::codec::h264::paramters::builder::RtpH264FmtpBuilder;

        let valid = avc_pps();
        let mut broken = valid.clone();
        broken.pic_parameter_set_id = 2;
        broken.seq_parameter_set_id = 1;
        let params = RtpH264FmtpBuilder::new()
            .sps(Sps::try_from(&NalUnit::decode_exact(SPS).unwrap()).unwrap())
            .unwrap()
            .pps(broken)
            .unwrap()
            .pps(valid)
            .unwrap()
            .build()
            .to_string();
        let fmtp = FormatParameters { fmt: 96, params };
        for error in [
            avc_receiver(Some(&fmtp)).err().unwrap(),
            RtpEgressTrackEngine::from_sdp(5, &avc_map(), Some(&fmtp), 1200)
                .err()
                .unwrap(),
        ] {
            assert!(matches!(
                find_source::<H264CodecError>(&error),
                Some(H264CodecError::MissingSps { id: 1 })
            ));
            let report = DiagnosticReport::capture(&error).to_string();
            for part in [
                "rtp.validate_payload",
                "pt=96",
                "h264.build_avcc",
                "h264.missing_sps",
                "id=1",
            ] {
                assert!(report.contains(part), "{report}");
            }
            assert!(!report.contains("Z0LAHtkB"));
        }
    }

    #[test]
    fn a_partial_avc_announcement_waits_for_the_missing_inband_set() {
        for (declared, missing) in [("Z0LAHtkBAfsBEAAAAwAQAAADA8DxQplg", PPS), ("aMuDyyA=", SPS)] {
            let fmtp = FormatParameters {
                fmt: 96,
                params: format!("sprop-parameter-sets={declared}"),
            };
            let mut receiver = avc_receiver(Some(&fmtp)).unwrap();
            let out = receiver.feed_ordered_packets(vec![
                rtp_packet(5, 1, 100, 96, missing),
                rtp_packet(5, 2, 200, 96, IDR),
            ]);
            assert!(
                out.rejected_packets.is_empty(),
                "{:?}",
                out.rejected_packets
            );
            assert_eq!(out.frames.len(), 2);
            assert!(out.frames[0].frame.is_sequence_header());
            assert_eq!(out.frames[1].rtp_timestamp, Some(200));
            assert_eq!(out.frames[1].frame.get_presentation_timestamp_ns(), 0);
        }
    }

    #[test]
    fn damaged_incomplete_group_reports_its_own_timestamp_but_keeps_the_triggering_idr() {
        let mut receiver = avc_receiver(None).unwrap();
        let mut broken = rtp_packet(5, 1, 100, 96, &[0x67, 0x42]);
        broken.header.marker = false;
        let out = receiver.feed_ordered_packets(vec![broken, rtp_packet(5, 2, 200, 96, IDR)]);
        assert_eq!(out.rejected_packets.len(), 1);
        let report = DiagnosticReport::capture(&out.rejected_packets[0].1).to_string();
        for part in [
            "timestamp=100",
            "first_sequence=1",
            "complete=false",
            "kind=sps",
        ] {
            assert!(report.contains(part), "{report}");
        }
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0].rtp_timestamp, Some(200));
    }

    #[test]
    fn avc_recovery_is_decided_after_grouping_sei_and_picture_packets() {
        for (recovery, independent) in [
            (&[6, 6, 1, 0xc4, 0x80][..], true),
            (&[6, 6, 2, 0x1f, 0x10, 0x80][..], false),
        ] {
            let mut ingest = avc_receiver(None).unwrap();
            let mut packets = Vec::new();
            for (index, bytes) in [SPS, PPS, recovery, &[0x41, 0x9a, 0x24, 0x6c]]
                .into_iter()
                .enumerate()
            {
                let mut packet = rtp_packet(5, index as u16 + 1, 100, 96, bytes);
                packet.header.marker = index == 3;
                packet.header.origins = PacketOrigins::single(40 + index as u64);
                packets.push(packet);
            }
            let out = ingest.feed_ordered_packets(packets);
            assert!(out.rejected_packets.is_empty());
            assert_eq!(out.frames.len(), 2);
            assert!(out.frames[0].frame.is_sequence_header());
            assert!(out.frames[0].origins.units().is_empty());
            assert_eq!(out.frames[1].frame.is_video_key_frame(), independent);
            assert_eq!(out.frames[1].origins.units(), &[40, 41, 42, 43]);
        }
    }

    #[test]
    fn continuity_repair_and_padding_between_fragments_preserve_the_original_sequence_space() {
        let now = Instant::now();
        let fmtp = FormatParameters {
            fmt: 96,
            params: "packetization-mode=1".into(),
        };
        let mut reader = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Video,
            &avc_map(),
            Some(&fmtp),
            64,
            Duration::from_millis(40),
        )
        .unwrap();
        let parity = |ssrc| {
            let mut packet = rtp_packet(ssrc, u16::MAX, 100, 116, &[0x75, 1]);
            packet.header.origins = PacketOrigins::single(84);
            packet
        };
        let unbound = reader.push_repair(now, parity(6)).unwrap();
        assert_eq!(unbound.admission, Some(RtpAdmission::AuxiliaryRejected));
        assert_eq!(unbound.accepted_ssrc(), None);
        assert_eq!(reader.primary_ssrc(), None);
        let mut first = rtp_packet(5, u16::MAX - 1, 100, 96, &[0x7c, 0x85, 0x88, 0x84]);
        first.header.marker = false;
        first.header.origins = PacketOrigins::single(80);
        assert!(reader.push_rtp(now, first).unwrap().frames.is_empty());
        let foreign = reader.push_repair(now, parity(6)).unwrap();
        assert_eq!(foreign.admission, Some(RtpAdmission::AuxiliaryRejected));
        assert_eq!(foreign.accepted_ssrc(), None);
        assert_eq!(reader.primary_ssrc(), Some(5));
        let mut last = rtp_packet(5, 1, 100, 96, &[0x7c, 0x45, 0, 0x10]);
        last.header.origins = PacketOrigins::single(81);
        assert!(
            reader
                .push_rtp(now, last.clone())
                .unwrap()
                .frames
                .is_empty()
        );
        last.header.origins = PacketOrigins::single(82);
        let duplicate = reader.push_rtp(now, last).unwrap();
        assert_eq!(
            duplicate.admission,
            Some(RtpAdmission::Reorder {
                ssrc: 5,
                decision: ReorderDecision::AlreadyBuffered,
            })
        );
        let mut padding = rtp_packet(5, 0, 120, 96, &[]).with_padding(8);
        padding.header.origins = PacketOrigins::single(83);
        assert!(
            reader
                .push_rtp(now, padding.clone())
                .unwrap()
                .frames
                .is_empty()
        );
        let deadline = reader.poll_timeout().unwrap();
        let occupied = reader.push_repair(now, padding).unwrap();
        assert_eq!(
            occupied.admission,
            Some(RtpAdmission::Reorder {
                ssrc: 5,
                decision: ReorderDecision::AlreadyBuffered,
            })
        );
        let mut jump = parity(5);
        jump.header.sequence_number = 300;
        let outside = reader.push_repair(now, jump).unwrap();
        assert_eq!(outside.admission, Some(RtpAdmission::AuxiliaryRejected));
        assert!(outside.frames.is_empty() && outside.discontinuity.is_none());
        assert_eq!(reader.poll_timeout(), Some(deadline));
        let out = reader.push_repair(now, parity(5)).unwrap();
        assert_eq!(out.accepted_ssrc(), Some(5));
        assert!(out.discontinuity.is_none());
        assert!(
            out.rejected_packets.is_empty(),
            "{:?}",
            out.rejected_packets
        );
        assert_eq!(out.frames.len(), 1);
        assert_eq!(out.frames[0].rtp_timestamp, Some(100));
        assert_eq!(out.frames[0].origins.units(), &[80, 81]);
        assert!(out.frames[0].frame.is_video_key_frame());
        let late = reader.push_repair(now, parity(5)).unwrap();
        assert_eq!(
            late.admission,
            Some(RtpAdmission::Reorder {
                ssrc: 5,
                decision: ReorderDecision::BehindWindow,
            })
        );
        assert!(late.frames.is_empty());
        assert_eq!(reader.poll_timeout(), None);
    }

    #[test]
    fn confirmed_gap_cannot_turn_a_surviving_h264_slice_into_a_complete_keyframe() {
        let fmtp = FormatParameters {
            fmt: 96,
            params: "packetization-mode=1".into(),
        };
        for release in ["watchdog", "abandon", "eof", "repaired"] {
            let mut ingest = RtpIngestTrackEngine::from_sdp(
                SDPMediaType::Video,
                &avc_map(),
                Some(&fmtp),
                64,
                Duration::from_millis(40),
            )
            .unwrap();
            let now = Instant::now();
            let first = rtp_packet(5, u16::MAX - 1, 100, 96, IDR);
            assert_eq!(ingest.push_rtp(now, first).unwrap().frames.len(), 1);
            // The first slice of the next picture was sent in a separate
            // packet. Only the FU-A for the second slice survived the gap.
            let mut start = rtp_packet(5, 0, 200, 96, &[0x7c, 0x85, 0x88, 0x84]);
            start.header.marker = false;
            let end = rtp_packet(5, 1, 200, 96, &[0x7c, 0x45, 0, 0x10]);
            for packet in [start, end, rtp_packet(5, 2, 300, 96, IDR)] {
                assert!(ingest.push_rtp(now, packet).unwrap().frames.is_empty());
            }
            let out = match release {
                "watchdog" => ingest
                    .poll_watchdog(ingest.poll_timeout().unwrap())
                    .unwrap(),
                "abandon" => ingest.mark_abandoned(now, &[u16::MAX]).unwrap(),
                "eof" => ingest.finish(),
                _ => {
                    let mut late = rtp_packet(5, u16::MAX, 200, 96, IDR);
                    late.header.marker = false;
                    ingest.push_rtp(now, late).unwrap()
                }
            };
            let times: Vec<_> = out.frames.iter().filter_map(|f| f.rtp_timestamp).collect();
            if release == "repaired" {
                assert_eq!(times, [200, 300]);
            } else {
                assert_eq!(times, [300], "{release}");
            }
        }
    }

    #[test]
    fn confirmed_gaps_bound_each_drain_batch_and_recovery_waits_for_a_later_idr() {
        use rtp_formats::errors::ReassemblyError::SequenceGap;

        let mut reader = avc_receiver(None).unwrap();
        let avc = |seq, payload| rtp_packet(5, seq, u32::from(seq) * 90, 96, payload);
        let prefix = reader.feed_ordered_packets(vec![
            avc(1, IDR),
            avc(3, IDR), // Can be just the last slice of a multi-slice IDR.
            avc(4, &[0x41, 0x9a, 0x24, 0x6c]),
            avc(5, IDR),
            avc(7, IDR),
            avc(8, IDR),
        ]);
        assert!(prefix.more && prefix.discontinuity.is_none());
        assert_eq!(prefix.frames.len(), 1);
        assert_eq!(prefix.frames[0].rtp_timestamp, Some(90));
        for (expected, received, recovered, more) in [(2, 3, 450, true), (6, 7, 720, false)] {
            let batch = reader.finish();
            assert_eq!(
                batch.discontinuity,
                Some(SequenceGap { expected, received })
            );
            assert_eq!(batch.frames.len(), 1);
            assert_eq!(batch.frames[0].rtp_timestamp, Some(recovered));
            assert_eq!(batch.more, more);
        }
        let empty = reader.finish();
        assert!(empty.frames.is_empty() && empty.discontinuity.is_none());
        assert_eq!(reader.ordered_bytes, 0);
    }

    #[test]
    fn h264_incomplete_access_unit_keeps_only_complete_parameter_sets_for_next_idr() {
        let mut ingest = avc_receiver(None).unwrap();
        let now = Instant::now();
        // SPS arrives on its own timestamp. The following AU has a complete
        // PPS but loses its final slice. Neither should produce a frame.
        for (seq, ts, bytes) in [(1, 10, SPS), (2, 20, PPS), (3, 20, &[0x65, 0xaa][..])] {
            let mut packet = rtp_packet(5, seq, ts, 96, bytes);
            packet.header.marker = false;
            let out = ingest.push_rtp(now, packet).unwrap();
            assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
        }
        let out = ingest.push_rtp(now, rtp_packet(5, 4, 30, 96, IDR)).unwrap();
        assert!(out.inband_config_updated);
        assert_eq!(out.frames.len(), 2);
        assert!(out.frames[0].frame.is_sequence_header());
        assert_eq!(out.frames[1].rtp_timestamp, Some(30));
        let MediaFrame::Video {
            payload: VideoFrameUnit::H264 { nal_units },
            ..
        } = &out.frames[1].frame
        else {
            panic!("expected an intact H.264 IDR");
        };
        assert_eq!(nal_units.len(), 3);
        for (nal, bytes) in nal_units.iter().zip([SPS, PPS, IDR]) {
            assert_eq!(nal.body.as_ref(), &bytes[1..]);
        }
    }

    #[test]
    fn failed_avc_packetization_keeps_prefix_and_sequence_for_retry() {
        let mut sender = RtpEgressTrackEngine::from_sdp(5, &avc_map(), None, 1200).unwrap();
        let frame = |pts, units: &[&'static [u8]]| MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(pts),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: units
                    .iter()
                    .map(|b| NalUnit::decode_exact(*b).unwrap())
                    .collect(),
            },
        };
        let first = sender.packetize_frame(frame(0, &[SPS, PPS, IDR])).unwrap();
        assert_eq!(first.len(), 3);
        let error = sender
            .packetize_frame(frame(10, &[&[0x67, 0x42], SPS, IDR]))
            .unwrap_err();
        assert!(matches!(error, RtpAdapterError::PacketizeSample(_)));
        assert!(find_source::<H264CodecError>(&error).is_some());
        let report = DiagnosticReport::capture(&error).to_string();
        for part in [
            "rtp.packetize_sample",
            "ssrc=5",
            "pt=96",
            "pts_ns=10000000",
            "codec.avc_parameter",
            "kind=sps index=0",
        ] {
            assert!(report.contains(part), "{report}");
        }
        let next = sender.packetize_frame(frame(20, &[IDR])).unwrap();
        assert_eq!(next.len(), first.len());
        for (before, after) in first.iter().zip(&next) {
            assert_eq!(before.payload, after.payload);
            assert_eq!(
                before.header.sequence_number.wrapping_add(3),
                after.header.sequence_number
            );
            assert_eq!(
                before.header.timestamp.wrapping_add(1800),
                after.header.timestamp
            );
        }
    }

    #[test]
    fn avcc_all_parameter_sets_reach_sdp_and_idr_even_without_convenience_fields() {
        use codec_common::video::{H264VideoConfig, VideoConfig};
        let sps = Sps::try_from(&NalUnit::decode_exact(SPS).unwrap()).unwrap();
        let mut pps = avc_pps();
        pps.pic_parameter_set_id = 1;
        let avcc = AvcDecoderConfigurationRecord::try_from_parameter_sets(
            [0x42, 0xc0, 0x1e],
            std::slice::from_ref(&sps),
            &[avc_pps(), pps.clone()],
        )
        .unwrap();
        let config = VideoConfig::from(H264VideoConfig {
            sps: None,
            pps: None,
            sps_ext: None,
            avc_decoder_configuration_record: Some(avcc),
        });
        let params = crate::sdp::RtpMediaParameters::from_video_config(&config).unwrap();
        let fmtp = params.fmtp.as_ref().unwrap();
        assert_eq!(fmtp.params.matches(',').count(), 2);
        let mut receiver = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Video,
            &params.rtpmap,
            Some(fmtp),
            64,
            Duration::ZERO,
        )
        .unwrap();
        let inbound = receiver
            .push_rtp(
                Instant::now(),
                rtp_packet(5, 1, 1, params.rtpmap.payload_type, IDR),
            )
            .unwrap();
        let MediaFrame::VideoConfig {
            config: initial, ..
        } = &inbound.frames[0].frame
        else {
            panic!("missing SDP configuration")
        };
        let VideoConfig::H264(initial) = initial.as_ref() else {
            panic!("wrong codec")
        };
        assert_eq!(
            initial
                .avc_decoder_configuration_record
                .as_ref()
                .unwrap()
                .picture_parameter_sets
                .len(),
            2
        );
        let MediaFrame::Video {
            payload: VideoFrameUnit::H264 { nal_units },
            ..
        } = &inbound.frames.last().unwrap().frame
        else {
            panic!("missing IDR")
        };
        assert_eq!(nal_units.len(), 4);
        let mut packetizer = RtpEgressTrackEngine::from_sdp(5, &params.rtpmap, None, 1200).unwrap();
        packetizer
            .cache_config(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config.clone()),
                layer_id: None,
            })
            .unwrap();
        let packets = packetizer
            .packetize_frame(MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(0),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![NalUnit::decode_exact(IDR).unwrap()],
                },
            })
            .unwrap();
        assert_eq!(
            packets
                .iter()
                .map(|p| p.payload[0] & 31)
                .collect::<Vec<_>>(),
            [7, 8, 8, 5]
        );
        let VideoConfig::H264(mut bad) = config else {
            unreachable!()
        };
        let mut unencodable = pps.clone();
        unencodable.weighted_bipred_idc = 4;
        let invalid = VideoConfig::from(H264VideoConfig {
            sps: Some(sps),
            pps: Some(unencodable),
            sps_ext: None,
            avc_decoder_configuration_record: None,
        });
        let err = packetizer
            .cache_config(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(invalid.clone()),
                layer_id: None,
            })
            .unwrap_err();
        assert_eq!(err.diagnostic().unwrap().code(), "wire.length_overflow");
        assert!(crate::sdp::RtpMediaParameters::from_video_config(&invalid).is_err());
        pps.seq_parameter_set_id = 1;
        bad.pps = Some(pps);
        let bad = VideoConfig::H264(bad);
        assert!(crate::sdp::RtpMediaParameters::from_video_config(&bad).is_err());
        assert!(
            packetizer
                .cache_config(MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(bad),
                    layer_id: None
                })
                .is_err()
        );
    }

    #[test]
    fn unfinished_fragment_at_marker_rejects_the_whole_unit_and_recovers() {
        for (codec, complete, start) in [
            ("AV1", &[0x10, 0x30, 0x00][..], &[0x50, 0x30, 0xff][..]),
            ("H265", &[0x26, 1, 0xaa][..], &[0x62, 1, 0x93, 0xbb][..]),
        ] {
            let map = RtpMap {
                payload_type: 96,
                encoding_name: codec.into(),
                clock_rate: 90_000,
                encoding_params: None,
            };
            let mut ingest =
                RtpIngestTrackEngine::from_sdp(SDPMediaType::Video, &map, None, 64, Duration::ZERO)
                    .unwrap();
            let mut first = rtp_packet(5, 1, 100, 96, complete);
            first.header.marker = false;
            let truncated = rtp_packet(5, 2, 100, 96, start);
            let next = rtp_packet(5, 3, 200, 96, complete);
            let out = ingest.feed_ordered_packets(vec![first, truncated, next]);
            assert_eq!(out.frames.len(), 1, "{codec}");
            assert_eq!(out.frames[0].rtp_timestamp, Some(200));
            assert_eq!(out.rejected_packets.len(), 1);
            assert_eq!(out.rejected_packets[0].0, 2);
            assert_eq!(
                out.rejected_packets[0].1.diagnostic().unwrap().code(),
                "rtp.unfinished_fragment"
            );
            assert!(out.rejected_units.is_empty());
        }
    }

    #[test]
    fn vp8_and_vp9_report_bad_packets_without_losing_the_next_reordered_frame() {
        for (codec, bad_frame, good_frame) in [
            ("VP8", &[0x10, 0][..], &[0x10, 0x31, 0, 0, 0x55][..]),
            ("VP9", &[0x0c, 0][..], &[0x0c, 0x88][..]),
        ] {
            let map = RtpMap {
                payload_type: 96,
                encoding_name: codec.into(),
                clock_rate: 90_000,
                encoding_params: None,
            };
            let mut ingest = RtpIngestTrackEngine::from_sdp(
                SDPMediaType::Video,
                &map,
                None,
                64,
                Duration::from_millis(100),
            )
            .unwrap();
            let now = Instant::now();
            let mut push = |seq, bytes| {
                ingest
                    .push_rtp(now, rtp_packet(5, seq, u32::from(seq) * 90, 96, bytes))
                    .unwrap()
            };
            // Padding is valid. Queue the next complete frame behind a gap
            // containing a truncated descriptor and an invalid frame header.
            for (seq, bytes) in [(10, &[][..]), (13, good_frame), (12, bad_frame)] {
                let out = push(seq, bytes);
                assert!(out.frames.is_empty() && out.rejected_packets.is_empty());
            }
            let out = push(11, &[0x80]);
            assert_eq!(
                out.rejected_packets
                    .iter()
                    .map(|(seq, _)| *seq)
                    .collect::<Vec<_>>(),
                [11, 12],
                "{codec}"
            );
            assert_eq!(out.frames.len(), 1, "{codec}");
            assert_eq!(out.frames[0].rtp_timestamp, Some(13 * 90));
            use yams_diagnostics::{DiagnosticReport, find_source};
            let descriptor = &out.rejected_packets[0].1;
            assert!(find_source::<wire_codec::WireCodecError>(descriptor).is_some());
            let frame = &out.rejected_packets[1].1;
            match codec {
                "VP8" => assert!(find_source::<codec_vp8::errors::Vp8CodecError>(frame).is_some()),
                "VP9" => assert!(find_source::<codec_vp9::errors::Vp9CodecError>(frame).is_some()),
                _ => unreachable!(),
            }
            for (sequence, error) in &out.rejected_packets {
                let report = DiagnosticReport::capture(error);
                assert!(
                    report.to_string().contains(&format!("sequence={sequence}")),
                    "{report}"
                );
            }
        }
    }

    #[test]
    fn failed_build_does_not_poison_a_new_h264_sample_at_the_same_pts() {
        use codec_h264::nalu::NalUnit;
        use wire_codec::WireDecode;
        let map = RtpMap {
            payload_type: 96,
            encoding_name: "H264".into(),
            clock_rate: 90_000,
            encoding_params: None,
        };
        let mut engine = RtpEgressTrackEngine::from_sdp(42, &map, None, 64).unwrap();
        let frame = |len| MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(200),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![NalUnit::decode_exact(Bytes::from(vec![0x61; len])).unwrap()],
            },
        };
        let sequence = engine.next_sequence;
        let error = engine.begin_frame(frame(100)).unwrap_err();
        assert!(matches!(error, RtpAdapterError::BuildPackets(_)));
        let report = yams_diagnostics::DiagnosticReport::capture(&error).to_string();
        assert!(
            report.contains("rtp.h264_packetize") && report.contains("mtu=64"),
            "{report}"
        );
        let packets = engine.packetize_frame(frame(2)).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].header.sequence_number, sequence);
    }

    #[test]
    fn egress_failure_keeps_track_frame_and_codec_context_before_transport_commit() {
        use codec_vp8::errors::Vp8CodecError;
        use yams_diagnostics::{DiagnosticReport, find_source};
        let map = RtpMap {
            payload_type: 98,
            encoding_name: "VP8".into(),
            clock_rate: 90_000,
            encoding_params: None,
        };
        let mut engine = RtpEgressTrackEngine::from_sdp(42, &map, None, 300).unwrap();
        let frame = |tag| MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(200),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from(vec![tag, 0, 0, 0x55]),
            },
        };
        let sequence = engine.next_sequence;
        let error = engine.begin_frame(frame(0x51)).unwrap_err();
        assert!(matches!(error, RtpAdapterError::PacketizeSample(_)));
        assert!(matches!(
            find_source::<Vp8CodecError>(&error),
            Some(Vp8CodecError::TruncatedPartition0 {
                declared: 2,
                actual: 1,
                ..
            })
        ));
        let report = DiagnosticReport::capture(&error).to_string();
        for field in [
            "ssrc=42",
            "pt=98",
            "mtu=300",
            "pts_ns=200",
            "frame_index=0",
            "bytes=4",
        ] {
            assert!(report.contains(field), "{report}");
        }
        let empty = engine.take_transport_batch().unwrap();
        assert!(empty.packets.is_empty());
        assert!(empty.clock.is_none());
        assert_eq!(
            engine.packetize_frame(frame(0x31)).unwrap()[0]
                .header
                .sequence_number,
            sequence
        );
    }

    #[test]
    fn vp8_egress_to_ingest_roundtrip_extracts_inband_video_config_and_reorders_packets() {
        let t0 = Instant::now();
        let rtpmap = RtpMap {
            payload_type: 98,
            encoding_name: iana_formats::media_types::SUBTYPE_VP8.to_owned(),
            clock_rate: 90_000,
            encoding_params: None,
        };

        let mut egress = RtpEgressTrackEngine::from_sdp(0x1234_5678, &rtpmap, None, 300).unwrap();
        let mut ingest = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Video,
            &rtpmap,
            None,
            64,
            Duration::from_millis(120),
        )
        .unwrap();

        // Build a 700-byte VP8 keyframe (320x240) so MTU=300 splits it across 3 RTP packets!
        let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
        raw_vp8.resize(700, 0x55);
        let keyframe = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(100),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from(raw_vp8.clone()),
            },
        };

        egress.begin_frame(keyframe.clone()).unwrap();
        assert!(matches!(
            egress.begin_frame(keyframe.clone()),
            Err(RtpAdapterError::PendingSample)
        ));
        assert!(matches!(
            egress.take_batch(1, 1),
            Err(RtpAdapterError::BatchTooSmall(_))
        ));
        let part = egress.take_batch(2, 300).unwrap();
        assert_eq!(
            part.clock,
            Some(RtpClockSample {
                ssrc: 0x1234_5678,
                pts_ns: 100_000_000,
                rtp_timestamp: part.packets[0].header.timestamp,
            })
        );
        let part = part.packets;
        assert_eq!(part.len(), 1);
        assert!(!part[0].header.marker);
        let second = egress.take_batch(1, 600).unwrap();
        assert!(second.clock.is_none());
        let second = second.packets;
        assert_eq!(
            second[0].header.sequence_number,
            part[0].header.sequence_number.wrapping_add(1)
        );
        assert!(egress.has_pending());
        egress.cancel_pending();
        // Reusing the same PTS after cancellation is valid. A new layer
        // starts one tick after the last handed-off timestamp.
        egress
            .begin_frame(keyframe.with_video_layer(Some("next".into())))
            .unwrap();
        let switched = egress.take_transport_batch().unwrap();
        let pkts = switched.packets;
        let adjusted = part[0].header.timestamp.wrapping_add(1);
        assert!(pkts.iter().all(|p| p.header.timestamp == adjusted));
        assert_eq!(
            switched.clock,
            Some(RtpClockSample {
                ssrc: 0x1234_5678,
                pts_ns: 100_000_000,
                rtp_timestamp: adjusted,
            })
        );
        assert_eq!(
            pkts[0].header.sequence_number,
            part[0].header.sequence_number.wrapping_add(2)
        );
        assert_eq!(pkts.len(), 3);
        assert!(pkts.iter().all(|p| p.header.payload_type() == 98));

        // Deliver packet 0, then packet 2 out-of-order (creating a gap at packet 1), then packet 1!
        let out0 = ingest.push_rtp(t0, pkts[0].clone()).unwrap();
        assert!(out0.frames.is_empty());

        let out2 = ingest
            .push_rtp(t0 + Duration::from_millis(5), pkts[2].clone())
            .unwrap();
        assert!(out2.frames.is_empty());
        assert_eq!(ingest.poll_timeout(), Some(t0 + Duration::from_millis(125)));

        let out1 = ingest
            .push_rtp(t0 + Duration::from_millis(10), pkts[1].clone())
            .unwrap();
        assert!(ingest.poll_timeout().is_none());
        assert!(out1.inband_config_updated);
        // Must emit deduplicated in-band VideoConfig(320x240) + reassembled VP8 KeyFrame!
        assert_eq!(out1.frames.len(), 2);
        assert!(matches!(
            out1.frames[0].frame,
            MediaFrame::VideoConfig { .. }
        ));
        assert_eq!(ingest.last_dimensions(), Some((320, 240)));
        match &out1.frames[1].frame {
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Vp8 { frame },
            } => {
                assert_eq!(frame_info.codec_id, VideoCodecCommon::VP8);
                assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
                assert_eq!(frame.as_ref(), raw_vp8.as_slice());
            }
            other => panic!("expected VP8 MediaFrame::Video, got {other:?}"),
        }
    }

    #[test]
    fn aggregated_aac_uses_the_signalled_clock_for_every_access_unit() {
        use crate::sdp::RtpMediaParameters;
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;

        for (raw, hz, step) in [
            (&[0x2b, 0x11, 0x88, 0][..], 48_000, 2_048_u64),
            (&[0xeb, 0x09, 0x88, 0], 48_000, 2_048),
            (&[0x2b, 0x11, 0x8a, 0], 48_000, 1_920),
            (&[0x11, 0x94], 48_000, 960),
            (&[0x31, 0x94, 0], 48_000, 960), // Scalable, layer 0
            (&[0xa1, 0x94, 0], 48_000, 960), // ER AAC Scalable, layer 0
            (&[0xb9, 0x91, 0], 48_000, 512), // ER AAC LD
            (&[0xb9, 0x95, 0], 48_000, 480),
            (&[0xf8, 0xe6, 0x40, 0], 48_000, 512), // ER AAC ELD
            (&[0xf8, 0xe6, 0x50, 0], 48_000, 480),
            (&[0xf8, 0xe6, 0x41, 0x2a, 0xc0, 0], 48_000, 512), // single-rate LD-SBR
            (&[0xf8, 0xe6, 0x51, 0x2a, 0xc0, 0], 48_000, 480),
            (&[0xf8, 0xec, 0x41, 0xaa, 0xc0, 0], 48_000, 1_024), // dual-rate, 24 kHz core
            (&[0xf8, 0xec, 0x51, 0xaa, 0xc0, 0], 48_000, 960),
            (&[0x11, 0x90], 48_000, 1_024),
            (&[0x2e, 0x17, 0x80, 0x1c, 0xb6, 0x08, 0], 14_700, 2_048),
            (&[0x2b, 0x11, 0x89, 0, 0], 48_000, 2_048),
        ] {
            let config = AudioConfig::from(AudioSpecificConfig::parse(raw).unwrap());
            let offer = RtpMediaParameters::from_audio_config(&config).unwrap();
            assert_eq!(offer.rtpmap.clock_rate, hz);
            assert_eq!(offer.rtpmap.encoding_params, Some(2));
            let mut fmtp = offer.fmtp.unwrap();
            let original = fmtp.params.clone();
            if step != 1_024 {
                assert!(
                    original
                        .split(';')
                        .any(|field| field == format!("constantDuration={step}"))
                );
            }
            // A peer may omit constantDuration or negotiate a different one.
            let basic = original
                .split(';')
                .filter(|s| !s.starts_with("constantDuration="))
                .collect::<Vec<_>>()
                .join(";");
            for (params, duration) in [
                (basic.clone(), step),
                (original, step),
                (format!("{basic};constantDuration=1440"), 1_440),
            ] {
                fmtp.params = params;
                let mut ingest = RtpIngestTrackEngine::from_sdp(
                    SDPMediaType::Audio,
                    &offer.rtpmap,
                    Some(&fmtp),
                    64,
                    Duration::from_millis(100),
                )
                .unwrap();
                // Two one-byte AUs, sizeLength 13, index lengths 3.
                let packet = rtp_packet(
                    1,
                    10,
                    123,
                    offer.rtpmap.payload_type,
                    &[0, 32, 0, 8, 0, 8, 0xe0, 0xe0],
                );
                let frames = ingest
                    .push_rtp(Instant::now(), packet)
                    .unwrap()
                    .into_media_frames();
                assert_eq!(frames.len(), 3);
                assert_eq!(frames[1].get_presentation_timestamp_ns(), 0);
                assert_eq!(
                    frames[2].get_presentation_timestamp_ns(),
                    duration * 1_000_000_000 / hz
                );
            }
        }
    }

    #[test]
    fn opus_egress_to_ingest_emits_initial_audio_config_and_watchdog_skips_lost_packet() {
        let t0 = Instant::now();
        let rtpmap = RtpMap {
            payload_type: 111,
            encoding_name: iana_formats::media_types::SUBTYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            encoding_params: Some(2),
        };

        let mut egress = RtpEgressTrackEngine::from_sdp(0xABCD_EF01, &rtpmap, None, 1200).unwrap();
        let mut ingest = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &rtpmap,
            None,
            64,
            Duration::from_millis(100),
        )
        .unwrap();

        let make_opus = |ts_ms: u64, byte: u8| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ms * 1_000_000,
            ),
            payload: Bytes::from(vec![0xF8, byte, 0xFE]),
        };

        let p0 = egress.packetize_frame(make_opus(0, 1)).unwrap().remove(0);
        let _p1_lost = egress.packetize_frame(make_opus(20, 2)).unwrap().remove(0);
        let p2 = egress.packetize_frame(make_opus(40, 3)).unwrap().remove(0);

        // First packet emits initial Opus AudioConfig + Audio frame #1
        let out0 = ingest.push_rtp(t0, p0).unwrap();
        assert_eq!(out0.frames.len(), 2);
        assert!(matches!(
            out0.frames[0].frame,
            MediaFrame::AudioConfig { .. }
        ));
        assert!(matches!(out0.frames[1].frame, MediaFrame::Audio { .. }));

        // p1 is permanently lost; p2 arrives at t0 + 20ms and opens a gap watchdog
        let out2_early = ingest.push_rtp(t0 + Duration::from_millis(20), p2).unwrap();
        assert!(out2_early.frames.is_empty());
        let deadline = ingest.poll_timeout().expect("gap watchdog armed");
        assert_eq!(deadline, t0 + Duration::from_millis(120));

        // Deterministic timer poll at deadline flushes p2 without waiting for more packets!
        let flushed = ingest.poll_watchdog(deadline).unwrap();
        assert_eq!(flushed.frames.len(), 1);
        assert_eq!(
            flushed.frames[0].frame.get_presentation_timestamp_ns(),
            40_000_000
        );

        // A second gap behind an abandoned head must get its own timer even if no more packets arrive.
        let a = egress.packetize_frame(make_opus(60, 4)).unwrap().remove(0);
        let b = egress.packetize_frame(make_opus(80, 5)).unwrap().remove(0);
        let _lost = egress.packetize_frame(make_opus(100, 6)).unwrap();
        let c = egress.packetize_frame(make_opus(120, 7)).unwrap().remove(0);
        assert!(ingest.push_rtp(deadline, b).unwrap().frames.is_empty());
        assert!(ingest.push_rtp(deadline, c).unwrap().frames.is_empty());
        let now = deadline + Duration::from_millis(15);
        let ready = ingest
            .mark_abandoned(now, &[a.header.sequence_number])
            .unwrap();
        assert_eq!(
            ready.frames[0].frame.get_presentation_timestamp_ns(),
            80_000_000
        );
        let next = now + Duration::from_millis(100);
        assert_eq!(ingest.poll_timeout(), Some(next));
        assert!(ingest.push_rtp(now, a).unwrap().frames.is_empty());
        assert_eq!(
            ingest.poll_watchdog(next).unwrap().frames[0]
                .frame
                .get_presentation_timestamp_ns(),
            120_000_000
        );
        assert_eq!(ingest.poll_timeout(), None);
    }

    #[test]
    fn ingest_interleaves_audio_and_dtmf_in_shared_sequence_space_and_validates_ssrc() {
        let rtpmap = RtpMap {
            payload_type: 0,
            encoding_name: "PCMU".to_owned(),
            clock_rate: 8_000,
            encoding_params: Some(1),
        };
        let mut ingest = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &rtpmap,
            None,
            32,
            Duration::from_millis(120),
        )
        .unwrap()
        .with_telephone_event_pt(101, 8_000);
        let t0 = Instant::now();
        let make_audio = |seq: u16, ts: u32, ssrc: u32| {
            let mut hdr = rtp_formats::header::RtpHeaderBuilder::new(0u8.try_into().unwrap())
                .ssrc(ssrc)
                .build();
            hdr.sequence_number = seq;
            hdr.timestamp = ts;
            RtpTrivialPacket::new(hdr, Bytes::from(vec![0xFFu8; 160]))
        };
        let make_dtmf = |seq: u16, ts: u32, ssrc: u32, event: u8, end: bool, dur: u16| {
            let mut hdr = rtp_formats::header::RtpHeaderBuilder::new(101u8.try_into().unwrap())
                .ssrc(ssrc)
                .build();
            hdr.sequence_number = seq;
            hdr.timestamp = ts;
            let payload = DtmfEventPayload::new(event, end, 10, dur)
                .unwrap()
                .encode_to_bytes()
                .unwrap();
            RtpTrivialPacket::new(hdr, payload)
        };

        let ssrc = 0xCAFE_BABEu32;
        let out0 = ingest.push_rtp(t0, make_audio(10, 8_000, ssrc)).unwrap();
        assert_eq!(out0.accepted_ssrc(), Some(ssrc));
        assert_eq!(ingest.poll_timeout(), None);

        // Interleaved DTMF packets share seq 11, 12, 13 with audio seq 10, 14 — zero gaps/stalls!
        let out1 = ingest
            .push_rtp(
                t0 + Duration::from_millis(20),
                make_dtmf(11, 8_160, ssrc, 5, false, 160),
            )
            .unwrap();
        assert_eq!(out1.accepted_ssrc(), Some(ssrc));
        assert_eq!(ingest.poll_timeout(), None);

        let out2 = ingest
            .push_rtp(t0 + Duration::from_millis(40), make_audio(12, 8_160, ssrc))
            .unwrap();
        assert_eq!(out2.accepted_ssrc(), Some(ssrc));
        assert_eq!(ingest.poll_timeout(), None);
        assert_eq!(out2.frames.len(), 1);

        let out3 = ingest
            .push_rtp(
                t0 + Duration::from_millis(60),
                make_dtmf(13, 8_160, ssrc, 5, true, 480),
            )
            .unwrap();
        assert_eq!(out3.accepted_ssrc(), Some(ssrc));
        assert_eq!(ingest.poll_timeout(), None);
        assert_eq!(out3.dtmf_events.len(), 1);
        assert_eq!(out3.dtmf_events[0].event.event, 5);
        assert!(out3.dtmf_events[0].event.end);
        assert_eq!(out3.dtmf_events[0].timestamp_nano, 20_000_000);

        // Second DTMF at a later timestamp produces a strictly greater non-zero timestamp_nano.
        let out4 = ingest
            .push_rtp(t0 + Duration::from_millis(80), make_audio(14, 8_320, ssrc))
            .unwrap();
        assert_eq!(out4.accepted_ssrc(), Some(ssrc));
        assert_eq!(ingest.poll_timeout(), None);

        let out5 = ingest
            .push_rtp(
                t0 + Duration::from_millis(100),
                make_dtmf(15, 8_480, ssrc, 9, true, 320),
            )
            .unwrap();
        assert_eq!(out5.dtmf_events.len(), 1);
        assert_eq!(out5.dtmf_events[0].timestamp_nano, 60_000_000);
        assert!(out5.dtmf_events[0].timestamp_nano > out3.dtmf_events[0].timestamp_nano);

        // Late packet from retired SSRC after a source switch must be ignored cleanly (including DTMF).
        let new_ssrc = 0xDEAD_BEEFu32;
        let sw = ingest
            .push_rtp(
                t0 + Duration::from_millis(120),
                make_audio(1, 1_000, new_ssrc),
            )
            .unwrap();
        assert_eq!(sw.accepted_ssrc(), Some(new_ssrc));
        let retired = ingest
            .push_rtp(
                t0 + Duration::from_millis(130),
                make_dtmf(16, 8_640, ssrc, 1, true, 160),
            )
            .unwrap();
        assert_eq!(retired.accepted_ssrc(), None);
        assert!(retired.dtmf_events.is_empty());
    }

    #[test]
    fn dtmf_before_the_first_audio_packet_keeps_one_origin_across_batches() {
        let map = RtpMap {
            payload_type: 0,
            encoding_name: "PCMU".into(),
            clock_rate: 8_000,
            encoding_params: Some(1),
        };
        let mut tx = RtpEgressTrackEngine::from_sdp(42, &map, None, 1200)
            .unwrap()
            .with_telephone_event_pt(126, 8_000)
            .unwrap();
        let mut rx = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &map,
            None,
            64,
            Duration::from_millis(100),
        )
        .unwrap()
        .with_telephone_event_pt(126, 8_000);
        let now = Instant::now();
        let tone = media_core::DtmfEventInfo {
            event: 3,
            volume_dbm0: 10,
            duration_ticks: 160,
            clock_rate: 8_000,
            end: false,
        };
        tx.begin_dtmf(tone, 1_000_000_000).unwrap();
        let mut first_batch = tx.take_transport_batch().unwrap();
        let first = first_batch.packets.remove(0);
        let start = first.header.timestamp;
        assert_eq!(
            first_batch.clock,
            Some(RtpClockSample {
                ssrc: 42,
                pts_ns: 1_000_000_000,
                rtp_timestamp: start,
            })
        );
        assert!(rx.push_rtp(now, first).unwrap().dtmf_events.is_empty());

        // A simultaneous audio sample spans multiple packets, preserving
        // each packet's intra-frame sample offset.
        tx.begin_frame(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::G711MULawLogarithmicPCM,
                FrameType::CodedFrames,
                SampleRate::Hz8000,
                SampleFormat::U8,
                ChannelLayout::Mono,
                1_020_000_000,
            ),
            payload: Bytes::from(vec![0xff; 1600]),
        })
        .unwrap();
        let mut ticks = 160;
        while tx.has_pending() {
            let mut batch = tx.take_batch(1, 1200).unwrap();
            let packet = batch.packets.remove(0);
            assert_eq!(
                batch.clock,
                (ticks == 160).then_some(RtpClockSample {
                    ssrc: 42,
                    pts_ns: 1_020_000_000,
                    rtp_timestamp: start.wrapping_add(160),
                })
            );
            assert_eq!(packet.header.timestamp, start.wrapping_add(ticks));
            let pts = u64::from(ticks) * 125_000;
            ticks += packet.payload.len() as u32;
            let out = rx.push_rtp(now, packet).unwrap();
            assert_eq!(
                out.frames
                    .last()
                    .unwrap()
                    .frame
                    .get_presentation_timestamp_ns(),
                pts
            );
        }
        tx.begin_dtmf(
            media_core::DtmfEventInfo {
                duration_ticks: 1920,
                end: true,
                ..tone
            },
            1_000_000_000,
        )
        .unwrap();
        let mut received = Vec::new();
        for packet in tx.take_transport_batch().unwrap().packets {
            assert!(!packet.header.marker);
            assert_eq!(packet.header.timestamp, start);
            received.extend(rx.push_rtp(now, packet).unwrap().dtmf_events);
        }
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].timestamp_nano, 0);
        assert_eq!(received[0].event.duration_ticks, 1920);
        assert!(received[0].event.end);
    }

    #[test]
    fn partial_telephone_event_uses_the_event_origin_only_on_the_primary_clock() {
        let map = RtpMap {
            payload_type: 0,
            encoding_name: "PCMU".into(),
            clock_rate: 8_000,
            encoding_params: Some(1),
        };
        for rate in [8_000, 48_000] {
            let mut tx = RtpEgressTrackEngine::from_sdp(42, &map, None, 1200)
                .unwrap()
                .with_telephone_event_pt(126, rate)
                .unwrap();
            let tone = media_core::DtmfEventInfo {
                event: 3,
                volume_dbm0: 10,
                duration_ticks: u32::from(u16::MAX),
                clock_rate: rate,
                end: false,
            };
            tx.begin_dtmf(tone, 1_000_000_000).unwrap();
            let first = tx.take_transport_batch().unwrap();
            let start = first.packets[0].header.timestamp;
            let sample = (rate == 8_000).then_some(RtpClockSample {
                ssrc: 42,
                pts_ns: 1_000_000_000,
                rtp_timestamp: start,
            });
            assert_eq!(first.clock, sample);
            tx.begin_dtmf(
                media_core::DtmfEventInfo {
                    duration_ticks: tone.duration_ticks + 160,
                    end: true,
                    ..tone
                },
                1_000_000_000,
            )
            .unwrap();
            let continuation = tx.take_transport_batch().unwrap();
            assert!(
                continuation
                    .packets
                    .iter()
                    .all(|p| p.header.timestamp == start.wrapping_add(tone.duration_ticks))
            );
            assert_eq!(continuation.clock, sample);
        }
    }

    #[test]
    fn dtmf_old_maximum_at_48khz_survives_reordering_and_bounded_handoff() {
        let map = RtpMap {
            payload_type: 111,
            encoding_name: iana_formats::media_types::SUBTYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            encoding_params: Some(2),
        };
        let mut tx = RtpEgressTrackEngine::from_sdp(42, &map, None, 1200)
            .unwrap()
            .with_telephone_event_pt(126, 48_000)
            .unwrap();
        let mut rx = RtpIngestTrackEngine::from_sdp(
            SDPMediaType::Audio,
            &map,
            None,
            64,
            Duration::from_millis(100),
        )
        .unwrap()
        .with_telephone_event_pt(126, 48_000);
        let now = Instant::now();
        let opus = |pts_ns| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                pts_ns,
            ),
            payload: Bytes::from_static(&[0xf8, 1, 0xfe]),
        };
        let audio = tx.packetize_frame(opus(1_000_000_000)).unwrap().remove(0);
        let seq = audio.header.sequence_number;
        let start = audio.header.timestamp.wrapping_add(960);
        assert_eq!(rx.push_rtp(now, audio).unwrap().frames.len(), 2);
        let info = media_core::DtmfEventInfo {
            event: 5,
            volume_dbm0: 10,
            duration_ticks: u32::from(u16::MAX),
            clock_rate: 8_000,
            end: true,
        };
        for clock_rate in [1, 48_000] {
            let oversized = media_core::DtmfEventInfo {
                duration_ticks: u32::MAX,
                clock_rate,
                ..info
            };
            assert!(tx.begin_dtmf(oversized, 1_020_000_000).is_err());
            assert!(!tx.has_pending());
            assert_eq!(tx.next_sequence, seq.wrapping_add(1));
        }
        tx.begin_dtmf(info, 1_020_000_000).unwrap();
        assert!(matches!(
            tx.take_batch(32, 15),
            Err(RtpAdapterError::BatchTooSmall(16))
        ));
        assert_eq!(tx.next_sequence, seq.wrapping_add(1));
        assert!(matches!(
            tx.begin_frame(opus(1_040_000_000)),
            Err(RtpAdapterError::PendingSample)
        ));
        let mut packets = Vec::new();
        while tx.has_pending() {
            let batch = tx.take_transport_batch().unwrap();
            assert!((1..=32).contains(&batch.packets.len()));
            assert_eq!(
                batch.clock,
                packets.is_empty().then_some(RtpClockSample {
                    ssrc: 42,
                    pts_ns: 1_020_000_000,
                    rtp_timestamp: start,
                })
            );
            packets.extend(batch.packets);
        }
        assert_eq!(packets.len(), 6 * 71);
        assert_eq!(packets[0].header.timestamp, start);
        assert_eq!(packets[0].header.sequence_number, seq.wrapping_add(1));
        let mut foreign = packets[0].clone();
        foreign.header.ssrc = 99;
        let rejected = rx.push_rtp(now, foreign).unwrap();
        assert_eq!(rejected.admission, Some(RtpAdmission::AuxiliaryRejected));
        assert_eq!(rejected.accepted_ssrc(), None);
        assert!(rejected.dtmf_events.is_empty() && rejected.frames.is_empty());
        assert_eq!(rx.primary_ssrc(), Some(42));
        // Delay the entire first set of boundary reports until after the next segment starts.
        packets[68..72].rotate_right(1);
        let mut events = Vec::new();
        for p in packets {
            let out = rx.push_rtp(now, p).unwrap();
            assert!(out.rejected_packets.is_empty());
            events.extend(out.dtmf_events);
        }
        assert_eq!(events.len(), 1);
        let event = events[0];
        assert_eq!(event.timestamp_nano, 20_000_000);
        assert_eq!(event.event.rtp_timestamp, start);
        assert_eq!(event.event.duration_ticks, info.duration_ticks * 6);
        assert_eq!(event.event.clock_rate, 48_000);
        assert!(event.event.end);
        let next = tx.packetize_frame(opus(9_220_000_000)).unwrap().remove(0);
        assert_eq!(next.header.sequence_number, seq.wrapping_add(427));
        let out = rx.push_rtp(now, next).unwrap();
        assert_eq!(
            out.frames[0].frame.get_presentation_timestamp_ns(),
            8_220_000_000
        );
        assert!(rx.poll_timeout().is_none());
    }

    #[test]
    fn egress_packetize_dtmf_aligns_clock_sequence_fmtp_and_non_end_flag() {
        let rtpmap = RtpMap {
            payload_type: 0,
            encoding_name: "PCMU".to_owned(),
            clock_rate: 8_000,
            encoding_params: Some(1),
        };
        let fmtp = TelephoneEventFmtp::parse_text("0-11").unwrap();
        let mut egress = RtpEgressTrackEngine::from_sdp(0x42, &rtpmap, None, 1200)
            .unwrap()
            .with_telephone_event_fmtp(101, 8_000, Some(fmtp))
            .unwrap();

        let make_pcmu = |pts_ns: u64| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::G711MULawLogarithmicPCM,
                FrameType::CodedFrames,
                SampleRate::Hz8000,
                SampleFormat::U8,
                ChannelLayout::Mono,
                pts_ns,
            ),
            payload: Bytes::from(vec![0xFFu8; 160]),
        };

        // Emit first audio frame at non-zero origin_ns = 1s.
        egress.begin_frame(make_pcmu(1_000_000_000)).unwrap();
        let audio0 = egress.take_transport_batch().unwrap().packets;
        assert_eq!(audio0.len(), 1);
        let initial_ts = audio0[0].header.timestamp;
        let seq0 = audio0[0].header.sequence_number;

        // Unsupported DTMF event outside negotiated fmtp "0-11" must return a typed error.
        let bad = media_core::DtmfEventInfo {
            event: 12,
            volume_dbm0: 10,
            duration_ticks: 160,
            clock_rate: 8_000,
            end: true,
        };
        let err = egress.begin_dtmf(bad, 1_040_000_000).unwrap_err();
        assert!(matches!(
            err,
            RtpAdapterError::UnsupportedDtmfEvent { event: 12 }
        ));
        assert_eq!(
            egress.packetizer.rtp_header().sequence_number,
            seq0.wrapping_add(1)
        );

        // Non-end intermediate DTMF update must emit E=0 (not E=1) aligned to (origin_ns, initial_ts).
        let mid = media_core::DtmfEventInfo {
            event: 5,
            volume_dbm0: 10,
            duration_ticks: 160,
            clock_rate: 8_000,
            end: false,
        };
        egress.begin_dtmf(mid, 1_040_000_000).unwrap();
        let mid_pkts = egress.take_transport_batch().unwrap().packets;
        assert_eq!(mid_pkts.len(), 1);
        let mid_payload = DtmfEventPayload::decode_exact(mid_pkts[0].payload.clone()).unwrap();
        assert!(!mid_payload.end);
        assert_eq!(mid_payload.event, 5);
        assert!(mid_pkts[0].header.marker);
        assert_eq!(mid_pkts[0].header.sequence_number, seq0.wrapping_add(1));
        assert_eq!(mid_pkts[0].header.timestamp, initial_ts.wrapping_add(320));
        assert_eq!(
            egress.packetizer.rtp_header().sequence_number,
            seq0.wrapping_add(2)
        );

        // End DTMF emits E=1 packets at the same start_ts and advances shared sequence counter.
        let end = media_core::DtmfEventInfo {
            event: 5,
            volume_dbm0: 10,
            duration_ticks: 320,
            clock_rate: 8_000,
            end: true,
        };
        egress.begin_dtmf(end, 1_040_000_000).unwrap();
        let end_pkts = egress.take_transport_batch().unwrap().packets;
        assert!(end_pkts.len() >= 3);
        assert!(!end_pkts[0].header.marker);
        assert_eq!(end_pkts[0].header.sequence_number, seq0.wrapping_add(2));
        assert_eq!(end_pkts[0].header.timestamp, initial_ts.wrapping_add(320));
        assert!(
            DtmfEventPayload::decode_exact(end_pkts.last().unwrap().payload.clone())
                .unwrap()
                .end
        );

        let next_seq = seq0.wrapping_add(2 + end_pkts.len() as u16);
        assert_eq!(egress.packetizer.rtp_header().sequence_number, next_seq);

        // Next audio frame continues seamlessly in the exact same sequence space.
        egress.begin_frame(make_pcmu(1_060_000_000)).unwrap();
        let audio1 = egress.take_transport_batch().unwrap().packets;
        assert_eq!(audio1[0].header.sequence_number, next_seq);
        assert_eq!(audio1[0].header.timestamp, initial_ts.wrapping_add(480));
    }
}
