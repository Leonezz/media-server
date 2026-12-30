//! Shared sample indexing for recordings and HTTP/CMAF captures.
//! All byte coordinates refer to captured boxes. No encoded frame is serialized again.

use crate::index::BuiltinSession;
use yams_diagnostics::ResultExt;
mod alpha;
mod av2;
pub(super) use av2::direct_auxiliary;
mod description;
mod duration;
mod edits;
mod enhanced;
mod inventory;

pub use alpha::{Mp4Av2Alpha, Mp4Av2EmbeddedAlpha, Mp4Av2Plane};
pub use description::{Mp4Description, Mp4DescriptionStatus};
pub use duration::{Mp4Duration, Mp4DurationLookup, Mp4DurationSource, Mp4Durations};
pub use edits::Mp4VideoProjection;
pub use inventory::{MovieInventory, Mp4BoxPosition, Mp4Stream, SampleSync};
pub use mp4_adapter::timeline::VideoSampleEdit as Mp4VideoEdit;

use std::{collections::HashMap, num::NonZeroU32, ops::Range, sync::Arc};

#[cfg(test)]
fn preview_limit(
    codec: &CodecKind,
    config: Option<&Encoded>,
) -> Option<crate::TrackCapabilityReason> {
    crate::codecs::preview_limit(video::Bindings::default(), codec, config)
}
use codec_common::{
    audio::{AudioCodecCommon, AudioPresentation},
    video::VideoCodecCommon,
};
use media_core::{
    MediaFrame as Encoded,
    sample::{SampleClock, SamplePayload, SampleSource, SourceSpan},
};
use mp4_adapter::{
    fragment::TrackSample,
    inventory::{SampleSapGroups, SampleVisualGroups},
};
use mp4_formats::fourcc::FourCC;
use tokio_util::bytes::Bytes;

use super::IngestDraft;
use crate::video;
use crate::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteSource, CodecKind, FrameId, FrameKind,
    InspectTarget, MediaFrame, PacketId, PacketRecord, SubUnit, SubUnitId, SubUnitKind, TrackId,
    TrackKind,
};

/// A captured configuration or sample. The unsigned timestamps are the decoder
/// transport clock, including normalization and any segmented client's alignment.
/// Movie::mp4_video_projection preserves the source ticks and reports presentation independently.
#[derive(Clone, Debug)]
pub struct Mp4Record {
    pub init: PacketId,
    pub source: SampleSource,
    /// Set at publication only for a fragment row beyond the evidence budget.
    pub(crate) duration_omitted: bool,
    /// Original container declaration, independent of parsed random access.
    pub sync: Option<SampleSync>,
    /// Edited timestamps before normalization or client clock alignment.
    pub edited_ns: Option<(i128, i128)>,
    /// Delivery evidence is optional and can arrive after the raw record.
    pub delivered: bool,
    /// At least one unusable sample or fragment preceded this sample on its track.
    pub gap_before: bool,
    /// The sample interpreter rejected the candidate. Any remaining sub-units
    /// describe the original input only, irrespective of delivery.
    pub(crate) inspection_only: bool,
    pub status: Mp4DescriptionStatus,
    /// HLS clock shared by all renditions in the same discontinuity sequence.
    pub discontinuity_sequence: Option<u64>,
    pub dts_ns: u64,
    pub pts_ns: u64,
    pub config: Option<FrameId>,
    /// Physical (X, M) of the AV2 layer described by this entry's direct
    /// visual properties in this sample (§3.2.3). None for non-AV2 records,
    /// declarations, unresolved mappings or a TU missing the direct layer.
    /// For a delayed display, consult the picture producer's record.
    pub av2_direct_layer: Option<(u8, u8)>,
    /// In the sample description's clock. Playback requests its own PCM rate.
    pub audible_samples: Option<Range<usize>>,
    pub presentation: Option<AudioPresentation>,
}

fn metadata(source: &super::ContainerConfigs, id: FrameId) -> Option<super::RecordMetadata> {
    let m = source.mp4.frames.get(&id)?;
    Some(super::RecordMetadata {
        binding: Some(crate::SampleBinding {
            configuration: m.config,
            generation: Some(m.source.generation),
            description: Some(m.source.description_index),
            discontinuity: m.discontinuity_sequence,
        }),
        description: Some(crate::SampleDescription {
            index: m.source.description_index,
            generation: m.source.generation,
            has_configuration: m.config.is_some(),
            supported: m.status == Mp4DescriptionStatus::Supported,
            inspection_only: m.inspection_only,
            in_band: matches!(m.source.payload, SamplePayload::InBand),
        }),
        sample: m.clock().is_some(),
        output: match source.mp4.aligned_video_edit(id, m) {
            Some(Mp4VideoEdit::Excluded | Mp4VideoEdit::Unsupported(_)) => {
                super::RecordOutput::ExcludeClock
            }
            _ if source.mp4.audio_edit_error(m).is_some() => super::RecordOutput::ExcludeClock,
            _ => super::RecordOutput::Unchanged,
        },
        decode_us: Some((m.dts_ns / 1000) as i64),
    })
}

impl Mp4Record {
    fn description_id(&self, track: TrackId) -> crate::DescriptionId {
        crate::DescriptionId {
            packet: self.init,
            track,
            entry: self.source.description_index,
        }
    }

