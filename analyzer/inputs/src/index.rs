pub(crate) mod audio;
pub(crate) mod parameters;
pub mod references;
pub(crate) mod video;

use crate::{
    AnalysisSession, ClockDomain, FrameId, FrameKind, FrameTime, InputFormat, Navigation,
    RecordPolicy,
    ingest::{ContainerConfigs, IngestDraft, LocalDelivery, RtpObservation},
    presentation::AuxiliaryPlane,
};
use imbl::HashMap;

#[derive(Debug, Default, Clone)]
pub(crate) struct SessionIndex {
    pub(crate) navigation: Navigation,
    pub(crate) container_configs: ContainerConfigs,
    pub(crate) format: InputFormat,
    pub(crate) export: crate::export::ExportIndex,
    pub(crate) analyzers: crate::TrackAnalyzers,
}

pub(crate) trait BuiltinSession {
    fn builtin(&self) -> Option<&SessionIndex>;
}
impl BuiltinSession for AnalysisSession {
    fn builtin(&self) -> Option<&SessionIndex> {
        (self.queries() as &dyn std::any::Any).downcast_ref()
    }
}

fn fragmented(format: InputFormat, frame: &crate::MediaFrame) -> bool {
    format.profile.boundary == crate::RecordBoundary::Fragment && frame.packet_ids.len() > 1
}

impl SessionIndex {
    /// The same path builds a recording from scratch or extends a frozen live index.
    pub(crate) fn build_media(
        format: InputFormat,
        has_packet_arrivals: bool,
        analyzers: &crate::TrackAnalyzers,
        source: &crate::ByteSource,
        draft: &IngestDraft,
        base: Option<&AnalysisSession>,
        observer: &mut dyn crate::IndexObserver,
    ) -> crate::AnalyzerResult<Self> {
        let mut index = base
            .and_then(|s| s.builtin().cloned())
            .unwrap_or_else(|| Self {
                analyzers: analyzers.clone(),
                ..Default::default()
            });
        index.format = format;
        draft
            .container_configs
            .mp4
            .parameters
            .committed
            .bind(&mut index.analyzers);
        draft
            .container_configs
            .mpegts
            .parameters
            .committed
            .bind(&mut index.analyzers);
        draft
            .container_configs
            .rtp_parameters
            .bind(&mut index.analyzers);
        index.navigation = Navigation::link(
            has_packet_arrivals,
            draft,
            base,
            observer,
            |presentation, frame| {
                let metadata = draft.container_configs.metadata(frame.id);
                let excluded = matches!(metadata.output, crate::ingest::RecordOutput::ExcludeClock);
                let untimed = matches!(metadata.output, crate::ingest::RecordOutput::Untimed);
                let boundary = format.profile.boundary;
                let sample = metadata.sample
                    || frame.kind == FrameKind::Audio
                    || (boundary == crate::RecordBoundary::AccessUnit
                        && matches!(
                            frame.kind,
                            FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Unit
                        ));
                let configs = &draft.container_configs;
                let projection = configs.packet_units.and_then(|read| {
                    read(
                        configs,
                        crate::ingest::UnitInput::draft(source, draft, frame),
                    )
                });
                let record = crate::RecordContext {
                    format,
                    source,
                    frame,
                    units: &draft.sub_units,
                    projected: projection.as_ref().map(Result::as_deref),
                    sample,
                    exclude_clock: excluded,
                    epoch: metadata.binding.and_then(|b| b.discontinuity),
                    description: metadata.description,
                };
                let analyzer_core::RecordAnalysis {
                    recovered_key,
                    configuration,
                } = index.analyzers.observe(record, presentation)?;
                if let Some(association) = configs.mp4.embedded_alpha.get(&frame.id) {
                    // Sparse alpha must not expose its unpaired producer
                    // by default, or hide a timestamp owned by another view.
                    if association.binding().is_none_or(|binding| {
                        !binding.has_other_output
                            && (binding.colour.is_empty() || binding.opacity.is_empty())
                    }) {
                        presentation.no_display(frame.id);
                    }
                    if let Some(binding) = association.binding() {
                        for &unit in &binding.opacity {
                            presentation.mark_auxiliary(unit, AuxiliaryPlane::Alpha);
                        }
                    }
                }
                configs.video_assembly.project(record, presentation)?;
                let time = draft.frame_times.get(&frame.id);
                if untimed || matches!(metadata.output, crate::ingest::RecordOutput::Suppress) {
                    presentation.suppress_output(frame.id);
                }
                let dts_us = metadata.decode_us.unwrap_or_else(|| {
                    if frame.kind == FrameKind::Audio
                        && let Some(time) = time
                    {
                        return time.micros();
                    }
                    frame.dts_ms.saturating_mul(1000)
                });
                Ok(RecordPolicy {
                    recovered_key,
                    decode_us: (format.has_dts() && !untimed).then_some(dts_us),
                    clock_period: record.epoch,
                    presentation: !excluded && !untimed && format.has_pts(time),
                    configuration,
                    fragmented: fragmented(format, frame),
                })
            },
        )?;
        Ok(index)
    }
}

