//! Shared sample indexing for recordings and HTTP/CMAF captures.
//! All byte coordinates refer to captured boxes. No encoded frame is serialized again.

use crate::index::BuiltinSession;
use yams_diagnostics::ResultExt;
mod inventory;

pub use inventory::{
    MovieInventory, Mp4BoxPosition, Mp4Description, Mp4DescriptionStatus, Mp4Stream, SampleSync,
};

use std::{collections::HashMap, ops::Range, sync::Arc};

use crate::codecs::preview_limit;
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, AudioPresentation},
    video::{VideoCodecCommon, VideoConfig},
};
use media_core::{
    MediaFrame as Encoded,
    sample::{SampleClock, SamplePayload, SampleSource, SourceSpan},
};
use tokio_util::bytes::Bytes;

use super::{
    IngestDraft, av1::Av1Index, extract_avcc_ps_subunits, split_length_prefixed_sub_units,
};
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind,
    InspectTarget, MediaFrame, PacketId, PacketRecord, SubUnit, SubUnitId, SubUnitKind, TrackId,
    TrackKind,
};

/// A captured configuration or sample. Presentation time includes the demuxer's
/// edit and any segmented client's timeline alignment. Source ticks are unchanged.
#[derive(Clone, Debug)]
pub struct Mp4Record {
    pub init: PacketId,
    pub source: SampleSource,
    /// Original container declaration, independent of parsed random access.
    pub sync: Option<SampleSync>,
    /// Edited timestamps before normalization or client clock alignment.
    pub edited_ns: Option<(i128, i128)>,
    /// Delivery evidence is optional and can arrive after the raw record.
    pub delivered: bool,
    pub status: Mp4DescriptionStatus,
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
    descriptions: imbl::HashMap<TrackId, Arc<[Mp4Description]>>,
    positions: imbl::HashMap<PacketId, Mp4BoxPosition>,
    pub(crate) issues: crate::SnapshotVec<crate::DiagnosticIssue>,
    // Only configurations are retained. The compressed samples already belong to ByteSource.
    configs: imbl::HashMap<FrameId, Arc<Encoded>>,
    pub(crate) presentation_spans: imbl::HashMap<Option<u64>, Range<u64>>,
    duration_ns: Option<u128>,
    declared_duration_ns: Option<u128>,
}

impl Mp4Records {
    pub(crate) fn has_samples(&self) -> bool {
        self.frames.len() > self.configs.len()
    }

    pub(crate) fn duration_ms(&self) -> Option<i64> {
        self.declared_duration_ns
            .or(self.duration_ns)
            .map(|ns| i64::try_from(ns / 1_000_000).unwrap_or(i64::MAX))
    }

    fn add_duration(&mut self, record: &Mp4Record, sample_rate: Option<u32>) {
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
    }

    fn insert(&mut self, id: FrameId, record: Mp4Record, sample_rate: Option<u32>) {
        self.add_duration(&record, sample_rate);
        self.frames.insert(id, record);
    }
}

pub trait Movie {
    fn mp4_presentation_count(&self) -> usize;
    fn mp4_box_type(&self, id: PacketId) -> Option<[u8; 4]>;
    fn mp4_sample_box(&self, frame: &MediaFrame) -> Option<(PacketId, &'static str)>;
    fn mp4_record(&self, id: FrameId) -> Option<&Mp4Record>;
    fn mp4_config(&self, id: FrameId) -> Option<&Encoded>;
    fn mp4_inspect_target(&self, frame: &MediaFrame) -> InspectTarget;
    fn mp4_nalu_length_size(&self, id: FrameId) -> Option<u8>;
}

impl Movie for AnalysisSession {
    fn mp4_presentation_count(&self) -> usize {
        self.builtin()
            .map_or(0, |s| s.container_configs.mp4.presentation_spans.len())
    }