    pub fn clock(&self) -> Option<SampleClock> {
        match self.source.payload {
            SamplePayload::Data { clock, .. } => Some(clock),
            _ => None,
        }
    }

    /// Presentation extent of captured media, without priming or encoder
    /// padding. A configuration record has no duration on the media clock.
    fn presentation_span(
        &self,
        pts_ns: i128,
        rate: Option<u32>,
        edit: Option<mp4_adapter::timeline::PresentationEdit>,
    ) -> Option<Range<u64>> {
        let clock = self.clock()?;
        if let (Some(r), Some(rate)) = (&self.audible_samples, rate.and_then(NonZeroU32::new)) {
            let offsets = mp4_adapter::timeline::audio_offsets_ns(clock, edit, rate, r.clone())?;
            let aligned = |offset: i128| u64::try_from(pts_ns.checked_add(offset)?.max(0)).ok();
            return Some(aligned(offsets.start)?..aligned(offsets.end)?);
        }
        let duration = mp4_adapter::timeline::ticks_to_ns(clock.duration.into(), clock.timescale);
        Some(u64::try_from(pts_ns.max(0)).ok()?..u64::try_from((pts_ns + duration).max(0)).ok()?)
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
    pub(crate) parameters: crate::index::parameters::mp4::Mp4Parameters,
    pub(crate) uninterpreted_parameter_samples: u64,
    pub(crate) frames: imbl::HashMap<FrameId, Mp4Record>,
    durations: Mp4Durations,
    descriptions: imbl::HashMap<TrackId, Arc<[Mp4Description]>>,
    av2_alpha: imbl::HashMap<TrackId, Mp4Av2Alpha>,
    // An in-band layer association belongs to its composition sample.
    // It can change without a sample description change.
    pub(crate) embedded_alpha: imbl::HashMap<FrameId, alpha::EmbeddedAssociation>,
    positions: imbl::HashMap<PacketId, Mp4BoxPosition>,
    // Only configurations are retained. The compressed samples already belong to ByteSource.
    configs: imbl::HashMap<FrameId, Arc<Encoded>>,
    // In-band activation and the stored declaration have distinct origins.
    av2_declarations: imbl::HashMap<FrameId, FrameId>,
    // Only the original sample records have a group assignment. Keep
    // selection independent of sample-description and decoder changes.
    visual_groups: imbl::OrdMap<(TrackId, FrameId), Arc<SampleVisualGroups>>,
    // Retain the bound sample position, not a second copy of each SAP run.
    sap_groups: imbl::OrdMap<(TrackId, FrameId), SampleSapGroups>,
    // ISO/IEC 14496-12 §§10.9.1, 10.10.1 apply to the complete track.
    visual_group_conflicts: imbl::HashMap<TrackId, FourCC>,
    // Track IDs are local to an initialization segment. Edits remain in
    // source ticks across changes of sample description and PCM clock.
    edits: imbl::HashMap<(PacketId, u32), mp4_adapter::timeline::PresentationEdit>,
    unsupported_audio_edits: imbl::HashMap<(PacketId, u32), mp4_adapter::timeline::MediaEditError>,
    video_edits: edits::VideoEdits,
    // Sparse, only for delivery callbacks carrying a client clock adjustment.
    clock_alignment: imbl::HashMap<FrameId, i128>,
    pub(crate) presentation_spans: imbl::HashMap<Option<u64>, Range<u64>>,
    pub(crate) duration_ns: Option<u128>,
    declared_duration_ns: Option<u128>,
    pub(crate) cenc_tracks: imbl::HashMap<(PacketId, u32), mp4_adapter::cenc::CencTrackInfo>,
    pub(crate) cenc_samples:
        imbl::HashMap<FrameId, mp4_formats::boxes::cenc::SampleEncryptionEntry>,
}

/// The original edit in media and movie ticks, before decoder normalization
/// or any alignment applied by a segmented client.
pub(crate) fn video_edit_plan(
    session: &AnalysisSession,
    id: FrameId,
) -> Option<&mp4_adapter::timeline::VideoEdit> {
    let mp4 = &session.builtin()?.container_configs.mp4;
    let record = mp4.frames.get(&id)?;
    record.clock()?;
    mp4.video_edits
        .get(&(record.init, record.source.track_id))?
        .plan
        .as_ref()
        .ok()
}

pub(crate) fn cenc_track(
    session: &AnalysisSession,
    init: PacketId,
    track_id: u32,
) -> Option<&mp4_adapter::cenc::CencTrackInfo> {
    session
        .builtin()?
        .container_configs
        .mp4
        .cenc_tracks
        .get(&(init, track_id))
}

pub(crate) fn cenc_sample(
    session: &AnalysisSession,
    id: FrameId,
) -> Option<&mp4_formats::boxes::cenc::SampleEncryptionEntry> {
    session
        .builtin()?
        .container_configs
        .mp4
        .cenc_samples
        .get(&id)
}

impl Mp4Records {
    fn note_uninterpreted_parameter_samples(&mut self, count: u64) {
        self.uninterpreted_parameter_samples =
            self.uninterpreted_parameter_samples.saturating_add(count);
    }

    pub(crate) fn configuration_base(
        &self,
        configuration: &crate::presentation::Configuration,
    ) -> Option<Range<usize>> {
        if !self.parameters.resets_description(configuration.record) {
            return None;
        }
        let slot = configuration.description?.checked_sub(1)?;
        self.descriptions
            .get(&configuration.track)?
            .get(slot as usize)?
            .record
            .clone()
    }