impl crate::SessionQueries for SessionIndex {
    fn navigation(&self) -> &Navigation {
        &self.navigation
    }
    fn container(&self) -> Option<&dyn crate::ContainerProjection> {
        Some(self)
    }
    fn inspector(&self) -> Option<&dyn crate::inspect::Inspector> {
        Some(self)
    }
    fn lineage(&self) -> Option<&dyn analyzer_core::lineage::LineageProvider> {
        Some(self)
    }
    fn exporter(&self) -> Option<&dyn crate::export::ClipExporter> {
        Some(self)
    }
    fn analyzers(&self) -> Option<&crate::TrackAnalyzers> {
        Some(&self.analyzers)
    }
    fn references(&self, codec: crate::CodecId) -> Option<&dyn crate::ReferenceLists> {
        if let Some(lists) = self.analyzers.video(codec).and_then(|v| v.references()) {
            return Some(lists);
        }
        // VVC assembly can span physical records. Only the committed AU
        // knows which slices, parameter sets and reference state belong together.
        let lists = &self.container_configs.video_assembly.vvc_references.lists;
        (codec == crate::codecs::VVC_ID && !lists.is_empty())
            .then_some(lists as &dyn crate::ReferenceLists)
    }
    fn audio_duration_us(&self, session: &AnalysisSession, id: FrameId) -> Option<u64> {
        self.audio_duration_us(
            &session.source,
            session.format,
            &self.container_configs,
            session.frame(id)?,
        )
    }
    fn decode_time_us(&self, session: &AnalysisSession, id: FrameId) -> Option<i64> {
        if let Some(dts) = self.container_configs.metadata(id).decode_us {
            return Some(dts);
        }
        let frame = session.frame(id)?;
        (self.format == crate::formats::FLV).then(|| {
            if frame.kind == FrameKind::Audio
                && let Some(time) = session.frame_time(id)
            {
                return time.micros();
            }
            frame.dts_ms.saturating_mul(1000)
        })
    }
    fn has_decode_clock(&self) -> bool {
        self.format == crate::formats::FLV
            || !self.container_configs.mp4.frames.is_empty()
            || !self.container_configs.mpegts.frames.is_empty()
    }
    fn frame_time(&self, session: &AnalysisSession, id: FrameId) -> Option<FrameTime> {
        if let Some(record) = self.container_configs.mp4.frames.get(&id) {
            let pts = self.container_configs.mp4.presentation_ns(id, record)?;
            return Some(FrameTime {
                domain: ClockDomain::MediaPts {
                    timescale: 1_000_000_000,
                },
                // Keep the transport counter as source evidence when a
                // priming packet starts before the movie's time origin.
                ticks: u64::try_from(pts).unwrap_or(record.pts_ns),
                elapsed_ticks: pts,
                numerator: 1,
                denominator: 1_000_000_000,
            });
        }
        if let Some(record) = self.container_configs.mpegts.frames.get(&id) {
            return Some(FrameTime {
                domain: ClockDomain::MediaPts {
                    timescale: 1_000_000_000,
                },
                ticks: record.pts_ns,
                elapsed_ticks: record.pts_ns.into(),
                numerator: 1,
                denominator: 1_000_000_000,
            });
        }
        let frame = session.frame(id)?;
        (self.format == crate::formats::FLV).then_some(FrameTime {
            domain: ClockDomain::MediaPts { timescale: 1000 },
            ticks: u64::from(frame.dts_ms as u32),
            elapsed_ticks: frame.pts_ms.into(),
            numerator: 1,
            denominator: 1000,
        })
    }
    fn sample_fragments(&self, id: FrameId) -> Option<&[std::ops::Range<usize>]> {
        if let Some(record) = self.container_configs.mpegps.get(&id) {
            return Some(&record.payload);
        }
        if let Some(parts) = self.container_configs.ogg.fragments(id) {
            return Some(parts);
        }
        if let Some(ranges) = self.container_configs.mpegts.sample_fragments(id) {
            return Some(ranges);
        }
        match &self.container_configs.pcap.audio(id)?.backing {
            crate::ByteBacking::Reassembled { source_ranges, .. } => Some(source_ranges),
            _ => None,
        }
    }
    fn frame_fragments(&self, id: FrameId) -> Option<&[std::ops::Range<usize>]> {
        self.container_configs
            .mpegps
            .get(&id)
            .map(|r| r.payload.as_slice())
            .or_else(|| self.container_configs.ogg.fragments(id))
            .or_else(|| {
                self.container_configs
                    .mpegts
                    .vvc
                    .get(&id)
                    .map(|au| au.payload.as_slice())
            })
    }
    fn unit_fragments(&self, unit: &crate::SubUnit) -> Option<&[std::ops::Range<usize>]> {
        self.container_configs
            .mpegps
            .get(&unit.frame_id)
            .and_then(|record| record.unit(unit.id))
            .or_else(|| self.container_configs.mpegts.unit(unit.frame_id, unit.id))
            .map(|spec| spec.ranges.as_slice())
    }
    fn fragmented(&self, frame: &crate::MediaFrame) -> bool {
        fragmented(self.format, frame)
    }
    fn maps_transport_bytes(&self, origin: crate::SessionOrigin) -> bool {
        matches!(
            (origin, self.format),
            (crate::SessionOrigin::Reconstructed, crate::formats::FLV)
                | (
                    crate::SessionOrigin::LiveTransport,
                    crate::formats::MP4 | crate::formats::MPEG_TS
                )
        )
    }
    fn related_packet(&self, record: crate::TransportId) -> Option<crate::PacketId> {
        self.container_configs
            .loc_packets
            .get(&record)
            .copied()
            .or_else(|| self.rtp_evidence(record)?.packet_id)
    }
    fn rtp_evidence(&self, record: crate::TransportId) -> Option<&crate::RtpEvidence> {
        match self.container_configs.rtp.observations.get(&record)? {
            RtpObservation::Decision(evidence) => Some(evidence),
            RtpObservation::Configured(_) => None,
        }
    }
    fn rtp_track_config(
        &self,
        event: crate::TransportId,
    ) -> Option<&crate::RtpTrackConfig<crate::RtpCodec>> {
        match self.container_configs.rtp.observations.get(&event)? {
            RtpObservation::Configured(config) => Some(config),
            RtpObservation::Decision(_) => None,
        }
    }
    fn rtp_negotiation(&self, description: crate::SignalingId) -> Option<crate::RtpNegotiationId> {
        self.container_configs
            .rtp
            .descriptions
            .get(&description)
            .copied()
    }
    fn rtp_remote_sdp(
        &self,
        negotiation: crate::RtpNegotiationId,
    ) -> crate::RtpLookup<crate::SignalingId> {
        self.container_configs.rtp.remote_sdp(negotiation)
    }
    fn rtp_configuration(
        &self,
        negotiation: crate::RtpNegotiationId,
        track_key: u64,
    ) -> crate::RtpLookup<crate::TransportId> {
        self.container_configs
            .rtp
            .configuration(negotiation, track_key)
    }
    fn rtp_track_events(
        &self,
        negotiation: crate::RtpNegotiationId,
        track_key: Option<u64>,
    ) -> Option<&crate::SnapshotVec<crate::TransportId>> {
        self.container_configs.rtp.events(negotiation, track_key)
    }
    fn delivery_evidence(&self, event: crate::TransportId) -> Option<&crate::DeliveryEvidence> {
        match self.container_configs.local_delivery.get(&event)? {
            LocalDelivery::Sink(receipt) => Some(receipt),
            LocalDelivery::Queue(_) => None,
        }
    }
    fn live_queue_decision(&self, event: crate::TransportId) -> Option<&crate::LiveQueueDecision> {
        match self.container_configs.local_delivery.get(&event)? {
            LocalDelivery::Queue(decision) => Some(decision),
            LocalDelivery::Sink(_) => None,
        }
    }
    fn live_queue_events(&self, frame_seq: u64) -> Option<&crate::SnapshotVec<crate::TransportId>> {
        self.container_configs.live_queue_events.get(&frame_seq)
    }
    fn delivery_events(&self, record: FrameId) -> Option<&crate::SnapshotVec<crate::TransportId>> {
        self.container_configs.delivery_events.get(&record)
    }
    fn backlink_width(&self) -> Option<usize> {
        (self.format == crate::formats::FLV).then_some(flv_formats::file::PreviousTagSize::LEN)
    }
    fn backlink_packet(&self, packet: &crate::PacketRecord) -> bool {
        packet.inspect_target == crate::targets::FLV_TAG
    }
}

