//! Shared sample indexing for recordings and HTTP/CMAF captures.
//! All byte coordinates refer to captured boxes. No encoded frame is serialized again.

use std::{collections::HashMap, ops::Range, sync::Arc};

use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, AudioPresentation},
    video::{VideoCodecCommon, VideoConfig},
};
use media_core::{
    MediaFrame as Encoded,
    sample::{SampleClock, SamplePayload, SampleSource, SourceSpan},
};
use tokio_util::bytes::Bytes;
use yams_diagnostics::{Diagnostic, DiagnosticReport};

use super::{
    IngestDraft, av1::Av1Index, extract_avcc_ps_subunits, split_length_prefixed_sub_units,
};
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind,
    InspectTarget, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnit, SubUnitId, SubUnitKind,
    TrackCapabilities, TrackCapabilityReason, TrackContainerInfo, TrackFlags, TrackId, TrackKind,
};

/// A captured configuration or sample. Presentation time includes the demuxer's
/// edit and any segmented client's timeline alignment. Source ticks are unchanged.
#[derive(Clone, Debug)]
pub struct Mp4Record {
    pub init: PacketId,
    pub source: SampleSource,
    /// HLS clock shared by all renditions in the same discontinuity sequence.
    pub discontinuity_sequence: Option<u64>,
    pub dts_ns: u64,
    pub pts_ns: u64,
    pub config: Option<FrameId>,
    pub audible_samples: Option<Range<usize>>,
    pub presentation: Option<AudioPresentation>,
}

impl Mp4Record {
    pub fn clock(&self) -> Option<SampleClock> {
        match self.source.payload {
            SamplePayload::Data { clock, .. } => Some(clock),
            _ => None,
        }
    }

    /// Presentation extent of captured media, without priming or encoder
    /// padding. A configuration record has no duration on the media clock.
    fn presentation_span(&self, rate: Option<u32>) -> Option<Range<u64>> {
        let clock = self.clock()?;
        let (start, end) = match (&self.audible_samples, rate) {
            (Some(r), Some(rate)) if rate > 0 && r.end != usize::MAX => {
                if r.is_empty() {
                    return None;
                }
                let ns = |n: usize| {
                    u64::try_from(n as u128 * 1_000_000_000 / u128::from(rate)).unwrap_or(u64::MAX)
                };
                (ns(r.start), ns(r.end))
            }
            _ => (
                0,
                u64::from(clock.duration) * 1_000_000_000 / u64::from(clock.timescale.get()),
            ),
        };
        Some(self.pts_ns.saturating_add(start)..self.pts_ns.saturating_add(end))
    }

    pub(crate) fn sample_offset(&self, rate: u32) -> Option<u64> {
        let clock = self.clock()?;
        u64::try_from(to_pcm(clock, rate, clock.dts.into())).ok()
    }