    // Use the configuration bound to this sample, including when replaying
    // a realigned capture. The current track may have changed descriptions.
    fn audio_clock(&self, sample: &Mp4Record) -> Option<(AudioCodecCommon, u32)> {
        let Encoded::AudioConfig {
            audio_format,
            config,
            ..
        } = self.configs.get(&sample.config?)?.as_ref()
        else {
            return None;
        };
        Some((config.as_ref().into(), audio_format.sample_rate.as_hz()))
    }

    pub(crate) fn audible_samples_at(&self, id: FrameId, output_rate: u32) -> Option<Range<usize>> {
        let sample = self.frames.get(&id)?;
        let indexed = sample.audible_samples.as_ref()?;
        if self.audio_edit_error(sample).is_some() {
            return Some(0..0);
        }
        let Some((codec, rate)) = self.audio_clock(sample) else {
            return Some(indexed.clone());
        };
        if rate == output_rate || rate == 0 {
            return Some(indexed.clone());
        }
        if codec == AudioCodecCommon::EAC3 {
            // Local inspection keeps a short final group at its actual extent.
            let rate = NonZeroU32::new(rate)?;
            let scale = |n: usize| usize::try_from(scale_ticks(n as u128, rate, output_rate)).ok();
            return Some(scale(indexed.start)?..scale(indexed.end)?);
        }
        if let Some(edit) = self
            .edits
            .get(&(sample.init, sample.source.track_id))
            .and_then(|e| e.for_audio(codec))
        {
            return clip_samples(
                sample.clock()?,
                output_rate,
                edit.audio_interval(output_rate),
            );
        }
        audible_samples(
            sample.clock()?,
            output_rate,
            sample.presentation.map(|edit| (edit, rate)),
        )
    }

    pub(crate) fn has_samples(&self) -> bool {
        self.frames.len() > self.configs.len()
    }

    pub(crate) fn duration_ms(&self) -> Option<i64> {
        self.declared_duration_ns
            .or(self.duration_ns)
            .map(|ns| i64::try_from(ns / 1_000_000).unwrap_or(i64::MAX))
    }