impl crate::ContainerProjection for SessionIndex {
    fn is_paired_auxiliary(&self, id: crate::TrackId) -> bool {
        self.container_configs.mp4.is_paired_auxiliary(id)
    }
    fn paired_clip_end(&self, track: crate::TrackId, end: FrameId) -> FrameId {
        self.container_configs.mp4.paired_clip_end(track, end)
    }

    fn track_capabilities(&self, id: crate::TrackId) -> Option<&crate::TrackCapabilities> {
        self.container_configs
            .matroska
            .capabilities(id)
            .or_else(|| self.container_configs.ogg.capabilities(id))
            .or_else(|| self.container_configs.mpeg_tracks.get(&id))
            .or_else(|| {
                self.container_configs
                    .video_track
                    .as_deref()
                    .filter(|_| id.0 == 0)
            })
    }
    fn is_video_metadata(&self, id: FrameId) -> bool {
        self.container_configs.video_metadata.contains(&id)
    }
    fn sample_binding(&self, id: FrameId) -> Option<analyzer_core::SampleBinding> {
        self.container_configs.metadata(id).binding
    }
    fn composition_input(&self, id: FrameId) -> Option<crate::CompositionInput> {
        self.container_configs.flv.composition_input(id)
    }
    fn clock_adjustment(&self, id: FrameId) -> Option<&crate::ClockAdjustment> {
        self.container_configs.flv.clock_adjustment(id)
    }
    fn presentations(&self) -> usize {
        self.container_configs.mp4.presentation_spans.len()
    }
    fn initialization(&self, id: FrameId) -> Option<crate::PacketId> {
        Some(self.container_configs.mp4.frames.get(&id)?.init)
    }
    fn configuration_base(
        &self,
        configuration: &crate::presentation::Configuration,
    ) -> Option<std::ops::Range<usize>> {
        self.container_configs.mp4.configuration_base(configuration)
    }
    fn audible_samples(&self, id: FrameId, output_rate: u32) -> Option<std::ops::Range<usize>> {
        if let Some(span) = self.container_configs.ogg.audible.get(&id) {
            return span.at(output_rate);
        }
        self.container_configs
            .mp4
            .audible_samples_at(id, output_rate)
            .or_else(|| {
                self.container_configs
                    .matroska
                    .sample(id)?
                    .audible?
                    .at(output_rate)
            })
    }
    fn timestamp_resolution_ns(&self, frame: &crate::MediaFrame) -> Option<u64> {
        self.container_configs
            .matroska
            .timestamp_resolution_ns(frame)
    }
    fn duration_us(&self, id: FrameId) -> Option<u64> {
        if let Some(sample) = self.container_configs.matroska.sample(id) {
            return sample.duration_ns.map(|ns| ns / 1000);
        }
        let mp4 = &self.container_configs.mp4;
        mp4.duration_us(id, mp4.frames.get(&id)?)
    }
    fn enclosing_packet(
        &self,
        s: &AnalysisSession,
        f: &crate::MediaFrame,
    ) -> Option<(crate::PacketId, &'static str)> {
        crate::Movie::mp4_sample_box(s, f)
    }
    fn framing(&self) -> Option<&analyzer_core::FramingIndex> {
        self.container_configs.framing.as_ref()
    }
    fn length_width(&self, s: &AnalysisSession, id: FrameId) -> Option<u8> {
        crate::SampleFraming::sample_nalu_length_size(s, id)
    }
    fn truncated_length(&self, s: &AnalysisSession, id: FrameId) -> Option<(u64, usize)> {
        crate::SampleFraming::truncated_nalu_size(s, id)
    }
}