    pub fn duration_us(&self) -> Option<u64> {
        let clock = self.clock()?;
        (clock.duration > 0)
            .then(|| (u64::from(clock.duration) * 1_000_000).div_ceil(clock.timescale.get().into()))
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Mp4Records {
    pub(crate) frames: imbl::HashMap<FrameId, Mp4Record>,
    // Only configurations are retained. The compressed samples already belong to ByteSource.
    configs: imbl::HashMap<FrameId, Arc<Encoded>>,
    presentation_spans: imbl::HashMap<Option<u64>, Range<u64>>,
    duration_ns: Option<u128>,
    box_only: Option<(PacketId, &'static str, String)>,
}

impl Mp4Records {
    pub(crate) fn has_samples(&self) -> bool {
        self.frames.len() > self.configs.len()
    }

    pub(crate) fn duration_ms(&self) -> Option<i64> {
        self.duration_ns
            .map(|ns| i64::try_from(ns / 1_000_000).unwrap_or(i64::MAX))
    }

    pub(crate) fn report_box_only(
        &self,
        track_count: usize,
        issues: &mut Vec<crate::DiagnosticIssue>,
    ) {
        if let Some((packet, code, detail)) = &self.box_only {
            let title = if *code == "MP4_UNSUPPORTED_TRACKS" && track_count > 0 {
                "No playable MP4 tracks indexed"
            } else {
                "Only ISO BMFF boxes are available"
            };
            issues.push(crate::DiagnosticIssue {
                id: crate::DiagnosticId(issues.len() as u32),
                code: (*code).to_owned(),
                severity: crate::DiagnosticSeverity::Warning,
                title: title.into(),
                detail: detail.clone(),
                packet_id: Some(*packet),
                frame_id: None,
                timestamp_ms: None,
            });
        }
    }

    fn insert(&mut self, id: FrameId, record: Mp4Record, sample_rate: Option<u32>) {
        if let Some(span) = record.presentation_span(sample_rate) {
            // Only an explicit discontinuity starts another clock. A second
            // moov can describe concurrent audio or a rendition switch.
            // Extend either end so late audio and reordered pictures count
            // once, even when an earlier sequence finishes after a later one.
            let extent = self
                .presentation_spans
                .entry(record.discontinuity_sequence)
                .or_insert(span.start..span.start);
            *self.duration_ns.get_or_insert(0) +=
                u128::from(extent.start.saturating_sub(span.start))
                    + u128::from(span.end.saturating_sub(extent.end));
            extent.start = extent.start.min(span.start);
            extent.end = extent.end.max(span.end);
        }
        self.frames.insert(id, record);
    }
}

impl AnalysisSession {
    pub fn mp4_presentation_count(&self) -> usize {
        self.container_configs.mp4.presentation_spans.len()
    }

    pub fn mp4_box_type(&self, id: PacketId) -> Option<[u8; 4]> {
        let p = self.packet(id)?;
        if p.inspect_target != InspectTarget::IsobmffBox || p.byte_range.len() < 8 {
            return None;
        }
        let offset = p.byte_range.start + 4;
        self.source
            .slice_bytes(offset..offset + 4)
            .ok()?
            .as_ref()
            .try_into()
            .ok()
    }

    /// Only a stored description or sample owns a media span. An in-band
    /// configuration can be assembled from several different NAL units.
    pub fn mp4_sample_box(&self, frame: &MediaFrame) -> Option<(PacketId, &'static str)> {
        let record = self.mp4_record(frame.id)?;
        match record.source.payload {
            SamplePayload::Description(_) => Some((record.init, "moov")),
            SamplePayload::Data { .. } => Some((*frame.packet_ids.last()?, "mdat")),
            SamplePayload::InBand => None,
        }
    }

    pub fn mp4_record(&self, id: FrameId) -> Option<&Mp4Record> {
        self.container_configs.mp4.frames.get(&id)
    }

    pub fn mp4_config(&self, id: FrameId) -> Option<&Encoded> {
        let cfg = self.mp4_record(id)?.config?;
        self.container_configs
            .mp4
            .configs
            .get(&cfg)
            .map(AsRef::as_ref)
    }

    pub(crate) fn mp4_inspect_target(&self, frame: &MediaFrame) -> InspectTarget {
        if frame.byte_range.is_empty() {
            return InspectTarget::RawBytes;
        }
        if frame.kind != FrameKind::Config {
            return InspectTarget::Mp4Sample;
        }
        frame
            .sub_units
            .first()
            .and_then(|id| self.sub_unit(*id))
            .filter(|unit| unit.byte_range == frame.byte_range)
            .map_or(InspectTarget::RawBytes, |unit| unit.inspect_target)
    }

    pub(super) fn mp4_nalu_length_size(&self, id: FrameId) -> Option<u8> {
        match self.mp4_config(id)? {
            Encoded::VideoConfig { config, .. } => config.nalu_length_size(),
            _ => None,
        }
    }
}

impl From<VideoCodecCommon> for CodecKind {
    fn from(c: VideoCodecCommon) -> Self {
        match c {
            VideoCodecCommon::AVC => Self::H264,
            VideoCodecCommon::HEVC => Self::Hevc,
            VideoCodecCommon::AV1 => Self::Av1,
            VideoCodecCommon::VP8 => Self::Vp8,
            VideoCodecCommon::VP9 => Self::Vp9,
            other => Self::Unknown(other.get_codec_name().to_owned()),
        }
    }
}

impl From<AudioCodecCommon> for CodecKind {
    fn from(c: AudioCodecCommon) -> Self {
        match c {
            AudioCodecCommon::AAC => Self::Aac,
            AudioCodecCommon::OPUS => Self::Opus,
            other => Self::Unknown(other.get_codec_name().to_owned()),
        }
    }
}

/// Files and live captures feed the same sample indexer. The adapter owns
/// sample tables, track selection, edits and implicit fragment data offsets.
pub(super) fn ingest_observed(
    bytes: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    use mp4_adapter::{demux::Mp4File, errors::Mp4AdapterError};
    use mp4_formats::fourcc::FourCC;

    let mut file = Mp4File::scan(bytes.reader())?;
    let mut draft = IngestDraft::default();
    let mut init = None;
    let mut first_media = None;
    for (index, loc) in file.boxes().iter().enumerate() {
        if index.is_multiple_of(128) {
            observer.checkpoint(crate::IndexPhase::Packets {
                processed: index,
                count: file.boxes().len(),
            })?;
        }
        let id = push_box(
            &mut draft,
            *loc.box_type.as_bytes(),
            loc.start as usize..loc.end as usize,
            0,
        );
        match loc.box_type {
            FourCC::MOOV => {
                init.get_or_insert(id);
            }
            FourCC::MOOF | FourCC::MDAT => {
                first_media.get_or_insert(id);
            }
            _ => {}
        }
    }
    let Some(init) = init else {
        let media = first_media.ok_or(Mp4AdapterError::MissingMoov)?;
        draft.container_configs.mp4.box_only = Some((media,"MP4_MISSING_INIT",
            "This fragment has no moov. Select both files together, use --init with the matching initialization segment, or open its HLS/DASH URL.".into()));
        return Ok(draft);
    };
    let inventories = file.inventory_tracks()?;
    let mut indexer = Mp4Indexer::default();
    for moov_inv in &inventories {
        indexer.register_inventory(&mut draft, PacketId(moov_inv.init_box as u32), moov_inv);
    }
    let mut demux = match file.demux(Default::default()) {
        Ok(demux) => demux,
        Err(
            e @ (Mp4AdapterError::NoSupportedTracks
            | Mp4AdapterError::UnsupportedCodec(_)
            | Mp4AdapterError::DecodeTrack(_)),
        ) => {
            indexer.finalize_capabilities(&mut draft, false);
            let report = DiagnosticReport::capture(&e)
                .with_fallback(e.diagnostic_or("mp4.no_supported_tracks"));
            draft.container_configs.mp4.box_only = Some((
                init,
                "MP4_UNSUPPORTED_TRACKS",
                format!(
                    "{} track(s) discovered in moov; no playback-supported track could be indexed. {report}",
                    draft.tracks.len()
                ),
            ));
            return Ok(draft);
        }
        Err(e) => return Err(e.into()),
    };
    let mut offset = 0;
    while let Some(sample) = demux.next_frame_with_source()? {
        let Some(source) = sample.source else {
            continue;
        };
        let packet = |i: usize| PacketId(i as u32);
        let packets = sample
            .fragment_box
            .into_iter()
            .chain(sample.media_box)
            .map(packet)
            .collect();
        let init_box = packet(sample.init_box);
        let id = indexer.push(
            &mut draft,
            bytes,
            LocatedFrame {
                init: init_box,
                source,
                discontinuity_sequence: None,
                packets,
                frame: sample.frame,
            },
        )?;
        if id.0.is_multiple_of(128) {
            if matches!(source.payload, SamplePayload::Data { .. }) {
                offset = offset.max(draft.frames[id.0 as usize].byte_range.end);
            }
            observer.checkpoint(crate::IndexPhase::Reading {
                offset,
                bytes: bytes.len(),
            })?;
        }
    }
    indexer.finalize_capabilities(&mut draft, true);
    // A flat movie can have edits outside its sample span. For fragments the
    // movie header may describe an entire presentation, and a demuxer's end
    // timestamp may include an initial composition delay. Use the same
    // captured sample extents as HTTP, including for an init + fragment pair.
    let info = demux.file_info();
    if !info.is_fragmented && info.duration_ns > 0 {
        draft.container_configs.mp4.duration_ns = Some(info.duration_ns.into());
    }
    Ok(draft)
}

pub fn push_box(
    draft: &mut IngestDraft,
    box_type: [u8; 4],
    byte_range: Range<usize>,
    arrival_us: i64,
) -> PacketId {
    let index = draft.packets.len();
    let id = PacketId(index as u32);
    let tag = String::from_utf8_lossy(&box_type);
    draft.packets.push(PacketRecord {
        id,
        index,
        arrival_us,
        protocol: "ISOBMFF".into(),
        seq: Some(id.0),
        summary: format!("ISO BMFF `{tag}` ({}B)", byte_range.len()),
        byte_range,
        frame_id: None,
        extra_frame_ids: Vec::new(),
        inspect_target: InspectTarget::IsobmffBox,
    });
    id
}

/// A moov scopes track identifiers. A new initialization can legitimately
/// assign the same track ID to another codec, including in separate adaptations.
#[derive(Default)]
pub struct Mp4Indexer {
    tracks: HashMap<(PacketId, u32), Track>,
    accounting: HashMap<TrackId, TrackAccounting>,
}

struct Track {
    id: TrackId,
    config: Option<(u64, FrameId)>,
    gop: u32,
    av1: Av1Index,
    presentation: Option<AudioPresentation>,
    pre_skip: u16,
    seen_audio: bool,
}

impl Track {
    fn new(id: TrackId) -> Self {
        Self {
            id,
            config: None,
            gop: 0,
            av1: Av1Index::default(),
            presentation: None,
            pre_skip: 0,
            seen_audio: false,
        }
    }
}

#[derive(Default)]
struct TrackAccounting {
    indexed_configs: usize,
    indexed_samples: usize,
    is_fragmented: bool,
}

fn format_fourcc(bytes: [u8; 4]) -> String {
    mp4_formats::fourcc::FourCC::new(bytes).to_string()
}

fn local_subrange(outer: &Range<usize>, raw: Option<&Range<u64>>) -> Option<Range<usize>> {
    let range = raw?;
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    (outer.start <= start && start < end && end <= outer.end).then_some(start..end)
}

fn map_inventory_codec(codec: &mp4_adapter::inventory::Mp4TrackCodec) -> CodecKind {
    use mp4_adapter::inventory::Mp4TrackCodec;
    match codec {
        Mp4TrackCodec::H264 => CodecKind::H264,
        Mp4TrackCodec::Hevc => CodecKind::Hevc,
        Mp4TrackCodec::Av1 => CodecKind::Av1,
        Mp4TrackCodec::Vp8 => CodecKind::Vp8,
        Mp4TrackCodec::Vp9 => CodecKind::Vp9,
        Mp4TrackCodec::Aac => CodecKind::Aac,
        Mp4TrackCodec::Opus => CodecKind::Opus,
        Mp4TrackCodec::Mp3 => CodecKind::Unknown("MP3".to_owned()),
        Mp4TrackCodec::Ac3 => CodecKind::Unknown("AC-3".to_owned()),
        Mp4TrackCodec::Eac3 => CodecKind::Unknown("E-AC-3".to_owned()),
        Mp4TrackCodec::Encrypted { original_format } => {
            CodecKind::Unknown(format!("Encrypted ({original_format})"))
        }
        Mp4TrackCodec::Unknown(name) => CodecKind::Unknown(name.clone()),
    }
}

fn map_inventory_reason(
    reason: &mp4_adapter::inventory::Mp4TrackCapabilityReason,
) -> TrackCapabilityReason {
    use mp4_adapter::inventory::Mp4TrackCapabilityReason as R;
    match reason {
        R::Encrypted {
            sample_entry,
            original_format,
        } => TrackCapabilityReason::Encrypted {
            sample_entry: sample_entry.to_string(),
            original_format: original_format.map(|cc| cc.to_string()),
        },
        R::UnknownHandler { handler } => TrackCapabilityReason::UnknownHandler {
            handler: handler.to_string(),
        },
        R::EmptySampleDescription => TrackCapabilityReason::EmptySampleDescription,
        R::UnsupportedEsdsObjectType {
            object_type_indication,
        } => TrackCapabilityReason::UnsupportedEsdsObjectType {
            object_type_indication: *object_type_indication,
        },
        R::UnsupportedSampleEntry { fourcc } => TrackCapabilityReason::UnsupportedSampleEntry {
            fourcc: fourcc.to_string(),
        },
        R::HandlerSampleEntryMismatch {
            handler,
            sample_entry,
        } => TrackCapabilityReason::HandlerSampleEntryMismatch {
            handler: handler.to_string(),
            sample_entry: sample_entry.to_string(),
        },
        R::InvalidDecoderConfig { code } => {
            TrackCapabilityReason::InvalidDecoderConfig { code: code.clone() }
        }
        R::SkippedByPlaybackSelection => TrackCapabilityReason::SkippedByPlaybackSelection,
        R::EmptyTrack => TrackCapabilityReason::EmptyTrack,
        R::NoMediaFragmentsYet => TrackCapabilityReason::NoMediaFragmentsYet,
    }
}

fn span_in(packet: &PacketRecord, span: SourceSpan) -> AnalyzerResult<Range<usize>> {
    let error = || AnalyzerError::SampleRange {
        packet: packet.id.0,
        offset: span.offset,
        size: span.size,
        available: packet.byte_range.len(),
    };
    let start = usize::try_from(span.offset)
        .ok()
        .and_then(|n| packet.byte_range.start.checked_add(n))
        .ok_or_else(error)?;
    let end = start
        .checked_add(span.size as usize)
        .filter(|end| *end <= packet.byte_range.end)
        .ok_or_else(error)?;
    Ok(start..end)
}

fn classify(frame: &Encoded) -> (TrackKind, CodecKind, FrameKind) {
    match frame {
        Encoded::VideoConfig { config, .. } => (
            TrackKind::Video,
            VideoCodecCommon::from(config.as_ref()).into(),
            FrameKind::Config,
        ),
        Encoded::AudioConfig { config, .. } => (
            TrackKind::Audio,
            match **config {
                AudioConfig::AAC(_) => CodecKind::Aac,
                AudioConfig::Opus(_) => CodecKind::Opus,
            },
            FrameKind::Config,
        ),
        Encoded::Video { frame_info, .. } => (
            TrackKind::Video,
            frame_info.codec_id.into(),
            if frame.is_video_key_frame() {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            },
        ),
        Encoded::Audio { frame_info, .. } => (
            TrackKind::Audio,
            frame_info.codec_id.into(),
            FrameKind::Audio,
        ),
        Encoded::Metadata { .. } => unreachable!("derived metadata has no sample"),
    }
}

/// The config is associated with its original initialization packet even
/// when a later media box selects another description.
pub struct LocatedFrame {
    pub init: PacketId,
    pub source: SampleSource,
    pub discontinuity_sequence: Option<u64>,
    pub packets: Vec<PacketId>,
    pub frame: Encoded,
}

impl Mp4Indexer {
    /// Pre-register every declared `moov/trak` in file order before running playback demuxing.
    pub fn register_inventory(
        &mut self,
        draft: &mut IngestDraft,
        init_packet: PacketId,
        inventory: &mp4_adapter::inventory::Mp4MoovTrackInventory,
    ) {
        let init_range = draft
            .packets
            .get(init_packet.0 as usize)
            .map(|p| p.byte_range.clone());
        for inv in &inventory.tracks {
            let id = TrackId(draft.tracks.len() as u32);
            let kind = match inv.kind {
                mp4_adapter::inventory::Mp4TrackKind::Video => TrackKind::Video,
                mp4_adapter::inventory::Mp4TrackKind::Audio => TrackKind::Audio,
                mp4_adapter::inventory::Mp4TrackKind::Unknown => TrackKind::Unknown,
            };
            let codec = map_inventory_codec(&inv.codec);
            let label = if kind == TrackKind::Unknown {
                format!(
                    "Unknown track · Track {} · moov #{}",
                    inv.track_id, init_packet.0
                )
            } else {
                format!(
                    "{} · Track {} · moov #{}",
                    codec.short_name(),
                    inv.track_id,
                    init_packet.0
                )
            };
            let (trak_byte_range, stsd_byte_range) = match &init_range {
                Some(outer) => (
                    local_subrange(outer, inv.box_spans.trak_range.as_ref()),
                    local_subrange(outer, inv.box_spans.stsd_range.as_ref()),
                ),
                None => (None, None),
            };
            draft.tracks.push(MediaTrack {
                id,
                kind,
                codec,
                label,
                timescale: inv.timescale,
                decoder_config: None,
                width: inv.width,
                height: inv.height,
                sample_rate: inv.sample_rate,
                channels: inv.channels,
                source_track_id: Some(inv.track_id),
                init_packet: Some(init_packet),
                container_info: Some(TrackContainerInfo {
                    handler_fourcc: format_fourcc(inv.handler_fourcc),
                    handler_name: inv.handler_name.clone(),
                    sample_entry_fourcc: inv.sample_entry_fourcc.map(format_fourcc),
                    esds_object_type_indication: inv.esds_object_type_indication,
                    language: inv.language.clone(),
                    flags: Some(TrackFlags {
                        raw: inv.flags.raw,
                        enabled: inv.flags.enabled,
                        in_movie: inv.flags.in_movie,
                        in_preview: inv.flags.in_preview,
                    }),
                    alternate_group: Some(inv.alternate_group),
                    declared_duration_ticks: inv.duration_ticks,
                    declared_duration_ms: inv.duration_ms,
                    declared_sample_count: Some(inv.sample_count),
                    encrypted: inv.encrypted,
                    capabilities: TrackCapabilities {
                        discovered: inv.capabilities.discovered,
                        indexed: false,
                        syntax_inspectable: inv.capabilities.syntax_inspectable,
                        playback_supported: inv.capabilities.playback_supported,
                        reason: inv.capabilities.reason.as_ref().map(map_inventory_reason),
                    },
                    trak_byte_range,
                    stsd_byte_range,
                }),
            });
            self.accounting.insert(
                id,
                TrackAccounting {
                    indexed_configs: 0,
                    indexed_samples: 0,
                    is_fragmented: inventory.is_fragmented,
                },
            );
            // Keep duplicate track IDs visible in draft.tracks while binding demux to the first.
            self.tracks
                .entry((init_packet, inv.track_id))
                .or_insert_with(|| Track::new(id));
        }
    }

    /// Reconcile pre-registered track capabilities with the frames actually indexed by demuxing.
    pub fn finalize_capabilities(&self, draft: &mut IngestDraft, demux_succeeded: bool) {
        for (&track_id, state) in &self.accounting {
            let Some(track) = draft.tracks.get_mut(track_id.0 as usize) else {
                continue;
            };
            let Some(info) = track.container_info.as_mut() else {
                continue;
            };
            if state.indexed_samples > 0 {
                info.capabilities.indexed = true;
                info.capabilities.reason = None;
            } else {
                info.capabilities.indexed = false;
                if info.capabilities.playback_supported && info.capabilities.reason.is_none() {
                    info.capabilities.reason = Some(if state.indexed_configs > 0 {
                        if state.is_fragmented {
                            TrackCapabilityReason::NoMediaFragmentsYet
                        } else {
                            TrackCapabilityReason::EmptyTrack
                        }
                    } else if demux_succeeded {
                        TrackCapabilityReason::SkippedByPlaybackSelection
                    } else if state.is_fragmented {
                        TrackCapabilityReason::NoMediaFragmentsYet
                    } else if info.declared_sample_count == Some(0) {
                        TrackCapabilityReason::EmptyTrack
                    } else {
                        TrackCapabilityReason::SkippedByPlaybackSelection
                    });
                }
            }
        }
    }

    pub fn push(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        located: LocatedFrame,
    ) -> AnalyzerResult<FrameId> {
        let LocatedFrame {
            init,
            source,
            discontinuity_sequence,
            mut packets,
            frame,
        } = located;
        let missing = || AnalyzerError::InvalidSampleSource {
            track_id: source.track_id,
            init: init.0,
        };
        let range = match source.payload {
            SamplePayload::Description(span) => {
                packets = vec![init];
                span_in(
                    draft.packets.get(init.0 as usize).ok_or_else(missing)?,
                    span,
                )?
            }
            SamplePayload::Data { span, .. } => {
                let id = packets.last().ok_or_else(missing)?;
                span_in(draft.packets.get(id.0 as usize).ok_or_else(missing)?, span)?
            }
            SamplePayload::InBand => {
                // This config is derived from one or more parameter NALs in the samples.
                // Do not point Hex at bytes of a synthetic decoder record.
                let id = packets.last().ok_or_else(missing)?;
                let start = draft
                    .packets
                    .get(id.0 as usize)
                    .ok_or_else(missing)?
                    .byte_range
                    .start;
                start..start
            }
        };
        if frame.is_metadata()
            || frame.is_sequence_header() == matches!(source.payload, SamplePayload::Data { .. })
            || packets
                .iter()
                .any(|p| draft.packets.get(p.0 as usize).is_none())
        {
            return Err(missing());
        }
        let raw = bytes.slice_bytes(range.clone())?;
        let (kind, codec, frame_kind) = classify(&frame);
        let index = draft.frames.len();
        let id = FrameId(index as u32);
        let state = self
            .tracks
            .entry((init, source.track_id))
            .or_insert_with(|| {
                let id = TrackId(draft.tracks.len() as u32);
                draft.tracks.push(MediaTrack {
                    id,
                    kind,
                    codec: codec.clone(),
                    label: format!(
                        "{} · Track {} · moov #{}",
                        codec.short_name(),
                        source.track_id,
                        init.0
                    ),
                    timescale: 0,
                    decoder_config: None,
                    width: None,
                    height: None,
                    sample_rate: None,
                    channels: None,
                    source_track_id: Some(source.track_id),
                    init_packet: Some(init),
                    container_info: None,
                });
                Track::new(id)
            });
        let track = &mut draft.tracks[state.id.0 as usize];
        if track.codec != codec || track.kind != kind {
            return Err(AnalyzerError::SampleCodecMismatch {
                track_id: source.track_id,
                init: init.0,
            });
        }
        if frame_kind == FrameKind::Config {
            state.config = Some((source.generation, id));
            state.av1 = Av1Index::default();
            track.decoder_config = (!raw.is_empty()).then(|| raw.clone());
            self.accounting.entry(state.id).or_default().indexed_configs += 1;
        } else if matches!(
            frame_kind,
            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
        ) {
            self.accounting.entry(state.id).or_default().indexed_samples += 1;
            if let Some(info) = track.container_info.as_mut() {
                info.capabilities.indexed = true;
                info.capabilities.reason = None;
            }
        }
        if frame_kind == FrameKind::VideoKey {
            state.gop += 1;
        }
        let dts_ns = frame.get_decode_timestamp_ns();
        let pts_ns = frame.get_presentation_timestamp_ns();
        let mut record = Mp4Record {
            init,
            source,
            discontinuity_sequence,
            dts_ns,
            pts_ns,
            config: state
                .config
                .filter(|(g, _)| *g == source.generation)
                .map(|(_, id)| id),
            audible_samples: None,
            presentation: None,
        };
        if let Some(clock) = record.clock() {
            track.timescale = clock.timescale.get();
        }
        match &frame {
            Encoded::VideoConfig { config, .. } => {
                if let Some((width, height)) = config.dimensions() {
                    track.width = Some(width);
                    track.height = Some(height);
                }
            }
            Encoded::AudioConfig {
                audio_format,
                config,
                ..
            } => {
                track.sample_rate = Some(audio_format.sample_rate.as_hz());
                track.channels = Some(u16::from(audio_format.channels.count()));
                if let AudioConfig::Opus(opus) = config.as_ref() {
                    state.pre_skip = opus.pre_skip;
                }
            }
            Encoded::Audio { frame_info, .. } => {
                let clock = record.clock().expect("audio sample clock");
                let rate = frame_info.format.sample_rate.as_hz();
                track.sample_rate = Some(rate);
                track.channels = Some(u16::from(frame_info.format.channels.count()));
                if !state.seen_audio && clock.dts == 0 {
                    state.presentation = frame_info.presentation.or_else(|| {
                        (state.pre_skip != 0).then_some(AudioPresentation {
                            skip_samples: u64::from(state.pre_skip),
                            play_samples: None,
                        })
                    });
                }
                state.seen_audio = true;
                record.presentation = state.presentation;
                record.audible_samples = audible_samples(clock, rate, state.presentation);
            }
            _ => {}
        }
        if frame_kind == FrameKind::Config {
            draft
                .container_configs
                .mp4
                .configs
                .insert(id, Arc::new(frame));
        }
        let config = record
            .config
            .and_then(|id| draft.container_configs.mp4.configs.get(&id))
            .map(AsRef::as_ref);
        let mut indexed = MediaFrame {
            id,
            track_id: state.id,
            index,
            kind: frame_kind,
            codec,
            dts_ms: (dts_ns / 1_000_000) as i64,
            pts_ms: (pts_ns / 1_000_000) as i64,
            cts_ms: ((i128::from(pts_ns) - i128::from(dts_ns)) / 1_000_000) as i64,
            duration_ms: record.duration_us().map(|us| (us / 1000) as i64),
            byte_range: range.clone(),
            payload_range: range,
            gop_index: state.gop,
            sub_units: Vec::new(),
            packet_ids: packets,
            is_corrupted: false,
            is_error_propagated: false,
            summary: String::new(),
        };
        index_units(
            &mut indexed,
            &mut draft.sub_units,
            config,
            &mut state.av1,
            raw,
        );
        let label = if matches!(source.payload, SamplePayload::InBand) {
            "In-band configuration"
        } else {
            frame_kind.short_badge()
        };
        indexed.summary = format!(
            "{} {label} · Track {} · {}B",
            indexed.codec.short_name(),
            source.track_id,
            indexed.byte_range.len()
        );
        for packet in &indexed.packet_ids {
            let packet = &mut draft.packets[packet.0 as usize];
            if packet.frame_id.is_none() {
                packet.frame_id = Some(id);
            } else {
                packet.extra_frame_ids.push(id);
            }
        }
        draft
            .container_configs
            .mp4
            .insert(id, record, track.sample_rate);
        draft.frames.push(indexed);
        Ok(id)
    }
}

fn to_pcm(clock: SampleClock, rate: u32, ticks: u128) -> u128 {
    let scale = u128::from(clock.timescale.get());
    (ticks * u128::from(rate) + scale / 2) / scale
}

/// The decoder still consumes each full packet. Only playback and context
/// waveforms clip the PCM. Convert absolute boundaries, never sums of rounded durations.
fn audible_samples(
    clock: SampleClock,
    rate: u32,
    presentation: Option<AudioPresentation>,
) -> Option<Range<usize>> {
    let start = to_pcm(clock, rate, clock.dts.into());
    let end = if clock.duration > 0 {
        to_pcm(
            clock,
            rate,
            u128::from(clock.dts) + u128::from(clock.duration),
        )
    } else {
        u128::MAX
    };
    let skip = presentation.map_or(0, |p| u128::from(p.skip_samples));
    let stop = presentation
        .and_then(|p| p.play_samples)
        .map_or(u128::MAX, |n| skip + u128::from(n.get()));
    let first = skip.max(start);
    let last = stop.min(end);
    if first >= last {
        return Some(0..0);
    }
    Some(usize::try_from(first - start).ok()?..usize::try_from(last - start).unwrap_or(usize::MAX))
}

fn index_units(
    frame: &mut MediaFrame,
    units: &mut crate::SnapshotVec<SubUnit>,
    config: Option<&Encoded>,
    av1: &mut Av1Index,
    raw: Bytes,
) {
    if raw.is_empty() {
        return;
    }
    let range = frame.payload_range.clone();
    let id = frame.id;
    let mut one = |kind: SubUnitKind, target: InspectTarget, name: &str| {
        let unit = SubUnitId(units.len() as u32);
        units.push(SubUnit {
            id: unit,
            frame_id: id,
            kind,
            label: format!("{name} ({}B)", raw.len()),
            byte_range: range.clone(),
            inspect_target: target,
        });
        frame.sub_units.push(unit);
    };
    let video = match config {
        Some(Encoded::VideoConfig { config, .. }) => Some(config.as_ref()),
        _ => None,
    };
    match (&frame.codec, frame.kind) {
        (CodecKind::H264, FrameKind::Config) => {
            one(
                SubUnitKind::AvcDecoderConfig,
                InspectTarget::H264AvccConfig,
                "avcC",
            );
            extract_avcc_ps_subunits(range.start, &raw, id, units, &mut frame.sub_units);
        }
        (CodecKind::Hevc, FrameKind::Config) => one(
            SubUnitKind::HevcDecoderConfig,
            InspectTarget::HevcHvccConfig,
            "hvcC",
        ),
        (CodecKind::Av1, FrameKind::Config) => {
            one(
                SubUnitKind::Av1DecoderConfig,
                InspectTarget::Av1Config,
                "av1C",
            );
            if let Some(VideoConfig::Av1(config)) = video {
                let obus = &config.av1c.config_obus;
                if !obus.is_empty() && raw.ends_with(obus) {
                    frame.is_corrupted = av1
                        .collect_payload(
                            obus.clone(),
                            range.end - obus.len(),
                            id,
                            units,
                            &mut frame.sub_units,
                        )
                        .1;
                }
            }
        }
        (CodecKind::Vp8 | CodecKind::Vp9, FrameKind::Config) => one(
            SubUnitKind::VpCodecConfig,
            InspectTarget::VpCodecConfig,
            "vpcC",
        ),
        (CodecKind::Aac, FrameKind::Config) => one(
            SubUnitKind::AudioSpecificConfig,
            InspectTarget::AacAudioSpecificConfig,
            "AudioSpecificConfig",
        ),
        (CodecKind::Opus, FrameKind::Config) => one(
            SubUnitKind::OpusSpecificBox,
            InspectTarget::OpusSpecificBox,
            "dOps",
        ),
        (CodecKind::H264 | CodecKind::Hevc, _) => {
            if let Some(width) = video.and_then(VideoConfig::nalu_length_size) {
                split_length_prefixed_sub_units(
                    range.start,
                    &raw,
                    width,
                    frame.codec == CodecKind::Hevc,
                    id,
                    units,
                    &mut frame.sub_units,
                    &mut frame.is_corrupted,
                );
            } else {
                frame.is_corrupted = true;
            }
        }
        (CodecKind::Av1, _) => {
            frame.is_corrupted = av1
                .collect_payload(raw, range.start, id, units, &mut frame.sub_units)
                .1;
        }
        (CodecKind::Vp8, _) => one(SubUnitKind::Vp8Frame, InspectTarget::Vp8Frame, "VP8 Frame"),
        (CodecKind::Vp9, _) => one(
            SubUnitKind::Vp9Frame,
            InspectTarget::Vp9FrameHeader,
            "VP9 Sample",
        ),
        (CodecKind::Opus, _) => one(
            SubUnitKind::OpusPacket,
            InspectTarget::OpusPacket,
            "Opus Packet",
        ),
        (CodecKind::Aac, _) => one(
            SubUnitKind::RawPayload,
            InspectTarget::RawBytes,
            "AAC access unit",
        ),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audible_samples_clip_leading_priming_and_trailing_padding_in_source_ticks() {
        let edit = AudioPresentation {
            skip_samples: 1024,
            play_samples: 640_u64.try_into().ok(),
        };
        let clock = |dts| SampleClock {
            timescale: 96_000_u32.try_into().unwrap(),
            dts,
            duration: 2048,
            composition_offset: 0,
        };
        assert_eq!(audible_samples(clock(0), 48000, Some(edit)), Some(0..0));
        assert_eq!(
            audible_samples(clock(2048), 48000, Some(edit)),
            Some(0..640)
        );
        assert_eq!(audible_samples(clock(4096), 48000, Some(edit)), Some(0..0));
        assert_eq!(audible_samples(clock(2048), 48000, None), Some(0..1024));
    }
}