    fn add_duration(&mut self, id: FrameId, record: &Mp4Record, sample_rate: Option<u32>) {
        if let Some(span) = self.presentation_span(id, record, sample_rate) {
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
        self.add_duration(id, &record, sample_rate);
        self.frames.insert(id, record);
    }
}

pub trait Movie {
    fn mp4_presentation_count(&self) -> usize;
    fn mp4_box_type(&self, id: PacketId) -> Option<[u8; 4]>;
    fn mp4_sample_box(&self, frame: &MediaFrame) -> Option<(PacketId, &'static str)>;
    fn mp4_record(&self, id: FrameId) -> Option<&Mp4Record>;
    /// Explicit edits and default CTTS projections retain the physical
    /// samples even when the corresponding picture is outside the movie.
    fn mp4_video_projection(&self, id: FrameId) -> Option<Mp4VideoProjection>;
    /// Physical decoder start and first audible instant in movie nanoseconds.
    /// A packet consisting entirely of priming or padding has no audible start.
    fn mp4_audio_start(&self, id: FrameId) -> Option<(FrameId, u64)>;
    /// The stored av2C/au2C record for this sample's active generation.
    fn mp4_av2_declaration(&self, id: FrameId) -> Option<FrameId>;
    /// Resolved group properties in this sample, including the source table and slot.
    fn mp4_visual_groups(&self, id: FrameId) -> Option<&Arc<SampleVisualGroups>>;
    /// SAP memberships use the source track and fragment namespaces.
    fn mp4_sap_groups(&self, id: FrameId) -> Option<&SampleSapGroups>;
    /// Even an ordinary single-layer copy may need track-wide SAP tables.
    fn mp4_has_sap_groups(&self, track: TrackId, first: FrameId, last: FrameId) -> bool;
    /// A static sample entry conflicts with a group anywhere on this track.
    fn mp4_visual_group_conflict(&self, track: TrackId) -> Option<FourCC>;
    /// First property that cannot be represented by a sample entry alone.
    fn mp4_required_visual_group(
        &self,
        track: TrackId,
        first: FrameId,
        last: FrameId,
    ) -> Option<(FrameId, FourCC)>;
    /// Fragment layout decisions in this immutable session, including failed
    /// rows. No index is exposed until a selected row has been observed.
    fn mp4_durations(&self) -> Option<&Mp4Durations>;
    /// Resolve a published record without inferring provenance from its packets.
    fn mp4_duration_source(&self, id: FrameId) -> Mp4DurationLookup;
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

    fn mp4_video_projection(&self, id: FrameId) -> Option<Mp4VideoProjection> {
        let mp4 = &self.builtin()?.container_configs.mp4;
        mp4.video_projection(id, mp4.frames.get(&id)?)
    }

    fn mp4_audio_start(&self, id: FrameId) -> Option<(FrameId, u64)> {
        let mp4 = &self.builtin()?.container_configs.mp4;
        let record = mp4.frames.get(&id)?;
        let track = self.frame(id)?.track_id;
        let rate = mp4
            .audio_clock(record)
            .map(|(_, rate)| rate)
            .or_else(|| self.track(track)?.sample_rate)?;
        let audible = record.audible_samples.as_ref()?;
        if audible.is_empty() {
            return None;
        }
        let start = mp4.presentation_span(id, record, Some(rate))?.start;
        let mut first = id;
        // An edit can consume whole packets before the one containing the
        // first audible sample. Keep that decoder history in a physical cut.
        if let Some(edit) = record.presentation
            && edit.skip_samples > 0
            && record.sample_offset(rate)? <= edit.skip_samples
        {
            let ids = self.track_frames(track);
            let end = ids.partition_point(|&other| other < id);
            for &other in ids.range(..end).rev() {
                let Some(previous) = mp4.frames.get(&other) else {
                    break;
                };
                if mp4.frames[&first].gap_before
                    || previous.init != record.init
                    || previous.config != record.config
                    || previous.discontinuity_sequence != record.discontinuity_sequence
                    || previous
                        .audible_samples
                        .as_ref()
                        .is_none_or(|r| !r.is_empty())
                {
                    break;
                }
                first = other;
            }
        }
        Some((first, start))
    }

    fn mp4_av2_declaration(&self, id: FrameId) -> Option<FrameId> {
        let config = self.mp4_record(id)?.config?;
        let mp4 = &self.builtin()?.container_configs.mp4;
        mp4.av2_declarations.get(&config).copied().or_else(|| {
            self.frame(config)
                .filter(|f| f.codec == crate::codecs::AV2)
                .map(|f| f.id)
        })
    }

    fn mp4_visual_groups(&self, id: FrameId) -> Option<&Arc<SampleVisualGroups>> {
        let track = self.frame(id)?.track_id;
        self.builtin()?
            .container_configs
            .mp4
            .visual_groups
            .get(&(track, id))
    }

    fn mp4_sap_groups(&self, id: FrameId) -> Option<&SampleSapGroups> {
        let track = self.frame(id)?.track_id;
        self.builtin()?
            .container_configs
            .mp4
            .sap_groups
            .get(&(track, id))
    }
    fn mp4_has_sap_groups(&self, track: TrackId, first: FrameId, last: FrameId) -> bool {
        first <= last
            && self.builtin().is_some_and(|b| {
                b.container_configs
                    .mp4
                    .sap_groups
                    .range((track, first)..=(track, last))
                    .next()
                    .is_some()
            })
    }
    fn mp4_visual_group_conflict(&self, track: TrackId) -> Option<FourCC> {
        self.builtin()?
            .container_configs
            .mp4
            .visual_group_conflicts
            .get(&track)
            .copied()
    }

    fn mp4_required_visual_group(
        &self,
        track: TrackId,
        first: FrameId,
        last: FrameId,
    ) -> Option<(FrameId, FourCC)> {
        if first > last {
            return None;
        }
        let mp4 = &self.builtin()?.container_configs.mp4;
        if let Some(&kind) = mp4.visual_group_conflicts.get(&track) {
            let frames = self.track_frames(track);
            let start = frames.partition_point(|id| *id < first);
            let id = frames
                .range(start..)
                .copied()
                .take_while(|&id| id <= last)
                .find(|id| mp4.frames.get(id).and_then(Mp4Record::clock).is_some())?;
            return Some((id, kind));
        }
        mp4.visual_groups
            .range((track, first)..=(track, last))
            .next()
            .map(|(&(_, id), groups)| (id, groups.first_kind()))
    }

    fn mp4_durations(&self) -> Option<&Mp4Durations> {
        let durations = &self.builtin()?.container_configs.mp4.durations;
        (!durations.is_empty()).then_some(durations)
    }

    fn mp4_duration_source(&self, id: FrameId) -> Mp4DurationLookup {
        self.builtin().map_or(Mp4DurationLookup::Unavailable, |s| {
            s.container_configs.mp4.duration_source(id)
        })
    }

    fn mp4_config(&self, id: FrameId) -> Option<&Encoded> {
        let cfg = self.mp4_record(id)?.config?;
        self.builtin()?
            .container_configs
            .mp4
            .configs
            .get(&cfg)
            .map(Arc::as_ref)
    }

    fn mp4_inspect_target(&self, frame: &MediaFrame) -> InspectTarget {
        if frame.byte_range.is_empty() {
            return InspectTarget::RawBytes;
        }
        if frame.kind != FrameKind::Config {
            return crate::targets::MP4_SAMPLE;
        }
        if frame.codec == crate::codecs::AV2 {
            return crate::targets::MP4_AV2_CONFIG;
        }
        frame
            .sub_units
            .first()
            .and_then(|id| self.sub_unit(*id))
            .filter(|unit| unit.byte_range == frame.byte_range)
            .map_or(InspectTarget::RawBytes, |unit| unit.inspect_target)
    }

    fn mp4_nalu_length_size(&self, id: FrameId) -> Option<u8> {
        let key = self
            .mp4_record(id)?
            .description_id(self.frame(id)?.track_id);
        self.framing()?.description_width(key)
    }
}

#[cfg(test)]
fn video_codec(c: VideoCodecCommon) -> CodecKind {
    video::Bindings::default().identify(c)
}

fn audio_codec(c: AudioCodecCommon) -> CodecKind {
    crate::audio::identify(c)
}

/// Files and live captures feed the same sample indexer. The adapter owns
/// sample tables, track selection, edits and implicit fragment data offsets.
pub(super) fn ingest_observed(
    bytes: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    ingest_at(bytes, observer, crate::InputOptions::default())
}

pub(crate) fn ingest_at(
    bytes: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
    options: crate::InputOptions,
) -> AnalyzerResult<IngestDraft> {
    use mp4_adapter::{demux::Mp4File, errors::Mp4AdapterError};
    use mp4_formats::fourcc::FourCC;

    let file = Mp4File::scan(bytes.reader()).diagnose(crate::AnalyzerError::Container)?;
    let mut draft = IngestDraft::default();
    draft.container_configs.video_assembly.begin_av2(options);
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
    alpha::pair_samples(&mut draft, bytes.len(), observer)?;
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
    /// Whole-track counts are conclusive only for a nonempty stsd with
    /// no other possible codec, even if an essential group blocks layout.
    avc_hevc_only: bool,
    config: Option<(u64, FrameId)>,
    gop: u32,
    video: video::Track,
    av2: Option<Box<av2::State>>,
    non_av2_samples: u64,
    pending_gap: bool,
    presentation: Option<AudioPresentation>,
    seen_audio: bool,
}

impl Track {
    // A gap breaks the active decoder generation, including file-only
    // configurations that the transport sample interpreter never owns.
    // Keep seen_audio: an interruption cannot reapply track priming.
    fn invalidate(&mut self) {
        self.config = None;
        self.av2 = None;
        self.presentation = None;
        self.video.invalidate();
    }