    fn mp4_box_type(&self, id: PacketId) -> Option<[u8; 4]> {
        let p = self.packet(id)?;
        if p.inspect_target != crate::targets::ISOBMFF_BOX || p.byte_range.len() < 8 {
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
    fn mp4_sample_box(&self, frame: &MediaFrame) -> Option<(PacketId, &'static str)> {
        let record = self.mp4_record(frame.id)?;
        match record.source.payload {
            SamplePayload::Description(_) => Some((record.init, "moov")),
            SamplePayload::Data { .. } => Some((*frame.packet_ids.last()?, "mdat")),
            SamplePayload::InBand => None,
        }
    }

    fn mp4_record(&self, id: FrameId) -> Option<&Mp4Record> {
        self.builtin()?.container_configs.mp4.frames.get(&id)
    }

    fn mp4_config(&self, id: FrameId) -> Option<&Encoded> {
        let cfg = self.mp4_record(id)?.config?;
        self.builtin()?
            .container_configs
            .mp4
            .configs
            .get(&cfg)
            .map(AsRef::as_ref)
    }

    fn mp4_inspect_target(&self, frame: &MediaFrame) -> InspectTarget {
        if frame.byte_range.is_empty() {
            return InspectTarget::RawBytes;
        }
        if frame.kind != FrameKind::Config {
            return crate::targets::MP4_SAMPLE;
        }
        frame
            .sub_units
            .first()
            .and_then(|id| self.sub_unit(*id))
            .filter(|unit| unit.byte_range == frame.byte_range)
            .map_or(InspectTarget::RawBytes, |unit| unit.inspect_target)
    }

    fn mp4_nalu_length_size(&self, id: FrameId) -> Option<u8> {
        match self.mp4_config(id)? {
            Encoded::VideoConfig { config, .. } => config.nalu_length_size(),
            _ => None,
        }
    }
}

pub fn video_codec(c: VideoCodecCommon) -> CodecKind {
    match c {
        VideoCodecCommon::AVC => crate::codecs::AVC,
        VideoCodecCommon::HEVC => crate::codecs::HEVC,
        VideoCodecCommon::AV1 => crate::codecs::AV1,
        VideoCodecCommon::VP8 => crate::codecs::VP8,
        VideoCodecCommon::VP9 => crate::codecs::VP9,
        other => CodecKind::Unknown(other.get_codec_name().to_owned()),
    }
}

pub fn audio_codec(c: AudioCodecCommon) -> CodecKind {
    match c {
        AudioCodecCommon::AAC => crate::codecs::AAC,
        AudioCodecCommon::OPUS => crate::codecs::OPUS,
        AudioCodecCommon::AC3 => CodecKind::Unknown("AC-3".to_owned()),
        other => CodecKind::Unknown(other.get_codec_name().to_owned()),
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

    let file = Mp4File::scan(bytes.reader()).diagnose(crate::AnalyzerError::Container)?;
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
    inventory::index_file(&mut draft, bytes, file.boxes(), init, observer)?;
    if init.is_none() {
        let media = first_media
            .ok_or(Mp4AdapterError::MissingMoov)
            .diagnose(crate::AnalyzerError::Container)?;
        inventory::issue(&mut draft, media, None,
            "MP4_MISSING_INIT",
            "This fragment has no moov. Select both files together, use --init with the matching initialization segment, or open its HLS/DASH URL.".into(),
        );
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
        inspect_target: crate::targets::ISOBMFF_BOX,
    });
    id
}

/// A moov scopes track identifiers. A new initialization can legitimately
/// assign the same track ID to another codec, including in separate adaptations.
#[derive(Default)]
struct Mp4Indexer {
    tracks: HashMap<(PacketId, u32), Track>,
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
            video_codec(VideoCodecCommon::from(config.as_ref())),
            FrameKind::Config,
        ),
        Encoded::AudioConfig { config, .. } => (
            TrackKind::Audio,
            audio_codec(AudioCodecCommon::from(config.as_ref())),
            FrameKind::Config,
        ),
        Encoded::Video { frame_info, .. } => (
            TrackKind::Video,
            video_codec(frame_info.codec_id),
            if frame.is_video_key_frame() {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            },
        ),
        Encoded::Audio { frame_info, .. } => (
            TrackKind::Audio,
            audio_codec(frame_info.codec_id),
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

fn locate(
    draft: &IngestDraft,
    init: PacketId,
    source: SampleSource,
    packets: &mut Vec<PacketId>,
    frame: &Encoded,
) -> AnalyzerResult<Range<usize>> {
    let missing = || AnalyzerError::InvalidSampleSource {
        track_id: source.track_id,
        init: init.0,
    };
    let range = match source.payload {
        SamplePayload::Description(span) => {
            *packets = vec![init];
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
            // This config is derived from media samples (e.g. parameter NALs or an MP3 header).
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
    Ok(range)
}

/// Join the player's optional output to an existing physical sample. A
/// capture without a delivery callback still contains every bounded record.
#[derive(Default)]
pub struct Mp4Delivery {
    indexed: usize,
    keys: HashMap<(PacketId, PacketId, SampleSource), FrameId>,
    delivered: usize,
    realigned: bool,
}

impl Mp4Delivery {
    pub fn delivered(&self) -> usize {
        self.delivered
    }

    pub fn attach(
        &mut self,
        draft: &mut IngestDraft,
        located: LocatedFrame,
    ) -> AnalyzerResult<FrameId> {
        let LocatedFrame {
            init,
            source,
            discontinuity_sequence,
            mut packets,
            frame,
        } = located;
        let range = locate(draft, init, source, &mut packets, &frame)?;
        let missing = || AnalyzerError::InvalidSampleSource {
            track_id: source.track_id,
            init: init.0,
        };
        let mp4 = &mut draft.container_configs.mp4;
        for raw in draft.frames.range(self.indexed..) {
            let Some(record) = mp4.frames.get(&raw.id) else {
                continue;
            };
            let packet = *raw.packet_ids.last().ok_or_else(missing)?;
            self.keys
                .insert((record.init, packet, record.source), raw.id);
        }
        self.indexed = draft.frames.len();
        let packet = *packets.last().ok_or_else(missing)?;
        let &id = self.keys.get(&(init, packet, source)).ok_or_else(missing)?;
        let record = mp4.frames.get_mut(&id).ok_or_else(missing)?;
        let raw = &mut draft.frames[id.0 as usize];
        if raw.byte_range != range
            || raw.packet_ids != packets
            || record.discontinuity_sequence != discontinuity_sequence
        {
            return Err(missing());
        }
        if record.delivered {
            return Ok(id);
        }
        record.delivered = true;
        self.delivered += 1;
        let time = (
            frame.get_decode_timestamp_ns(),
            frame.get_presentation_timestamp_ns(),
        );
        if (record.dts_ns, record.pts_ns) != time {
            (record.dts_ns, record.pts_ns) = time;
            raw.dts_ms = (time.0 / 1_000_000) as i64;
            raw.pts_ms = (time.1 / 1_000_000) as i64;
            raw.cts_ms = ((i128::from(time.1) - i128::from(time.0)) / 1_000_000) as i64;
            self.realigned = true;
        }
        Ok(id)
    }

    pub fn finish_batch(&mut self, draft: &mut IngestDraft) {
        if !std::mem::take(&mut self.realigned) {
            return;
        }
        let mp4 = &mut draft.container_configs.mp4;
        mp4.duration_ns = None;
        mp4.presentation_spans.clear();
        let records = mp4.frames.clone();
        for (id, record) in &records {
            let track = draft.frames[id.0 as usize].track_id;
            mp4.add_duration(record, draft.tracks[track.0 as usize].sample_rate);
        }
    }
}

impl Mp4Indexer {
    fn push(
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
        let range = locate(draft, init, source, &mut packets, &frame)?;
        let raw = bytes.slice_bytes(range.clone())?;
        let (kind, codec, frame_kind) = classify(&frame);
        let index = draft.frames.len();
        let id = FrameId(index as u32);
        let state = self.tracks.get_mut(&(init, source.track_id)).ok_or(
            AnalyzerError::InvalidSampleSource {
                track_id: source.track_id,
                init: init.0,
            },
        )?;
        let track = &mut draft.tracks[state.id.0 as usize];
        if track.kind != kind {
            return Err(AnalyzerError::SampleCodecMismatch {
                track_id: source.track_id,
                init: init.0,
            });
        }
        if frame_kind == FrameKind::Config {
            state.config = Some((source.generation, id));
            state.av1 = Av1Index::default();
            track.decoder_config = (!raw.is_empty()).then(|| raw.clone());
        }
        let dts_ns = frame.get_decode_timestamp_ns();
        let pts_ns = frame.get_presentation_timestamp_ns();
        let mut record = Mp4Record {
            init,
            source,
            sync: None,
            edited_ns: None,
            delivered: false,
            status: Mp4DescriptionStatus::Supported,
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
                // An MPEG Audio OTI alone does not identify the layer. Only the
                // adapter's validated sample can refine the track's identity.
                // Keep the stsd label unchanged for unverified or damaged units.
                if !state.seen_audio
                    && matches!(config.as_ref(), AudioConfig::Mp3(_))
                    && draft.container_configs.mp4.descriptions[&state.id].len() == 1
                {
                    track.codec = codec.clone();
                    track.label = inventory::track_label(codec.short_name(), source.track_id, init);
                }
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
        if indexed.is_corrupted && indexed.kind == FrameKind::VideoKey {
            indexed.kind = FrameKind::VideoDelta;
        }
        if matches!(
            indexed.kind,
            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
        ) && let Some(info) = &mut track.container_info
        {
            let capabilities = &mut info.capabilities;
            if !capabilities.indexed || capabilities.reason.is_none() {
                // Only configurations actually used by media constrain preview.
                capabilities.reason = preview_limit(&indexed.codec, config);
            }
            capabilities.indexed = true;
            capabilities.playback_supported =
                capabilities.demux_supported && capabilities.reason.is_none();
        }
        if indexed.kind == FrameKind::VideoKey {
            state.gop = state.gop.saturating_add(1);
        }
        indexed.gop_index = state.gop;
        let label = if matches!(source.payload, SamplePayload::InBand) {
            "In-band configuration"
        } else {
            indexed.kind.short_badge()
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
        (&crate::codecs::AVC, FrameKind::Config) => {
            one(
                crate::units::AVC_DECODER_CONFIG,
                crate::targets::H264_AVCC_CONFIG,
                "avcC",
            );
            extract_avcc_ps_subunits(range.start, &raw, id, units, &mut frame.sub_units);
        }
        (&crate::codecs::HEVC, FrameKind::Config) => one(
            crate::units::HEVC_DECODER_CONFIG,
            crate::targets::HEVC_HVCC_CONFIG,
            "hvcC",
        ),
        (&crate::codecs::AV1, FrameKind::Config) => {
            one(
                crate::units::AV1_DECODER_CONFIG,
                crate::targets::AV1_CONFIG,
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
                        .is_err();
                }
            }
        }
        (&crate::codecs::VP8 | &crate::codecs::VP9, FrameKind::Config) => one(
            crate::units::VP_CODEC_CONFIG,
            crate::targets::VP_CODEC_CONFIG,
            "vpcC",
        ),
        (&crate::codecs::AAC, FrameKind::Config) => one(
            crate::units::AUDIO_SPECIFIC_CONFIG,
            crate::targets::AAC_AUDIO_SPECIFIC_CONFIG,
            "AudioSpecificConfig",
        ),
        (&crate::codecs::OPUS, FrameKind::Config) => one(
            crate::units::OPUS_SPECIFIC_BOX,
            crate::targets::OPUS_SPECIFIC_BOX,
            "dOps",
        ),
        (&crate::codecs::AVC | &crate::codecs::HEVC, _) => {
            if let Some(width) = video.and_then(VideoConfig::nalu_length_size) {
                split_length_prefixed_sub_units(
                    range.start,
                    &raw,
                    width,
                    frame.codec == crate::codecs::HEVC,
                    id,
                    units,
                    &mut frame.sub_units,
                    &mut frame.is_corrupted,
                );
            } else {
                frame.is_corrupted = true;
            }
        }
        (&crate::codecs::AV1, _) => {
            let parsed = av1.collect_payload(raw, range.start, id, units, &mut frame.sub_units);
            frame.is_corrupted = parsed.is_err();
            frame.kind = parsed.unwrap_or(FrameKind::VideoDelta);
        }
        (&crate::codecs::VP8 | &crate::codecs::VP9, _) => {
            use super::vp::{self, VpCodec};
            let codec = if frame.codec == crate::codecs::VP8 {
                VpCodec::Vp8
            } else {
                VpCodec::Vp9
            };
            let parsed = vp::index_sample(codec, raw, range.start, id, units, &mut frame.sub_units);
            frame.is_corrupted = parsed.is_err();
            frame.kind = if matches!(parsed, Ok(true)) {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            };
        }
        (&crate::codecs::OPUS, _) => one(
            crate::units::OPUS_PACKET,
            crate::targets::OPUS_PACKET,
            "Opus Packet",
        ),
        (&crate::codecs::AAC, _) => one(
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
    use crate::TrackCapabilityReason;

    #[test]
    fn preview_is_limited_to_analyzer_video_decoders() {
        for codec in [
            crate::codecs::AVC,
            crate::codecs::HEVC,
            crate::codecs::VP8,
            crate::codecs::VP9,
            crate::codecs::AV1,
        ] {
            assert_eq!(preview_limit(&codec, None), None);
        }
        let codec = analyzer_core::CodecKind::Unknown("custom".into());
        let reason = preview_limit(&codec, None).unwrap();
        assert_eq!(reason, TrackCapabilityReason::NoPreviewDecoder { codec });
        assert_eq!(
            serde_json::to_value(reason).unwrap()["kind"],
            "no_preview_decoder"
        );
    }

    #[test]
    fn av1_preview_uses_the_effective_profile_and_chroma() {
        use codec_av1::seq::{Av1BitDepth::*, Av1Profile::*};
        use codec_common::video::Av1VideoConfig;
        for (profile, depth, mono, supported) in [
            (Main, Bit8, false, true),
            (Main, Bit10, false, true),
            (Main, Bit8, true, false),
            (High, Bit10, false, false),
            (Professional, Bit12, false, false),
        ] {
            let mut av1 = Av1VideoConfig::default();
            av1.av1c.seq_profile = profile;
            av1.av1c.bit_depth = depth;
            av1.av1c.mono_chrome = mono;
            let config = Encoded::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(av1.into()),
                layer_id: None,
            };
            let reason = preview_limit(&crate::codecs::AV1, Some(&config));
            if supported {
                assert_eq!(reason, None);
            } else {
                assert!(matches!(
                    reason,
                    Some(TrackCapabilityReason::PreviewLimit(_))
                ));
            }
        }
    }

    #[test]
    fn vp9_preview_uses_the_effective_profile_and_chroma() {
        use codec_common::video::Vp9VideoConfig;
        use codec_vp8::vpcc::{VpBitDepth::*, VpChromaSubsampling::*, VpProfile::*};
        for (profile, depth, chroma, supported) in [
            (Profile0, Bit8, Yuv420Vertical, true),
            (Profile1, Bit8, Yuv444, false),
            (Profile2, Bit10, Yuv420Colocated, true),
            (Profile2, Bit12, Yuv420Vertical, true),
            (Profile3, Bit10, Yuv422, false),
        ] {
            let mut vp9 = Vp9VideoConfig::default();
            vp9.vpcc.profile = profile;
            vp9.vpcc.bit_depth = depth;
            vp9.vpcc.chroma_subsampling = chroma;
            let config = Encoded::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vp9.into()),
                layer_id: None,
            };
            let reason = preview_limit(&crate::codecs::VP9, Some(&config));
            if supported {
                assert_eq!(reason, None)
            } else {
                assert_eq!(
                    serde_json::to_value(reason.unwrap()).unwrap()["kind"],
                    "unsupported_vp9_format"
                );
            }
        }
    }

    #[test]
    fn preview_checks_video_sequence_formats() {
        use std::num::NonZeroU32;

        use codec_common::video::{H264VideoConfig, HevcVideoConfig};
        use codec_h264::{nalu::NalUnit, sps::Sps};
        use codec_hevc::params::{HevcBitDepth, HevcChromaFormatIdc, HevcSps};
        use wire_codec::WireDecode;

        let limit = |config: VideoConfig| {
            preview_limit(
                &video_codec(VideoCodecCommon::from(&config)),
                Some(&Encoded::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(config),
                    layer_id: None,
                }),
            )
        };
        let avc = |bytes: &'static [u8]| {
            let nalu = NalUnit::decode_exact(Bytes::from_static(bytes)).unwrap();
            limit(
                H264VideoConfig {
                    sps: Some(Sps::try_from(&nalu).unwrap()),
                    pps: None,
                    sps_ext: None,
                    avc_decoder_configuration_record: None,
                }
                .into(),
            )
        };
        // x264, 64x64 at 5 fps, 8-bit High and High 4:4:4 Predictive.
        assert_eq!(
            avc(&[
                0x67, 0x64, 0, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0, 0, 3, 0, 4, 0, 0, 3, 0,
                0x28, 0x3c, 0x48, 0x96, 0x58,
            ]),
            None
        );
        assert_eq!(
            avc(&[
                0x67, 0xf4, 0, 0x0a, 0x91, 0x9b, 0x28, 0x84, 0xd8, 8, 0x80, 0, 0, 3, 0, 0x80, 0, 0,
                5, 7, 0x89, 0x12, 0xcb,
            ]),
            Some(crate::codecs::avc_format())
        );
        // libx264 -crf 0 -pix_fmt yuv420p, 64x64 at 5 fps.
        assert_eq!(
            avc(&[
                0x67, 0xf4, 0, 0x0a, 0xae, 0xb2, 8, 0x4d, 0x80, 0x88, 0, 0, 3, 0, 8, 0, 0, 3, 0,
                0x50, 0x78, 0x91, 0x32, 0x40,
            ]),
            Some(crate::codecs::avc_profile(244))
        );

        let hevc = |sps| {
            limit(
                HevcVideoConfig {
                    sps: Some(sps),
                    ..Default::default()
                }
                .into(),
            )
        };
        let dim = NonZeroU32::new(64).unwrap();
        let mut sps = HevcSps::minimal_main(dim, dim, Default::default());
        for depth in [HevcBitDepth::BIT8, HevcBitDepth::BIT10, HevcBitDepth::BIT12] {
            sps.bit_depth_luma = depth;
            sps.bit_depth_chroma = depth;
            assert_eq!(hevc(sps), None);
        }
        sps.bit_depth_luma = HevcBitDepth::BIT8;
        assert_eq!(hevc(sps), Some(crate::codecs::hevc_format()));
        sps.bit_depth_chroma = HevcBitDepth::BIT8;
        sps.chroma_format_idc = HevcChromaFormatIdc::Chroma444;
        assert_eq!(hevc(sps), Some(crate::codecs::hevc_format()));
    }

    #[test]
    fn preview_checks_the_signalled_aac_profile_and_opus_mapping() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use codec_opus::head::OpusHead;

        let limit = |codec, config: AudioConfig| {
            preview_limit(
                &codec,
                Some(&Encoded::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: config.audio_format().unwrap(),
                    config: Box::new(config),
                }),
            )
        };
        let aac = |bytes: &[u8]| {
            limit(
                crate::codecs::AAC,
                AudioSpecificConfig::parse(bytes).unwrap().into(),
            )
        };
        assert_eq!(aac(&[0x11, 0x90]), None);
        assert_eq!(aac(&[0x11, 0x90, 0x56, 0xe5, 0]), None);
        assert_eq!(
            aac(&[0x11, 0xb0, 0x56, 0xe5, 0]),
            Some(crate::codecs::aac_channels(6))
        );
        assert_eq!(aac(&[0x11, 0x94]), Some(crate::codecs::aac_frame_length()));
        // The nested AAC-LC core alone does not make explicit HE-AAC playable.
        assert_eq!(
            aac(&[0x2b, 0x11, 0x88, 0]),
            Some(crate::codecs::aac_profile())
        );
        assert_eq!(
            limit(crate::codecs::OPUS, OpusHead::stereo_48k(0).into()),
            None
        );
        let surround = OpusHead::with_channels_and_sample_rate(6, 48_000, 0).unwrap();
        assert_eq!(
            limit(crate::codecs::OPUS, surround.into()),
            Some(crate::codecs::opus_mapping(1))
        );
    }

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