impl SessionIndex {
    pub(crate) fn video(&self, codec: crate::CodecId) -> Option<&video::NalVideo> {
        (self.analyzers.video(codec)? as &dyn std::any::Any).downcast_ref()
    }
    pub(crate) fn picture(&self, frame: &crate::MediaFrame) -> Option<&crate::PictureReferences> {
        self.analyzers
            .video(frame.codec.id()?)?
            .references()?
            .picture(frame.id)
    }
}

pub fn analyzers() -> crate::TrackAnalyzers {
    let mut providers = crate::TrackAnalyzers::default();
    crate::video::Bindings::default()
        .install(&mut providers)
        .expect("distinct built-in video capabilities");
    for binding in crate::audio::BUILTINS {
        (binding.install)(&mut providers, binding);
    }
    providers
}

#[cfg(test)]
mod tests {
    use crate::{
        ByteSource, FrameKind, MediaFrame, PacketRecord, SessionBuilder, SessionOrigin, demo,
        ingest::flv::FlvTagIndexer,
    };
    use crate::{EntityAnchor, PacketId};
    use analyzer_core::TrackId;

    use super::*;

    #[test]
    fn a_negotiated_clock_is_an_input_to_the_installed_analyzer() {
        use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
        use codec_common::audio::AudioConfig;

        #[derive(Debug, Clone)]
        struct Probe;
        impl crate::AudioAnalyzer for Probe {
            fn duration_us(&self, timing: crate::AudioTiming<'_>) -> Option<u64> {
                assert!(timing.configuration.is_some());
                assert_eq!(timing.configured_duration_us, Some(21_334));
                Some(12_345)
            }
        }
        let source = ByteSource::from_bytes("audio", demo::build_demo_flv_bytes());
        let mut draft = crate::ingest::flv::ingest_flv(&source).unwrap();
        let header = draft
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Config && f.codec == crate::codecs::AAC)
            .unwrap()
            .id;
        let sample = draft
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        let config = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
        crate::DemuxedAudio::default().configure(
            &mut draft,
            header,
            config.audio_format().unwrap(),
            config,
        );
        let mut providers = crate::TrackAnalyzers::default();
        providers
            .register_audio(crate::codecs::AAC_ID, Probe)
            .unwrap();
        let session = SessionBuilder::with_analyzers(
            crate::formats::FLV,
            SessionOrigin::LiveTransport,
            providers,
        )
        .finish(source, draft)
        .unwrap();
        assert_eq!(session.audio_duration_us(sample), Some(12_345));
    }

    #[test]
    fn provider_failure_preserves_the_last_accepted_revision() {
        #[derive(Clone, Debug)]
        struct Reject;
        impl crate::VideoAnalyzer for Reject {
            fn observe(
                &mut self,
                _record: crate::RecordContext<'_>,
                _graph: &mut crate::presentation::PresentationIndex,
            ) -> crate::AnalyzerResult<Option<FrameId>> {
                Err(crate::AnalyzerError::InspectionUnavailable(
                    "unreadable symbol".into(),
                ))
            }
        }
        let mut set = crate::TrackAnalyzers::default();
        set.register_video(crate::codecs::AVC_ID, Reject).unwrap();
        let format = crate::formats::FLV;
        let mut builder =
            SessionBuilder::with_analyzers(format, SessionOrigin::Recording, set.clone());
        let mut empty = crate::ingest::IngestDraft::default();
        let initial = ByteSource::from_bytes("partial", Vec::new().into());
        let before = builder
            .snapshot_appended(initial.clone(), &mut empty)
            .unwrap();
        let source = ByteSource::from_bytes("demo", demo::build_demo_flv_bytes());
        let mut draft = crate::ingest::ingest_source(&source, format).unwrap();
        let result = builder.snapshot_appended(source.clone(), &mut draft);
        assert!(
            matches!(result,Err(crate::AnalyzerError::InspectionUnavailable(ref s)) if s=="unreadable symbol")
        );
        let after = builder.snapshot_appended(initial, &mut empty).unwrap();
        assert_eq!(after.revision, before.revision + 1);
        assert_eq!(after.source_id, before.source_id);
        assert!(after.frames.is_empty());
        let builder = SessionBuilder::with_analyzers(format, SessionOrigin::Recording, set);
        assert!(matches!(
            builder.finish(source, draft),
            Err(crate::AnalyzerError::InspectionUnavailable(_))
        ));
    }

    #[test]
    fn incremental_flv_matches_a_fresh_parse_after_each_tag() {
        let bytes = demo::build_demo_flv_bytes();
        let whole = crate::Inputs::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        assert!(!whole.has_packet_arrivals);
        assert_eq!(whole.nearest_arrival(0), None);
        let mut tags = FlvTagIndexer::default();
        let mut builder = SessionBuilder::new(crate::formats::FLV, SessionOrigin::Reconstructed);
        let mut draft = IngestDraft {
            container_header_range: Some(0..9),
            ..Default::default()
        };
        for packet in &whole.packets {
            let range = packet.byte_range.clone();
            tags.push_tag(&mut draft, &bytes.slice(range.clone()), range.start)
                .unwrap();
            let prefix = bytes.slice(..range.end + 4);
            let current = builder
                .snapshot_appended(ByteSource::from_bytes("live", prefix.clone()), &mut draft)
                .unwrap();
            let expected = crate::Inputs::from_bytes("prefix.flv", prefix, None).unwrap();
            assert_eq!(current.summary, expected.summary);
            assert_eq!(current.diagnostics, expected.diagnostics);
            assert_eq!(current.frames, expected.frames);
            for time in [i64::MIN, -1, 0, 16, 33, 65, 82, 250, i64::MAX] {
                let expected_dts = expected
                    .frames
                    .iter()
                    .min_by_key(|frame| frame.dts_ms.abs_diff(time))
                    .map(|frame| frame.id);
                let expected_arrival = expected
                    .packets
                    .iter()
                    .filter(|packet| packet.frame_id.is_some())
                    .min_by_key(|packet| packet.arrival_us.abs_diff(time.saturating_mul(1000)))
                    .and_then(|packet| packet.frame_id);
                assert_eq!(current.nearest_decode_time(time), expected_dts);
                assert_eq!(
                    current.nearest_arrival(time.saturating_mul(1000)),
                    expected_arrival
                );
            }
            for offset in 0..current.source.len() {
                assert_eq!(
                    current.anchor_at_offset(offset),
                    expected.anchor_at_offset(offset)
                );
            }
            for frame in &current.frames {
                let expected_start = expected
                    .frames
                    .range(..=frame.index)
                    .rposition(|f| f.kind == FrameKind::VideoKey && !f.is_corrupted)
                    .unwrap_or(frame.index);
                assert_eq!(current.export_start_frame(frame.index), expected_start);
                assert_eq!(
                    current.issues_for_frame(frame.id),
                    expected.issues_for_frame(frame.id)
                );
                assert_eq!(
                    current.nearest_keyframe_before(frame.id),
                    expected.nearest_keyframe_before(frame.id)
                );
                assert_eq!(
                    current.track_frames(frame.track_id),
                    expected.track_frames(frame.track_id)
                );
                assert_eq!(
                    current.track_configs(frame.track_id),
                    expected.track_configs(frame.track_id)
                );
            }
        }
    }

    #[test]
    fn append_shares_history_and_orders_repeated_pts_and_overlapping_byte_ranges() {
        let source = ByteSource::from_bytes("demo.flv", demo::build_demo_flv_bytes());
        let original = crate::ingest::flv::ingest_flv(&source).unwrap();
        let template = original
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let track = template.track_id;
        let mut draft = IngestDraft {
            tracks: original.tracks.clone(),
            ..Default::default()
        };
        let mut builder = SessionBuilder::new(crate::formats::FLV, SessionOrigin::LiveTransport);
        for idx in 0..512 {
            let pts = (idx / 2) as i64;
            draft.frames.push(MediaFrame {
                id: FrameId(idx as u32),
                index: idx,
                dts_ms: pts,
                pts_ms: pts,
                cts_ms: 0,
                byte_range: idx..idx + 1,
                payload_range: idx..idx + 1,
                sub_units: Vec::new(),
                packet_ids: Vec::new(),
                ..template.clone()
            });
        }
        let first = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        // A tag arriving later points into the published byte range and
        // carries an earlier presentation timestamp than the current tail.
        draft.frames.push(MediaFrame {
            id: FrameId(512),
            index: 512,
            dts_ms: 256,
            pts_ms: -2,
            cts_ms: -258,
            byte_range: 65..67,
            payload_range: 65..67,
            sub_units: Vec::new(),
            packet_ids: Vec::new(),
            ..template.clone()
        });
        draft.packets.push(PacketRecord {
            byte_range: 64..65,
            frame_id: None,
            ..original.packets[0].clone()
        });
        let second = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        assert_eq!(second.append_base_revision(), Some(first.revision));
        assert_eq!(second.nearest_arrival(0), None);
        assert_eq!(second.nearest_decode_time(23), Some(FrameId(46)));
        assert!(std::ptr::eq(&first.frames[0], &second.frames[0]));
        assert!(std::ptr::eq(
            first.navigation().region_anchor(0).unwrap(),
            second.navigation().region_anchor(0).unwrap()
        ));
        assert!(std::ptr::eq(
            &first.track_frames(track)[0],
            &second.track_frames(track)[0]
        ));
        assert_eq!(
            first.anchor_at_offset(64),
            Some(EntityAnchor::Frame(FrameId(64)))
        );
        assert_eq!(
            second.anchor_at_offset(64),
            Some(EntityAnchor::Packet(PacketId(0)))
        );
        assert_eq!(
            second.anchor_at_offset(65),
            Some(EntityAnchor::Frame(FrameId(65)))
        );
        assert_eq!(first.presentation_at_or_before(track, -2), None);
        assert_eq!(
            second.presentation_at_or_before(track, -1),
            Some(FrameId(512))
        );
        assert_eq!(
            second.presentation_at_or_before(TrackId(999), i64::MAX),
            None
        );
        assert_eq!(first.nearest_presentation(track, -2), Some(FrameId(0)));
        assert_eq!(second.nearest_presentation(track, -1), Some(FrameId(512)));
        assert_eq!(second.nearest_presentation(track, 23), Some(FrameId(46)));
        assert_eq!(
            second.nearest_presentation(track, i64::MAX),
            Some(FrameId(511))
        );
        assert_eq!(second.nearest_presentation(TrackId(999), 42), None);
        draft.tracks[track.0 as usize].width = Some(123);
        let third = builder.snapshot_appended(source, &mut draft).unwrap();
        assert_eq!(third.append_base_revision(), None);
        assert_ne!(second.tracks, third.tracks);
        assert_eq!(second.summary, third.summary);
    }
}