    fn break_timeline(&mut self) {
        self.pending_gap = true;
        self.invalidate();
    }

    fn new(id: TrackId, avc_hevc_only: bool) -> Self {
        Self {
            id,
            avc_hevc_only,
            config: None,
            gop: 0,
            video: video::Track::default(),
            av2: None,
            non_av2_samples: 0,
            pending_gap: false,
            presentation: None,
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

fn classify(frame: &Encoded, video: video::Bindings) -> (TrackKind, CodecKind, FrameKind) {
    match frame {
        Encoded::VideoConfig { config, .. } => (
            TrackKind::Video,
            video.identify(VideoCodecCommon::from(config.as_ref())),
            FrameKind::Config,
        ),
        Encoded::AudioConfig { config, .. } => (
            TrackKind::Audio,
            audio_codec(AudioCodecCommon::from(config.as_ref())),
            FrameKind::Config,
        ),
        Encoded::Video { frame_info, .. } => (
            TrackKind::Video,
            video.identify(frame_info.codec_id),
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
            if record.inspection_only {
                continue;
            }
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
            if record.pts_ns != time.1 && record.clock().is_some() {
                mp4.clock_alignment
                    .insert(id, i128::from(time.1) - i128::from(record.pts_ns));
            }
            (record.dts_ns, record.pts_ns) = time;
            raw.dts_ms = (time.0 / 1_000_000) as i64;
            raw.pts_ms = (time.1 / 1_000_000) as i64;
            raw.cts_ms = ((i128::from(time.1) - i128::from(time.0)) / 1_000_000) as i64;
            let _ = mp4.project_timing(&mp4.frames[&id], raw);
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
            let rate = mp4.audio_clock(record).map(|(_, rate)| rate).or_else(|| {
                let track = draft.frames[id.0 as usize].track_id;
                draft.tracks[track.0 as usize].sample_rate
            });
            mp4.add_duration(*id, record, rate);
        }
    }
}

impl Mp4Indexer {
    fn push(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &ByteSource,
        located: LocatedFrame,
        sample: Option<&TrackSample>,
        parameters: Option<mp4_adapter::demux::SampleParameters>,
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
        let (kind, codec, frame_kind) = classify(&frame, draft.container_configs.video);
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
            state.video = video::Track::default();
            track.decoder_config = (!raw.is_empty()).then(|| raw.clone());
        }
        let dts_ns = frame.get_decode_timestamp_ns();
        let pts_ns = frame.get_presentation_timestamp_ns();
        let mut record = Mp4Record {
            init,
            source,
            duration_omitted: false,
            sync: sample.map(SampleSync::from),
            // Bind the original signed clock before publishing the frame and
            // accounting for its audible or visible presentation interval.
            edited_ns: sample.map(|s| (s.sample.dts_ns, s.sample.pts_ns)),
            delivered: false,
            gap_before: false,
            inspection_only: false,
            status: Mp4DescriptionStatus::Supported,
            discontinuity_sequence,
            dts_ns,
            pts_ns,
            config: state
                .config
                .filter(|(g, _)| *g == source.generation)
                .map(|(_, id)| id),
            av2_direct_layer: None,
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
                // Only an in-band configuration confirmed by the adapter can
                // refine the identity of a single declared description.
                if !state.seen_audio
                    && matches!(source.payload, SamplePayload::InBand)
                    && draft.container_configs.mp4.descriptions[&state.id].len() == 1
                {
                    track.codec = codec.clone();
                    track.label = inventory::track_label(codec.short_name(), source.track_id, init);
                }
                if !state.seen_audio {
                    state.presentation = mp4_adapter::track::audio_config_presentation(config);
                }
            }
            Encoded::Audio { frame_info, .. } => {
                let clock = record.clock().expect("audio sample clock");
                let rate = frame_info.format.sample_rate.as_hz();
                track.sample_rate = Some(rate);
                track.channels = Some(u16::from(frame_info.format.channels.count()));
                let key = (init, source.track_id);
                let edits = &mut draft.container_configs.mp4.edits;
                if !state.seen_audio && clock.dts != 0 {
                    // A late join must never reapply the track's priming.
                    edits.remove(&key);
                    state.presentation = None;
                }
                state.seen_audio = true;
                record.presentation = if let Some(edit) = edits
                    .get(&key)
                    .and_then(|e| e.for_audio(frame_info.codec_id))
                {
                    edit.audio(rate).diagnose(AnalyzerError::Container)?
                } else {
                    state.presentation
                };
                record.audible_samples =
                    audible_samples(clock, rate, record.presentation.map(|edit| (edit, rate)));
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
        let description = record.description_id(state.id);
        let config = record.config;
        let id = state.index_record(
            draft,
            record,
            Captured {
                raw,
                range,
                packets,
                codec,
                kind: frame_kind,
                damaged: false,
            },
        );
        let mp4 = &mut draft.container_configs.mp4;
        let indexed = &draft.frames[id.0 as usize];
        if let Some(batch) = parameters {
            mp4.parameters
                .record_sample(indexed, description, config, batch);
        } else if matches!(source.payload, SamplePayload::Description(_))
            && let Some(Encoded::VideoConfig { config, .. }) = mp4.configs.get(&id).map(Arc::as_ref)
        {
            mp4.parameters
                .record_description(indexed, description, config);
        }
        Ok(id)
    }
}

/// A local record can be inspectable without a matching protocol media
/// frame. Both paths commit units, ownership and timestamps in one place.
struct Captured {
    raw: Bytes,
    range: Range<usize>,
    packets: Vec<PacketId>,
    codec: CodecKind,
    kind: FrameKind,
    damaged: bool,
}

impl Track {
    fn index_record(
        &mut self,
        draft: &mut IngestDraft,
        record: Mp4Record,
        sample: Captured,
    ) -> FrameId {
        self.index_record_with_units(draft, record, sample, None)
    }

    fn index_record_with_units(
        &mut self,
        draft: &mut IngestDraft,
        mut record: Mp4Record,
        sample: Captured,
        parsed: Option<av2::Units<'_>>,
    ) -> FrameId {
        let Captured {
            raw,
            range,
            packets,
            codec,
            kind: frame_kind,
            damaged,
        } = sample;
        if frame_kind == FrameKind::Audio
            && let Some(clock) = record.clock()
        {
            let mp4 = &draft.container_configs.mp4;
            if mp4.audio_edit_error(&record).is_some() {
                // Keep the payload and its physical decode clock inspectable.
                record.edited_ns = None;
                record.presentation = None;
                record.audible_samples = Some(0..0);
            } else if let Some(edit) = mp4.edits.get(&(record.init, record.source.track_id)) {
                // A fragment can arrive with a pre-rounded transport offset.
                record.edited_ns = Some(edit.timestamps_ns(clock));
            }
        }
        // Configuration records can be inserted before a recovered sample.
        // The cut belongs to the media, even when it has a new declaration.
        if frame_kind != FrameKind::Config {
            record.gap_before = std::mem::take(&mut self.pending_gap);
        }
        let index = draft.frames.len();
        let id = FrameId(index as u32);
        let track = &mut draft.tracks[self.id.0 as usize];
        let Mp4Record {
            source,
            dts_ns,
            pts_ns,
            ..
        } = record;
        let mut indexed = MediaFrame {
            id,
            track_id: self.id,
            index,
            kind: frame_kind,
            codec,
            dts_ms: (dts_ns / 1_000_000) as i64,
            pts_ms: (pts_ns / 1_000_000) as i64,
            cts_ms: ((i128::from(pts_ns) - i128::from(dts_ns)) / 1_000_000) as i64,
            duration_ms: record.duration_us().map(|us| (us / 1000) as i64),
            byte_range: range.clone(),
            payload_range: range,
            gop_index: self.gop,
            sub_units: Vec::new(),
            packet_ids: packets,
            is_corrupted: damaged,
            is_error_propagated: false,
            summary: String::new(),
        };
        if let Some(obus) = parsed {
            obus.index(&mut indexed, &mut draft.sub_units);
        } else {
            index_units(
                &mut indexed,
                &mut draft.sub_units,
                &record,
                &mut self.video,
                &mut draft.container_configs,
                raw,
            );
        }
        if indexed.is_corrupted && indexed.kind == FrameKind::VideoKey {
            indexed.kind = FrameKind::VideoDelta;
        }
        if matches!(
            indexed.kind,
            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
        ) && let Some(info) = &mut track.container_info
        {
            let capabilities = &mut info.capabilities;
            // stsd may start with an unsupported entry. The first successfully
            // interpreted media sample establishes the track's usable capabilities.
            capabilities.demux_supported = true;
            capabilities.syntax_inspectable = true;
            if !capabilities.indexed || capabilities.reason.is_none() {
                // Only configurations actually used by media constrain preview.
                let config = record
                    .config
                    .and_then(|id| draft.container_configs.mp4.configs.get(&id));
                capabilities.reason = crate::codecs::preview_limit(
                    draft.container_configs.video,
                    &indexed.codec,
                    config.map(Arc::as_ref),
                );
            }
            // A valid sample entry does not establish any usable reference
            // slots. Only a supported closed sequence can start AV2 replay.
            let has_restart = indexed.codec != crate::codecs::AV2
                || (capabilities.indexed && capabilities.preview_compatible);
            capabilities.indexed = true;
            capabilities.preview_compatible =
                has_restart && capabilities.demux_supported && capabilities.reason.is_none();
        } else if indexed.kind == FrameKind::Unit
            && indexed.codec == crate::codecs::HEVC
            && let Some(info) = &mut track.container_info
        {
            super::note_hevc_auxiliary(&mut info.capabilities);
        }
        alpha::restrict(track, draft.container_configs.mp4.av2_alpha.get(&self.id));
        if indexed.kind == FrameKind::VideoKey {
            self.gop = self.gop.saturating_add(1);
        }
        indexed.gop_index = self.gop;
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
        draft.container_configs.project = Some(metadata);
        let rate = track.sample_rate;
        edits::index_timing(draft, &record, &mut indexed);
        draft.container_configs.mp4.insert(id, record, rate);
        draft.frames.push(indexed);
        id
    }
}

fn to_pcm(clock: SampleClock, rate: u32, ticks: u128) -> u128 {
    scale_ticks(ticks, clock.timescale, rate)
}

fn scale_ticks(ticks: u128, from: NonZeroU32, to: u32) -> u128 {
    let scale = u128::from(from.get());
    (ticks * u128::from(to) + scale / 2) / scale
}

/// The decoder still consumes each full packet. Only playback and context
/// waveforms clip the PCM. Convert absolute boundaries, never sums of rounded durations.
fn audible_samples(
    clock: SampleClock,
    rate: u32,
    presentation: Option<(AudioPresentation, u32)>,
) -> Option<Range<usize>> {
    let (skip, stop) = if let Some((edit, edit_rate)) = presentation {
        let edit_rate = NonZeroU32::new(edit_rate)?;
        let first = u128::from(edit.skip_samples);
        let stop = edit.play_samples.map_or(u128::MAX, |length| {
            scale_ticks(first + u128::from(length.get()), edit_rate, rate)
        });
        (scale_ticks(first, edit_rate, rate), stop)
    } else {
        (0, u128::MAX)
    };
    clip_samples(clock, rate, skip..stop)
}

fn clip_samples(clock: SampleClock, rate: u32, window: Range<u128>) -> Option<Range<usize>> {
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
    intersect_samples(start, end, window)
}

fn intersect_samples(start: u128, end: u128, window: Range<u128>) -> Option<Range<usize>> {
    let first = window.start.max(start);
    let last = window.end.min(end);
    if first >= last {
        return Some(0..0);
    }
    Some(usize::try_from(first - start).ok()?..usize::try_from(last - start).unwrap_or(usize::MAX))
}

fn index_units(
    frame: &mut MediaFrame,
    units: &mut crate::SnapshotVec<SubUnit>,
    record: &Mp4Record,
    video: &mut video::Track,
    configs: &mut super::ContainerConfigs,
    raw: Bytes,
) {
    if raw.is_empty() {
        if frame.kind != FrameKind::Config {
            frame.is_corrupted = true;
        }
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
    if let Some(audio) = crate::audio::binding(&frame.codec) {
        let config = record
            .config
            .and_then(|id| configs.mp4.configs.get(&id))
            .map(Arc::as_ref);
        if let Some(syntax) = audio.mp4_syntax(frame.kind, config) {
            one(syntax.kind, syntax.target, syntax.label);
        } else if frame.kind == FrameKind::Audio {
            one(
                SubUnitKind::RawPayload,
                InspectTarget::RawBytes,
                "Audio access unit",
            );
        }
        return;
    }
    // A failed first sample of a new description has no committed decoder
    // configuration. The selected description still governs its byte syntax.
    let key = record.description_id(frame.track_id);
    let width = configs
        .framing
        .as_ref()
        .and_then(|f| f.description_width(key));
    let result = video.index(
        configs.video.get(&frame.codec),
        video::Packet {
            bytes: raw,
            start: range.start,
            id,
            kind: frame.kind,
            framing: video::Framing::Sample(width),
            truncated: frame.is_corrupted,
            units,
            children: &mut frame.sub_units,
        },
    );
    if let Some(video::PrefixRead::Sample { field, failures }) = result.prefix
        && let Some(framing) = &mut configs.framing
    {
        framing.record_description_sample(id, field, key, failures);
    }
    frame.is_corrupted = result.damaged;
    frame.kind = result.kind;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TrackCapabilityReason;
    use codec_common::video::VideoConfig;

    #[test]
    fn preview_is_limited_to_analyzer_video_decoders() {
        for codec in [
            crate::codecs::AVC,
            crate::codecs::HEVC,
            crate::codecs::VP8,
            crate::codecs::VP9,
            crate::codecs::AV1,
            crate::codecs::AV2,
            crate::codecs::VVC,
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
        // The av1C header can arrive before any sequence header OBU.
        let mono = (true, true, true);
        let yuv420 = (false, true, true);
        let yuv422 = (false, true, false);
        let yuv444 = (false, false, false);
        let yuv440 = (false, false, true);
        for (profile, depth, (monochrome, sx, sy), supported) in [
            (Main, Bit8, yuv420, true),
            (Main, Bit10, yuv420, true),
            (Main, Bit8, mono, true),
            (High, Bit10, yuv444, true),
            (Professional, Bit8, yuv422, true),
            (Professional, Bit12, yuv420, true),
            (Professional, Bit12, yuv444, true),
            (Professional, Bit12, mono, true),
            (Main, Bit12, yuv420, false),
            (High, Bit10, yuv420, false),
            (High, Bit10, mono, false),
            (Professional, Bit10, yuv420, false),
            (Professional, Bit12, yuv440, false),
        ] {
            let mut av1 = Av1VideoConfig::default();
            av1.av1c.seq_profile = profile;
            av1.av1c.bit_depth = depth;
            av1.av1c.mono_chrome = monochrome;
            av1.av1c.chroma_subsampling_x = sx;
            av1.av1c.chroma_subsampling_y = sy;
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
            (Profile1, Bit8, Yuv422, true),
            (Profile1, Bit8, Yuv444, true),
            (Profile2, Bit10, Yuv420Colocated, true),
            (Profile2, Bit12, Yuv420Vertical, true),
            (Profile3, Bit10, Yuv422, true),
            (Profile3, Bit12, Yuv444, true),
            (Profile3, Bit8, Yuv444, false),
            (Profile1, Bit8, Yuv420Colocated, false),
            (Profile0, Bit8, Yuv422, false),
            (Profile2, Bit10, Yuv444, false),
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
            None
        );
        // libx264 -crf 0 -pix_fmt yuv420p, 64x64 at 5 fps.
        assert_eq!(
            avc(&[
                0x67, 0xf4, 0, 0x0a, 0xae, 0xb2, 8, 0x4d, 0x80, 0x88, 0, 0, 3, 0, 8, 0, 0, 3, 0,
                0x50, 0x78, 0x91, 0x32, 0x40,
            ]),
            None
        );

        for (available, internal) in [(false, true), (true, false), (false, false)] {
            let vps = codec_hevc::params::HevcVps {
                base_layer_available_flag: available,
                base_layer_internal_flag: internal,
                ..Default::default()
            };
            assert_eq!(
                limit(
                    HevcVideoConfig {
                        vps: Some(vps),
                        ..Default::default()
                    }
                    .into()
                ),
                Some(crate::codecs::hevc_base_layer())
            );
        }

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
            for format in [
                HevcChromaFormatIdc::Monochrome,
                HevcChromaFormatIdc::Chroma420,
                HevcChromaFormatIdc::Chroma422,
                HevcChromaFormatIdc::Chroma444,
            ] {
                sps.chroma_format_idc = format;
                assert_eq!(hevc(sps.clone()), None);
            }
        }
        sps.bit_depth_luma = HevcBitDepth::BIT8;
        assert_eq!(hevc(sps.clone()), Some(crate::codecs::hevc_format()));
        sps.bit_depth_chroma = HevcBitDepth::BIT8;
        sps.separate_colour_plane_flag = true;
        assert_eq!(hevc(sps), Some(crate::codecs::hevc_format()));
    }

    #[test]
    fn preview_checks_the_signalled_aac_profile_and_opus_mapping() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use codec_common::audio::AudioConfig;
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
        assert_eq!(aac(&[0x11, 0xb0, 0x56, 0xe5, 0]), None);
        assert_eq!(aac(&[0x11, 0x94]), None);
        assert_eq!(aac(&[0x11, 0xb8]), None);
        assert_eq!(aac(&[0x2b, 0x11, 0x88, 0]), None);
        assert_eq!(aac(&[0xeb, 0x09, 0x88, 0]), None);
        assert_eq!(aac(&[0x09, 0x90]), Some(crate::codecs::aac_profile()));
        assert_eq!(
            limit(crate::codecs::OPUS, OpusHead::stereo_48k(0).into()),
            None
        );
        let surround = OpusHead::with_channels_and_sample_rate(6, 48_000, 0).unwrap();
        assert_eq!(limit(crate::codecs::OPUS, surround.into()), None);
    }

    #[test]
    fn unsupported_audio_edits_only_block_selected_audio_delivery() {
        use crate::demo::build_av2_mp4_with_aac_edits;
        use mp4_adapter::demux::{Mp4DemuxConfig, Mp4Demuxer};
        use std::io::Cursor;

        let bytes = build_av2_mp4_with_aac_edits(48_000, 1024, &[(1024, 4096), (1024, 8192)]);
        let open = |include_audio| {
            Mp4Demuxer::open(
                Cursor::new(bytes.clone()),
                Mp4DemuxConfig {
                    include_audio,
                    ..Default::default()
                },
            )
        };
        let error = open(true).err().expect("unsupported audio edit");
        assert!(
            error.to_string().contains("multiple media edits"),
            "{error}"
        );
        assert!(open(false).unwrap().next_frame().unwrap().is_some());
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
        assert_eq!(
            audible_samples(clock(0), 48000, Some((edit, 48000))),
            Some(0..0)
        );
        assert_eq!(
            audible_samples(clock(2048), 48000, Some((edit, 48000))),
            Some(0..640)
        );
        assert_eq!(
            audible_samples(clock(4096), 48000, Some((edit, 48000))),
            Some(0..0)
        );
        assert_eq!(audible_samples(clock(2048), 48000, None), Some(0..1024));
        // An edit specified at 24 kHz covers twice as many output samples.
        assert_eq!(
            audible_samples(clock(4096), 48000, Some((edit, 24000))),
            Some(0..1024)
        );
        assert_eq!(
            audible_samples(clock(6144), 48000, Some((edit, 24000))),
            Some(0..256)
        );
    }
}
