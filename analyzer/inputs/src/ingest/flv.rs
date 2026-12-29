mod audio;

pub(crate) use audio::classify_audio_header;

use crate::index::BuiltinSession;
use analyzer_core::StateVersion;
use std::ops::Range;

use crate::video;
use codec_common::video::VideoCodecCommon;
use flv_formats::{
    errors::FLVError,
    file::{self, PreviousTagSize, RecordEnd},
    header::FLVHeader,
    tag::{
        FLVTag,
        enhanced::ex_video::ex_video_header::{VideoFourCC, VideoPacketType, VideoTrackInfo},
        flv_tag_body::FLVTagBody,
        flv_tag_header::{FLVTagHeader, FLVTagType},
        video_tag_header::{
            AVCPacketType, CodecID, FrameTypeFLV, LegacyVideoTagHeader, VideoTagHeader,
        },
    },
};
use tokio_util::bytes::Bytes;
use wire_codec::{FieldSpec, WireDecode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    ClockAdjustment, CompositionInput, ContainerProblem, DiagnosticEvidence, DiagnosticId,
    DiagnosticIssue, DiagnosticSeverity, SnapshotVec,
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnitId,
        TrackId, TrackKind,
    },
    source::ByteSource,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlvConfig {
    avcc: StateVersion<u8>,
    hvcc: StateVersion<u8>,
    pub audio_mapping: crate::audio::Declaration,
}

impl FlvConfig {
    fn length_state(&mut self, codec: VideoCodecCommon) -> Option<&mut StateVersion<u8>> {
        match codec {
            VideoCodecCommon::AVC => Some(&mut self.avcc),
            VideoCodecCommon::HEVC => Some(&mut self.hvcc),
            _ => None,
        }
    }

    pub(crate) fn nalu_length_size(mut self, codec: VideoCodecCommon) -> Option<u8> {
        self.length_state(codec).map(|slot| slot.value)
    }
}

impl Default for FlvConfig {
    fn default() -> Self {
        Self {
            // Reader policy until the first accepted configuration on this track.
            avcc: StateVersion::fallback(4),
            hvcc: StateVersion::fallback(4),
            audio_mapping: None,
        }
    }
}

/// Sparse changes in byte order. Lazy inspection must use the configuration
/// in effect at this tag, even after more sequence headers have arrived.
#[derive(Debug, Clone, Default)]
pub(crate) struct FlvConfigs {
    states: SnapshotVec<(usize, FlvConfig)>,
    composition: SnapshotVec<CompositionInput>,
    adjustments: SnapshotVec<ClockAdjustment>,
    pictures: SnapshotVec<(FrameId, FlvPictureAccess)>,
}

/// A complete AVC or HEVC picture. The FLV declaration is independent
/// of the first base picture and the NAL that permits random access.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlvPictureAccess {
    pub declared: FrameTypeFLV,
    pub first_vcl: SubUnitId,
    /// The IDR/IRAP itself, or AVC's preceding immediate recovery point SEI.
    pub restart: Option<SubUnitId>,
}

impl FlvPictureAccess {
    fn record(self, draft: &mut IngestDraft, frame: FrameId, packet: PacketId, dts_ms: i64) {
        draft.container_configs.flv.pictures.push((frame, self));
        let key = self.restart.is_some();
        if key == (self.declared == FrameTypeFLV::KeyFrame) {
            return;
        }
        let issues = &mut draft.container_configs.issues;
        issues.push(DiagnosticIssue {
            evidence: None,
            id: DiagnosticId(issues.len() as u32),
            code: "FLV_SYNC_CONFLICT".into(),
            severity: DiagnosticSeverity::Warning,
            title: "FLV seek flag disagrees with coded picture".into(),
            detail: format!(
                "Tag declares {:?}, coded random access is {key}",
                self.declared
            ),
            frame_id: Some(frame),
            packet_id: Some(packet),
            timestamp_ms: Some(dts_ms),
            measured_ms: None,
            threshold_ms: None,
        });
    }
}

pub fn flv_picture_access(
    session: &crate::AnalysisSession,
    id: FrameId,
) -> Option<FlvPictureAccess> {
    let pictures = &session.builtin()?.container_configs.flv.pictures;
    let index = pictures.partition_point(|(frame, _)| *frame < id);
    pictures
        .get(index)
        .filter(|(frame, _)| *frame == id)
        .map(|(_, access)| *access)
}

pub(crate) trait FlvSession {
    fn flv_config_at(&self, offset: usize) -> FlvConfig;
}

impl FlvSession for crate::AnalysisSession {
    fn flv_config_at(&self, offset: usize) -> FlvConfig {
        self.builtin()
            .map(|s| s.container_configs.flv.at(offset))
            .unwrap_or_default()
    }
}

impl FlvConfigs {
    fn current(&self) -> FlvConfig {
        self.states
            .last()
            .map(|(_, config)| *config)
            .unwrap_or_default()
    }

    pub(crate) fn at(&self, offset: usize) -> FlvConfig {
        let end = self.states.partition_point(|(start, _)| *start <= offset);
        match end.checked_sub(1) {
            Some(index) => self.states[index].1,
            None => FlvConfig::default(),
        }
    }

    pub(crate) fn record(&mut self, start: usize, config: FlvConfig) {
        if config != self.current() {
            self.states.push((start, config));
        }
    }

    pub(crate) fn composition_input(&self, id: FrameId) -> Option<CompositionInput> {
        let index = self.composition.partition_point(|input| input.record < id);
        self.composition
            .get(index)
            .filter(|input| input.record == id)
            .copied()
    }

    pub(crate) fn clock_adjustment(&self, id: FrameId) -> Option<&ClockAdjustment> {
        let index = self.adjustments.partition_point(|clock| clock.record < id);
        self.adjustments
            .get(index)
            .filter(|clock| clock.record == id)
    }
}

/// Decoder state shared by file indexing and an HTTP-FLV capture's append-only draft.
/// Each indexer belongs to a single stream. Pass the absolute start of the tag header.
#[derive(Debug, Default)]
pub struct FlvTagIndexer {
    video_track_idx: Option<usize>,
    video_ended: bool,
    audio: audio::AudioIndex,
    script_track_idx: Option<usize>,
    current_gop_index: u32,
    video: video::Track,
}

enum TagDamage {
    Truncated { declared: usize },
    Malformed { code: &'static str },
}

impl FlvTagIndexer {
    /// Append a complete tag and return its parsed kind for reconstruction of the file header.
    pub fn push_tag(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &Bytes,
        offset: usize,
    ) -> AnalyzerResult<FLVTagType> {
        let tag = FLVTag::decode_exact(bytes.clone()).ctx(AnalyzerError::InvalidRecord, |err| {
            frame!("analyzer.flv_tag", offset, bytes = bytes.len()).with_reason(err.diagnostic())
        })?;
        if bytes.len() != FLVTagHeader::LEN + tag.tag_header.data_size as usize {
            return Err(AnalyzerError::InvalidRange(
                "FLV tag size mismatch".to_owned(),
            ));
        }
        let end = offset
            .checked_add(bytes.len())
            .ok_or_else(|| AnalyzerError::InvalidRange("FLV tag offset overflow".to_owned()))?;
        let kind = tag.tag_header.tag_type;
        process_decoded_flv_tag(tag, bytes, offset..end, draft, self);
        Ok(kind)
    }

    /// A fixed tag header identifies the track class and timestamp. Without
    /// a readable body it cannot identify a picture dependency or audio unit.
    fn push_damaged(
        &mut self,
        draft: &mut IngestDraft,
        header: &FLVTagHeader,
        range: Range<usize>,
        damage: TagDamage,
    ) {
        let track_id = match header.tag_type {
            FLVTagType::Video => {
                self.video.invalidate();
                ensure_track(
                    &mut draft.tracks,
                    &mut self.video_track_idx,
                    TrackKind::Video,
                    CodecKind::Unknown("Unidentified FLV video".to_owned()),
                    "Video Track #0",
                )
            }
            FLVTagType::Audio => ensure_track(
                &mut draft.tracks,
                &mut self.audio.track,
                TrackKind::Audio,
                CodecKind::Unknown("Unidentified FLV audio".to_owned()),
                "Audio (unknown)",
            ),
            FLVTagType::Script => ensure_track(
                &mut draft.tracks,
                &mut self.script_track_idx,
                TrackKind::Script,
                CodecKind::Unknown("AMF0".to_owned()),
                "Script / Metadata",
            ),
        };
        let (failure, summary) = match damage {
            TagDamage::Truncated { declared } => (
                "Truncated",
                format!(
                    "Truncated FLV {:?} tag (declared {declared}B, got {}B)",
                    header.tag_type,
                    range.len()
                ),
            ),
            TagDamage::Malformed { code } => (
                "Malformed",
                format!(
                    "Corrupted {:?} tag at byte {} ({code})",
                    header.tag_type, range.start
                ),
            ),
        };
        let dts_ms = i64::from(header.signed_timestamp_ms());
        let frame_id = FrameId(draft.frames.len() as u32);
        let packet_id = PacketId(draft.packets.len() as u32);
        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: dts_ms.saturating_mul(1000),
            protocol: "FLV-Tag".to_owned(),
            seq: Some(packet_id.0),
            byte_range: range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: crate::targets::FLV_TAG,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind: match header.tag_type {
                FLVTagType::Audio | FLVTagType::Video => FrameKind::Unit,
                FLVTagType::Script => FrameKind::Script,
            },
            codec: CodecKind::Unknown(failure.to_owned()),
            dts_ms,
            pts_ms: dts_ms,
            cts_ms: 0,
            duration_ms: None,
            payload_range: range.start + FLVTagHeader::LEN..range.end,
            byte_range: range,
            gop_index: self.current_gop_index,
            sub_units: Vec::new(),
            packet_ids: vec![packet_id],
            is_corrupted: true,
            is_error_propagated: false,
            summary,
        });
    }
}

pub fn ingest_flv(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    read_tags(source, |_, _| Ok(()))
}

fn structure_issue(
    draft: &mut IngestDraft,
    range: Range<usize>,
    target: crate::InspectTarget,
    problem: ContainerProblem,
    code: &str,
    title: &str,
) {
    let detail = match problem {
        ContainerProblem::ValueMismatch { expected, actual } => {
            format!(
                "At byte {} the back-pointer is {actual} B, expected {expected} B",
                range.start
            )
        }
        ContainerProblem::Truncated { required_bytes } => {
            format!(
                "At byte {} received {} of {required_bytes} required bytes",
                range.start,
                range.len()
            )
        }
        ContainerProblem::Invalid => format!("Invalid header at byte {}", range.start),
    };
    let issues = &mut draft.container_configs.issues;
    issues.push(DiagnosticIssue {
        evidence: Some(DiagnosticEvidence::Container {
            target,
            start: range.start,
            end: range.end,
            problem,
        }),
        id: DiagnosticId(issues.len() as u32),
        code: code.to_owned(),
        severity: DiagnosticSeverity::Error,
        title: title.to_owned(),
        detail,
        frame_id: None,
        packet_id: None,
        timestamp_ms: None,
        measured_ms: None,
        threshold_ms: None,
    });
}

/// A back-pointer describes the previous record. Never use its value to
/// choose the next boundary or mark the preceding media as corrupted.
fn check_pointer(draft: &mut IngestDraft, start: usize, end: RecordEnd) {
    let (available, problem, code, title) = match end {
        RecordEnd::IncompleteContent | RecordEnd::Complete => return,
        RecordEnd::IncompletePointer { available } => (
            available,
            ContainerProblem::Truncated {
                required_bytes: PreviousTagSize::LEN,
            },
            "FLV_TRUNCATED_PREVIOUS_TAG_SIZE",
            "Truncated FLV PreviousTagSize",
        ),
        RecordEnd::Mismatch { expected, actual } => (
            PreviousTagSize::LEN,
            ContainerProblem::ValueMismatch { expected, actual },
            "FLV_PREVIOUS_TAG_SIZE_MISMATCH",
            "Incorrect FLV PreviousTagSize",
        ),
    };
    structure_issue(
        draft,
        start..start + available,
        crate::targets::FLV_PREVIOUS_TAG_SIZE,
        problem,
        code,
        title,
    );
}

pub(crate) fn read_tags(
    source: &ByteSource,
    mut checkpoint: impl FnMut(usize, &mut IngestDraft) -> AnalyzerResult<()>,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    let preamble = match file::preamble(bytes) {
        Err(FLVError::InvalidDataOffset(offset)) => {
            return Err(AnalyzerError::InvalidDataOffset {
                offset: offset as usize,
                bytes: bytes.len(),
            });
        }
        result => result.ctx(AnalyzerError::RecordingHeader, |error| {
            frame!("analyzer.flv_header", format = "FLV", bytes = bytes.len())
                .with_reason(error.diagnostic())
        })?,
    }
    .ok_or(AnalyzerError::ShortHeader {
        format: "FLV",
        needed: FLVHeader::LEN,
        available: bytes.len(),
    })?;
    if preamble.end == RecordEnd::IncompleteContent {
        return Err(AnalyzerError::InvalidDataOffset {
            offset: preamble.content_len,
            bytes: bytes.len(),
        });
    }
    let mut draft = IngestDraft {
        container_header_range: Some(0..preamble.content_len),
        ..Default::default()
    };
    check_pointer(&mut draft, preamble.content_len, preamble.end);
    let mut indexer = FlvTagIndexer::default();
    let mut offset = preamble.wire_len();

    while offset < bytes.len() {
        checkpoint(offset, &mut draft)?;
        let tag_start = offset;
        let record = match file::tag(&bytes[offset..]) {
            Ok(Some(record)) => record,
            Ok(None) => {
                structure_issue(
                    &mut draft,
                    offset..bytes.len(),
                    crate::targets::FLV_TAG,
                    ContainerProblem::Truncated {
                        required_bytes: FLVTagHeader::LEN,
                    },
                    "FLV_TRUNCATED_TAG_HEADER",
                    "Truncated FLV tag header",
                );
                break;
            }
            Err(error) => {
                // The next record boundary is unknown. Leave the suffix raw.
                structure_issue(
                    &mut draft,
                    offset..offset + FLVTagHeader::LEN,
                    crate::targets::FLV_TAG,
                    ContainerProblem::Invalid,
                    "FLV_INVALID_TAG_HEADER",
                    &format!(
                        "Invalid FLV tag header ({})",
                        error.diagnostic_or("flv.header").code()
                    ),
                );
                break;
            }
        };
        let clamped_end = tag_start + record.content_len.min(bytes.len() - tag_start);
        let tag_range = tag_start..clamped_end;
        let header = &record.prefix.header;
        if record.end == RecordEnd::IncompleteContent {
            indexer.push_damaged(
                &mut draft,
                header,
                tag_range,
                TagDamage::Truncated {
                    declared: record.content_len,
                },
            );
            break;
        }
        let tag_bytes = source.slice_bytes(tag_range.clone())?;
        if let Err(error) = indexer.push_tag(&mut draft, &tag_bytes, tag_start) {
            indexer.push_damaged(
                &mut draft,
                header,
                tag_range,
                TagDamage::Malformed {
                    code: error.diagnostic_or("flv.tag").code(),
                },
            );
        }

        check_pointer(&mut draft, clamped_end, record.end);
        offset = tag_start + record.wire_len().min(bytes.len() - tag_start);
    }

    Ok(draft)
}

fn process_decoded_flv_tag(
    tag: FLVTag,
    tag_bytes: &Bytes,
    tag_range: Range<usize>,
    draft: &mut IngestDraft,
    indexer: &mut FlvTagIndexer,
) {
    let FlvTagIndexer {
        video_track_idx,
        video_ended,
        audio,
        script_track_idx,
        current_gop_index,
        video,
    } = indexer;
    let frame_id = FrameId(draft.frames.len() as u32);
    let packet_id = PacketId(draft.packets.len() as u32);
    let dts_ms = i64::from(tag.tag_header.signed_timestamp_ms());
    let base_ptr = tag_bytes.as_ptr() as usize;
    let body_start_default = tag_range.start + FLVTagHeader::LEN;

    match &tag.body_with_filter.body {
        FLVTagBody::Video { header, body } => {
            let VideoClassification {
                codec,
                kind: mut frame_kind,
                composition,
                is_seq_hdr,
                mut summary,
            } = classify_video_header(header, draft.container_configs.video);
            // Even an empty sequence header declares a codec. Commands and
            // opaque payloads do not establish a new elementary stream.
            let carries_video = (is_seq_hdr || !body.is_empty())
                && frame_kind != FrameKind::Signaling
                && !tag.tag_header.filter_enabled;
            let mut config = draft.container_configs.flv.current();
            let changed_codec = video_track_idx
                .and_then(|i| draft.tracks[i].codec.id())
                .zip(codec.id())
                .is_some_and(|(previous, next)| previous != next);
            if carries_video && (*video_ended || changed_codec) {
                // End markers still belong to the old sequence. Start one new
                // track on the next configuration or payload, even with the
                // same codec, leaving the old references and configuration intact.
                *video_ended = false;
                *video_track_idx = None;
                *current_gop_index = 0;
                *video = video::Track::default();
                config = FlvConfig {
                    audio_mapping: config.audio_mapping,
                    ..FlvConfig::default()
                };
            }
            let track_id = ensure_track(
                &mut draft.tracks,
                video_track_idx,
                TrackKind::Video,
                codec.clone(),
                &format!("Video ({})", codec.short_name()),
            );

            // A command can precede the first tag carrying a FourCC.
            let track = &mut draft.tracks[track_id.0 as usize];
            if matches!(track.codec, CodecKind::Unknown(_))
                && !matches!(codec, CodecKind::Unknown(_))
            {
                track.codec = codec.clone();
                track.label = format!("Video ({})", codec.short_name());
            }

            let payload_range = subslice_file_range(tag_range.start, base_ptr, body, tag_range.end);
            let mut sub_unit_ids = Vec::new();
            let mut frame_corrupted = false;

            if frame_kind == FrameKind::Signaling && !tag.tag_header.filter_enabled {
                // Command tags can carry the same packet type bits. They
                // neither end a sequence nor identify skippable metadata.
                let signal = match header {
                    VideoTagHeader::Legacy(h) if h.video_command.is_none() => {
                        h.avc_packet_type.map(VideoPacketType::from)
                    }
                    VideoTagHeader::Enhanced(h)
                        if h.track_type.is_none() && h.tracks.len() == 1 =>
                    {
                        Some(h.packet_type)
                    }
                    _ => None,
                };
                match signal {
                    Some(VideoPacketType::Metadata) => {
                        draft.container_configs.video_metadata.insert(frame_id);
                    }
                    Some(VideoPacketType::SequenceEnd) if track.codec == codec => {
                        *video_ended = true;
                    }
                    _ => {}
                }
            }

            if carries_video {
                let binding = draft.container_configs.video.get(&codec);
                let result = video.index(
                    binding,
                    video::Packet {
                        bytes: body.clone(),
                        start: payload_range.start,
                        id: frame_id,
                        kind: frame_kind,
                        framing: video::Framing::Sample(
                            binding.and_then(|b| config.nalu_length_size(b.common?)),
                        ),
                        truncated: false,
                        units: &mut draft.sub_units,
                        children: &mut sub_unit_ids,
                    },
                );
                frame_kind = result.kind;
                frame_corrupted = result.damaged;
                if let Some(read) = result.prefix
                    && let Some(slot) = binding.and_then(|b| config.length_state(b.common?))
                {
                    let framing = draft.container_configs.framing.get_or_insert_default();
                    match read {
                        video::PrefixRead::Declaration { field, width } => {
                            // A rejected configuration can invalidate decoder state
                            // without changing the length used for subsequent samples.
                            let accepted = width.filter(|_| is_seq_hdr && !frame_corrupted);
                            framing.widths.declare(frame_id, field, slot, accepted);
                        }
                        video::PrefixRead::Sample { field, failures } => {
                            framing.record_sample(frame_id, field, *slot, failures);
                            // Only a complete NAL sample can overrule a tag's
                            // seek hint. Never infer a restart from a damaged
                            // prefix, an auxiliary layer or a later slice.
                            let declared = match header {
                                VideoTagHeader::Legacy(h) => h.frame_type,
                                VideoTagHeader::Enhanced(h) => h.frame_type,
                            };
                            let access = if frame_corrupted {
                                None
                            } else if codec == crate::codecs::AVC {
                                video::avc_picture_access(
                                    body,
                                    payload_range.start,
                                    &draft.sub_units,
                                    &sub_unit_ids,
                                )
                                .map(|p| FlvPictureAccess {
                                    declared,
                                    first_vcl: p.first_vcl,
                                    restart: p.restart,
                                })
                            } else {
                                result
                                    .hevc_base_vcl
                                    .map(|(first_vcl, ty)| FlvPictureAccess {
                                        declared,
                                        first_vcl,
                                        restart: ty.is_random_access().then_some(first_vcl),
                                    })
                            };
                            let key = access.is_some_and(|p| p.restart.is_some());
                            if key {
                                frame_kind = FrameKind::VideoKey;
                                summary.push_str(" · random access");
                            } else if frame_kind == FrameKind::VideoKey {
                                frame_kind = FrameKind::VideoDelta;
                            }
                            if let Some(access) = access {
                                access.record(draft, frame_id, packet_id, dts_ms);
                            }
                        }
                    }
                }
                if is_seq_hdr && !frame_corrupted && binding.is_some() {
                    let track = &mut draft.tracks[track_id.0 as usize];
                    if let Some((w, h)) = result.dimensions {
                        track.width = Some(w);
                        track.height = Some(h);
                    }
                    track.decoder_config = Some(body.clone());
                }
                if is_seq_hdr && body.is_empty() && frame_corrupted {
                    summary.push_str(" (missing decoder configuration)");
                }
                draft.container_configs.flv.record(tag_range.start, config);
            }

            if frame_kind == FrameKind::VideoKey {
                if frame_corrupted || tag.tag_header.filter_enabled || body.is_empty() {
                    frame_kind = FrameKind::VideoDelta;
                } else {
                    *current_gop_index = current_gop_index.saturating_add(1);
                }
            }
            let cts_ms = composition.map_or(0, |(field, value)| {
                if matches!(frame_kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
                    // Both single-track grammars take the remaining payload
                    // immediately after this field, including after modifiers.
                    draft
                        .container_configs
                        .flv
                        .composition
                        .push(CompositionInput {
                            record: frame_id,
                            track: track_id,
                            field,
                            media_end: payload_range.start,
                        });
                }
                i64::from(value)
            });
            let pts_ms = dts_ms + cts_ms;
            draft.packets.push(PacketRecord {
                id: packet_id,
                index: draft.packets.len(),
                arrival_us: dts_ms.saturating_mul(1000),
                protocol: "FLV-Video".to_owned(),
                seq: Some(draft.packets.len() as u32),
                byte_range: tag_range.clone(),
                frame_id: Some(frame_id),
                extra_frame_ids: Vec::new(),
                inspect_target: crate::targets::FLV_TAG,
                summary: summary.clone(),
            });
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: frame_kind,
                codec,
                dts_ms,
                pts_ms,
                cts_ms,
                duration_ms: None,
                byte_range: tag_range,
                payload_range,
                gop_index: *current_gop_index,
                sub_units: sub_unit_ids,
                packet_ids: vec![packet_id],
                is_corrupted: frame_corrupted,
                is_error_propagated: false,
                summary,
            });
        }
        FLVTagBody::Audio { .. } => {
            audio.push(tag, tag_bytes, tag_range, draft, *current_gop_index);
        }
        FLVTagBody::Script { value } => {
            let track_id = ensure_track(
                &mut draft.tracks,
                script_track_idx,
                TrackKind::Script,
                CodecKind::Unknown("AMF0".to_owned()),
                "Script / Metadata",
            );
            let event_name = value
                .first()
                .map(|v| format!("{v:?}"))
                .unwrap_or_else(|| "ScriptData".to_owned());
            let summary = format!("Script {event_name}");

            draft.packets.push(PacketRecord {
                id: packet_id,
                index: draft.packets.len(),
                arrival_us: dts_ms.saturating_mul(1000),
                protocol: "FLV-Script".to_owned(),
                seq: Some(draft.packets.len() as u32),
                byte_range: tag_range.clone(),
                frame_id: Some(frame_id),
                extra_frame_ids: Vec::new(),
                inspect_target: crate::targets::FLV_TAG,
                summary: summary.clone(),
            });
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: FrameKind::Script,
                codec: CodecKind::Unknown("AMF0".to_owned()),
                dts_ms,
                pts_ms: dts_ms,
                cts_ms: 0,
                duration_ms: None,
                payload_range: body_start_default.min(tag_range.end)..tag_range.end,
                byte_range: tag_range,
                gop_index: *current_gop_index,
                sub_units: Vec::new(),
                packet_ids: vec![packet_id],
                is_corrupted: false,
                is_error_propagated: false,
                summary,
            });
        }
    }
}

fn ensure_track(
    tracks: &mut Vec<MediaTrack>,
    slot: &mut Option<usize>,
    kind: TrackKind,
    codec: CodecKind,
    label: &str,
) -> TrackId {
    if let Some(idx) = *slot {
        return tracks[idx].id;
    }
    let idx = tracks.len();
    let id = TrackId(idx as u32);
    tracks.push(MediaTrack {
        id,
        kind,
        codec,
        label: label.to_owned(),
        timescale: 1000,
        decoder_config: None,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        source_track_id: None,
        init_packet: None,
        container_info: None,
    });
    *slot = Some(idx);
    id
}

fn subslice_file_range(
    tag_file_start: usize,
    tag_base_ptr: usize,
    sub: &Bytes,
    fallback_start: usize,
) -> Range<usize> {
    if sub.is_empty() {
        return fallback_start..fallback_start;
    }
    let sub_ptr = sub.as_ptr() as usize;
    if sub_ptr >= tag_base_ptr {
        let start = tag_file_start + (sub_ptr - tag_base_ptr);
        start..(start + sub.len())
    } else {
        fallback_start..fallback_start
    }
}

pub(crate) struct VideoClassification {
    pub(crate) codec: CodecKind,
    pub(crate) kind: FrameKind,
    composition: Option<(FieldSpec, i32)>,
    pub(crate) is_seq_hdr: bool,
    summary: String,
}

pub(crate) fn classify_video_header(
    header: &VideoTagHeader,
    bindings: video::Bindings,
) -> VideoClassification {
    match header {
        VideoTagHeader::Legacy(leg) => {
            let codec = match leg.codec_id {
                CodecID::AVC => bindings.identify(VideoCodecCommon::AVC),
                CodecID::HEVC => bindings.identify(VideoCodecCommon::HEVC),
                CodecID::AV1 => bindings.identify(VideoCodecCommon::AV1),
                other => CodecKind::Unknown(format!("{other:?}")),
            };
            let composition = leg
                .composition_time
                .map(|value| (LegacyVideoTagHeader::F.composition_time, value));
            // Legacy AVC seek commands can carry a zero packet type too.
            if let Some(command) = leg.video_command {
                return VideoClassification {
                    codec,
                    kind: FrameKind::Signaling,
                    composition,
                    is_seq_hdr: false,
                    summary: format!("Video Command {command:?}"),
                };
            }
            let is_seq_hdr = matches!(leg.avc_packet_type, Some(AVCPacketType::SequenceHeader));
            let kind = if is_seq_hdr {
                FrameKind::Config
            } else if matches!(leg.avc_packet_type, Some(AVCPacketType::EndOfSequence)) {
                FrameKind::Signaling
            } else if leg.frame_type == FrameTypeFLV::KeyFrame {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            };
            let summary = match leg.avc_packet_type {
                Some(AVCPacketType::SequenceHeader) => {
                    format!("{} Sequence Header", codec.short_name())
                }
                Some(AVCPacketType::EndOfSequence) => {
                    format!("{} End of Sequence", codec.short_name())
                }
                _ if kind == FrameKind::VideoKey => {
                    format!("{} Coded Frame (FLV keyframe flag)", codec.short_name())
                }
                _ => format!("{} Coded Frame", codec.short_name()),
            };
            VideoClassification {
                codec,
                kind,
                composition,
                is_seq_hdr,
                summary,
            }
        }
        VideoTagHeader::Enhanced(ex) => {
            let track_info = (ex.track_type.is_none() && ex.tracks.len() == 1)
                .then(|| ex.tracks.values().next())
                .flatten();
            let codec = match track_info.map(|t| t.codec) {
                Some(VideoFourCC::AVC) => bindings.identify(VideoCodecCommon::AVC),
                Some(VideoFourCC::HEVC) => bindings.identify(VideoCodecCommon::HEVC),
                Some(VideoFourCC::AV1) => bindings.identify(VideoCodecCommon::AV1),
                Some(VideoFourCC::VP8) => bindings.identify(VideoCodecCommon::VP8),
                Some(VideoFourCC::VP9) => bindings.identify(VideoCodecCommon::VP9),
                None => CodecKind::Unknown("Enhanced".to_owned()),
            };
            let composition = track_info
                .and_then(|t| t.composition_time)
                .map(|value| (VideoTrackInfo::F.composition_time, value));
            // A seek command uses the same low nibble as SequenceStart.
            let is_seq_hdr = ex.frame_type != FrameTypeFLV::CommandFrame
                && ex.packet_type == VideoPacketType::SequenceStart;
            let kind = if is_seq_hdr {
                FrameKind::Config
            } else if !matches!(
                ex.packet_type,
                VideoPacketType::CodedFrames | VideoPacketType::CodedFramesX
            ) || ex.frame_type == FrameTypeFLV::CommandFrame
            {
                FrameKind::Signaling
            } else if ex.frame_type == FrameTypeFLV::KeyFrame {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            };
            let summary = match ex.video_command {
                Some(command) => format!("Enhanced Video Command {command:?}"),
                None => format!("Enhanced {} {:?}", codec.short_name(), ex.packet_type),
            };
            VideoClassification {
                codec,
                kind,
                composition,
                is_seq_hdr,
                summary,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_opus::head::OpusHead;

    #[test]
    fn missing_video_header_cannot_identify_the_codec() {
        for length in [0, 1] {
            let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
            file.extend_from_slice(&[9, 0, 0, length, 0, 0, 0, 0, 0, 0, 0]);
            let draft = ingest_flv(&ByteSource::from_bytes("damaged.flv", file.into())).unwrap();
            assert_eq!(draft.tracks.len(), 1);
            assert_eq!(draft.tracks[0].kind, TrackKind::Video);
            assert!(matches!(draft.tracks[0].codec, CodecKind::Unknown(_)));
            assert!(draft.frames[0].is_corrupted);
            assert_eq!(draft.frames[0].kind, FrameKind::Unit);
        }
    }

    fn tag_bytes(kind: u8, parts: &[&[u8]]) -> Bytes {
        let size: usize = parts.iter().map(|p| p.len()).sum();
        assert!(size <= 0xff_ffff);
        let mut tag = vec![kind];
        tag.extend_from_slice(&(size as u32).to_be_bytes()[1..]);
        tag.extend_from_slice(&[0, 0, 22, 0, 0, 0, 0]);
        for part in parts {
            tag.extend_from_slice(part);
        }
        tag.into()
    }

    fn audio_tag(body: &[u8]) -> Bytes {
        tag_bytes(8, &[body])
    }

    fn video_file_and_capture(tags: &[Bytes]) -> crate::AnalysisSession {
        let mut file = b"FLV\x01\x05\0\0\0\x09\0\0\0\0".to_vec();
        let mut draft = IngestDraft {
            container_header_range: Some(0..9),
            ..Default::default()
        };
        let mut builder =
            crate::SessionBuilder::new(crate::formats::FLV, crate::SessionOrigin::Reconstructed);
        let mut indexer = FlvTagIndexer::default();
        let mut live = None;
        for tag in tags {
            indexer.push_tag(&mut draft, tag, file.len()).unwrap();
            file.extend_from_slice(tag);
            file.extend_from_slice(&(tag.len() as u32).to_be_bytes());
            live = Some(
                builder
                    .snapshot_appended(
                        ByteSource::from_bytes("capture", Bytes::copy_from_slice(&file)),
                        &mut draft,
                    )
                    .unwrap(),
            );
        }
        let live = live.unwrap();
        let local = crate::Inputs::from_bytes("change.flv", file.into(), None).unwrap();
        assert_eq!(live.tracks, local.tracks);
        assert_eq!(live.frames, local.frames);
        assert_eq!(live.packets, local.packets);
        assert_eq!(live.sub_units, local.sub_units);
        for frame in &local.frames {
            let offset = frame.byte_range.start;
            assert_eq!(live.flv_config_at(offset), local.flv_config_at(offset));
            assert_eq!(
                flv_picture_access(&live, frame.id),
                flv_picture_access(&local, frame.id)
            );
            assert_eq!(
                serde_json::to_value(live.framing_evidence(frame.id)).unwrap(),
                serde_json::to_value(local.framing_evidence(frame.id)).unwrap(),
            );
            let metadata = |s: &crate::AnalysisSession| {
                s.queries().container().unwrap().is_video_metadata(frame.id)
            };
            assert_eq!(metadata(&live), metadata(&local));
            let composition = |s: &crate::AnalysisSession| {
                s.queries().container().unwrap().composition_input(frame.id)
            };
            assert_eq!(composition(&live), composition(&local));
        }
        assert_eq!(
            live.presentation().samples(),
            local.presentation().samples()
        );
        assert_eq!(
            live.presentation().actions(),
            local.presentation().actions()
        );
        assert_eq!(
            live.presentation().displays(),
            local.presentation().displays()
        );
        local
    }

    #[test]
    fn nal_random_access_agrees_with_playback_even_when_the_tag_disagrees() {
        use flv_adapter::{FlvDemuxState, flv_tag_to_media_frames};

        let avc = [
            tag_bytes(9, &[b"\x17\x01\0\0\0\0\0\0\x04\x41\x9a\x24\x6c"]),
            tag_bytes(9, &[b"\x27\x01\0\0\0\0\0\0\x05\x65\x88\x84\0\x10"]),
        ];
        let hevc = [
            tag_bytes(9, &[b"\x93hvc1\0\0\0\x03\x02\x01\xc0"]),
            tag_bytes(9, &[b"\xa3hvc1\0\0\0\x03\x2a\x01\xa0"]),
        ];
        for tags in [avc, hevc] {
            let s = video_file_and_capture(&tags);
            let mut player = FlvDemuxState::default();
            for (i, tag) in tags.into_iter().enumerate() {
                let tag = FLVTag::decode_exact(tag).unwrap();
                let decoded = flv_tag_to_media_frames(tag, &mut player).unwrap();
                assert_eq!(decoded.len(), 1);
                let key = decoded[0].is_video_key_frame();
                assert_eq!(key, i == 1);
                let frame = &s.frames[i];
                assert_eq!(frame.kind == FrameKind::VideoKey, key, "{}", frame.summary);
                assert_eq!(frame.gop_index, i as u32);
                assert!(!frame.is_corrupted);
                let evidence = flv_picture_access(&s, frame.id).unwrap();
                assert_eq!(evidence.declared == FrameTypeFLV::KeyFrame, !key);
                assert_eq!(evidence.first_vcl, frame.sub_units[0]);
                assert_eq!(evidence.restart, key.then_some(frame.sub_units[0]));
                assert!(
                    s.frame_diagnostics(frame.id)
                        .any(|d| d.code == "FLV_SYNC_CONFLICT")
                );
            }
        }
    }

    #[test]
    fn avc_recovery_binds_the_selected_sei_and_only_the_first_picture() {
        let aud = b"\0\0\0\x02\x09\xf0";
        let immediate = b"\0\0\0\x05\x06\x06\x01\xc4\x80";
        let gradual = b"\0\0\0\x06\x06\x06\x02\x1f\x10\x80";
        let non_idr = b"\0\0\0\x04\x41\x9a\x24\x6c";
        let idr = b"\0\0\0\x05\x65\x88\x84\0\x10";
        let key = b"\x17\x01\0\0\0";
        let delta = b"\x27\x01\0\0\0";
        let session = video_file_and_capture(&[
            tag_bytes(9, &[delta, aud, immediate, non_idr]),
            tag_bytes(9, &[key, gradual, non_idr]),
            tag_bytes(9, &[key, non_idr, immediate, idr]),
            tag_bytes(9, &[key, immediate, gradual, non_idr]),
            tag_bytes(9, &[key, immediate]),
            tag_bytes(9, &[key, idr, b"\0\0\0\x06\x41"]),
        ]);
        let first = &session.frames[0];
        let access = flv_picture_access(&session, first.id).unwrap();
        assert_eq!(access.first_vcl, first.sub_units[2]);
        assert_eq!(access.restart, Some(first.sub_units[1]));
        let sei = session.sub_unit(access.restart.unwrap()).unwrap();
        assert_eq!(
            session.source.slice_bytes(sei.byte_range.clone()).unwrap(),
            &immediate[4..]
        );
        assert_eq!(first.kind, FrameKind::VideoKey);
        for i in 1..=3 {
            let frame = &session.frames[i];
            let evidence = flv_picture_access(&session, frame.id).unwrap();
            assert_eq!(evidence.restart, None);
            assert_eq!(frame.kind, FrameKind::VideoDelta);
            assert_eq!(frame.gop_index, 1);
        }
        assert_eq!(
            flv_picture_access(&session, FrameId(2)).unwrap().first_vcl,
            session.frames[2].sub_units[0]
        );
        assert!(session.frames[5].is_corrupted);
        for i in [4, 5] {
            let frame = &session.frames[i];
            assert_ne!(frame.kind, FrameKind::VideoKey);
            assert!(flv_picture_access(&session, frame.id).is_none());
            assert!(
                !session
                    .frame_diagnostics(frame.id)
                    .any(|d| d.code == "FLV_SYNC_CONFLICT")
            );
        }
    }

    #[test]
    fn hevc_only_binds_a_complete_base_picture() {
        let enhancement = b"\0\0\0\x03\x26\x09\xa0"; // layer 1 IDR
        let base = b"\0\0\0\x03\x02\x01\xc0";
        let idr = b"\0\0\0\x03\x26\x01\xa0";
        let session = video_file_and_capture(&[
            tag_bytes(9, &[b"\x93hvc1", enhancement, base]),
            tag_bytes(9, &[b"\xa3hvc1", enhancement, idr]),
            tag_bytes(9, &[b"\x93hvc1", enhancement]),
            tag_bytes(9, &[b"\x93hvc1", idr, b"\0\0\0\x02\x02\0"]),
        ]);
        for i in [0, 1] {
            let frame = &session.frames[i];
            let access = flv_picture_access(&session, frame.id).unwrap();
            assert_eq!(access.first_vcl, frame.sub_units[1]);
            assert_eq!(access.restart, (i == 1).then_some(frame.sub_units[1]));
        }
        assert_eq!(session.frames[2].kind, FrameKind::Unit);
        assert!(session.frames[3].is_corrupted);
        for i in [2, 3] {
            let frame = &session.frames[i];
            assert!(flv_picture_access(&session, frame.id).is_none());
            assert!(
                !session
                    .frame_diagnostics(frame.id)
                    .any(|d| d.code == "FLV_SYNC_CONFLICT")
            );
        }
    }

    #[test]
    fn framing_tracks_actual_reads_repeated_and_rejected_declarations() {
        use crate::SampleFraming;
        use analyzer_core::{
            EntityAnchor, EvidenceFields, EvidenceRole, FieldResolution, StateDecision, StateOrigin,
        };
        let mut avcc = [
            1, 0x42, 0, 0x1e, 0xff, 0xe1, 0, 8, 0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4, 1, 0, 4,
            0x68, 0xce, 0x3c, 0x80,
        ];
        let config = tag_bytes(9, &[b"\x17\0\0\0\0", &avcc]);
        let sample = tag_bytes(9, &[b"\x27\x01\0\0\0\0\0\0\x02\x09\xf0"]);
        avcc[4] = 0xfd;
        let session = video_file_and_capture(&[
            sample.clone(),
            config.clone(),
            sample.clone(),
            config,
            audio_tag(b"\xaf\0\x11\x88"),
            sample.clone(),
            tag_bytes(9, &[b"\x17\0\0\0\0\x01"]), // failed avcC
            sample,
            tag_bytes(9, &[b"\x17\0\0\0\0", &avcc]),
            tag_bytes(9, &[b"\x27\x01\0\0\0\0\x02\x09\xf0"]),
            tag_bytes(9, &[b"\x27\x01\0\0\0"]), // no payload, no prefix read
        ]);
        let history = &session.framing().unwrap().widths;
        let binding = |id| history.binding(FrameId(id)).unwrap();
        let change = |id| history.change(FrameId(id)).unwrap();
        let users = |id| {
            history
                .users(FrameId(id))
                .unwrap()
                .iter()
                .map(|id| id.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(binding(0).state, StateVersion::fallback(4));
        assert_eq!(change(1).decision, StateDecision::Declared);
        assert_eq!(change(3).decision, StateDecision::Repeated);
        assert_eq!(change(6).decision, StateDecision::Rejected);
        assert_eq!(change(8).decision, StateDecision::Replaced);
        // Inspecting a transition includes its direct predecessor. The failed
        // attempt at #6 did not replace #3, and #3's own history ends there.
        for (id, previous) in [(1, None), (3, Some(1)), (6, Some(3)), (8, Some(3))] {
            let evidence = EvidenceFields::new(&session, EntityAnchor::Frame(FrameId(id))).finish();
            let source = evidence
                .fields
                .iter()
                .find(|field| field.role == EvidenceRole::PreviousDeclaration);
            assert_eq!(source.map(|field| field.record.0), previous);
            assert_eq!(
                evidence
                    .input_records
                    .iter()
                    .map(|r| r.record.0)
                    .collect::<Vec<_>>(),
                previous.into_iter().chain([id]).collect::<Vec<_>>()
            );
            assert!(evidence.input_records.iter().all(|r| r.matches(&session)));
            assert_eq!(evidence.unresolved_fields(), usize::from(id == 6));
        }
        assert_eq!(
            binding(7).state.origin,
            StateOrigin::Declared { record: FrameId(3) }
        );
        assert_eq!(binding(7).state.last_attempt, Some(FrameId(6)));
        assert_eq!(binding(7).state.value, 4);
        let evidence = EvidenceFields::new(&session, EntityAnchor::Frame(FrameId(7))).finish();
        assert_eq!(
            evidence
                .input_records
                .iter()
                .map(|r| r.record.0)
                .collect::<Vec<_>>(),
            [3, 6, 7]
        );
        assert!(evidence.fields.iter().any(|f| f.record == FrameId(3)
            && f.role == EvidenceRole::Declaration
            && matches!(&f.resolution, FieldResolution::Observed(o) if o.value == Some(3))));
        assert!(evidence.fields.iter().any(|f| f.record == FrameId(6)
            && f.role == EvidenceRole::RejectedDeclaration
            && matches!(f.resolution, FieldResolution::Unavailable)));
        assert_eq!(evidence.unresolved_fields(), 1);
        assert_eq!(session.sample_nalu_length_size(FrameId(9)), Some(2));
        assert_eq!(
            binding(9).state.origin,
            StateOrigin::Declared { record: FrameId(8) }
        );
        assert_eq!(users(1), [2]);
        assert_eq!(users(3), [5, 7]);
        assert!(users(6).is_empty());
        assert_eq!(users(8), [9]);
        for absent in [1, 3, 4, 6, 8, 10] {
            assert!(history.binding(FrameId(absent)).is_none());
        }
        assert!(history.users(FrameId(2)).is_none());
        assert_eq!(
            change(1).field,
            codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord::F
                .length_size_minus_one
                .descriptor()
                .key
        );
        assert_eq!(
            binding(2).field,
            codec_h264::avcc::AvccNaluStream::F
                .nalu_length
                .descriptor()
                .key
        );
    }

    #[test]
    fn enhanced_hevc_binds_its_own_two_byte_prefix_without_requiring_a_decoder() {
        use analyzer_core::{EntityAnchor, EvidenceFields, EvidenceRole, FieldResolution};
        use codec_hevc::hvcc::{HevcDecoderConfigurationRecord, HvccNaluStream};

        // The hvcC header declares lengthSizeMinusOne = 1. A single PPS
        // array suffices for framing, even without a playable configuration.
        let hvcc = [
            1, 1, 0x40, 0, 0, 0, 0, 0, 0, 0, 0, 0, 90, 0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0, 0x0d,
            1, 0xa2, 0, 1, 0, 3, 0x44, 1, 0xc0,
        ];
        let session = video_file_and_capture(&[
            tag_bytes(9, &[b"\x90hvc1", &hvcc]),
            tag_bytes(9, &[b"\xa3hvc1", b"\0\x08\x26\x01\x0a"]),
        ]);
        let sample = FrameId(1);
        let bound = session.framing().unwrap().widths.resolve(sample).unwrap();
        assert_eq!(bound.binding.state.value, 2);
        assert_eq!(bound.declaration.unwrap().record, FrameId(0));
        let evidence = EvidenceFields::new(&session, EntityAnchor::Frame(sample)).finish();
        assert_eq!(evidence.unresolved_fields(), 0);
        for (role, field, expected) in [
            (
                EvidenceRole::Declaration,
                HevcDecoderConfigurationRecord::F.length_size,
                1,
            ),
            (
                EvidenceRole::PayloadLength,
                HvccNaluStream::F.nalu_length,
                8,
            ),
        ] {
            let entry = evidence.fields.iter().find(|f| f.role == role).unwrap();
            assert_eq!(entry.field, field.descriptor().key);
            assert!(
                matches!(&entry.resolution, FieldResolution::Observed(o) if o.value == Some(expected))
            );
        }
        let shortfall = session.payload_shortfall(sample).unwrap();
        assert_eq!(shortfall.prefix.media.len(), 2);
        assert_eq!(shortfall.lengths.available_bytes.value, 3);
        assert_eq!(shortfall.lengths.missing_bytes.value, 5);
    }

    #[test]
    fn evidence_rebinds_only_matching_media_and_ignores_foreign_views() {
        use analyzer_core::{
            EntityAnchor, EvidenceFields, EvidenceRole, FieldResolution, RecordFingerprint,
            inspect_lineage_node,
        };
        let bytes = crate::demo::build_demo_flv_bytes();
        let open = |data| crate::Inputs::from_bytes("same.flv", data, None).unwrap();
        let first = open(bytes.clone());
        let reopened = open(bytes.clone());
        let id = FrameId(11);
        let mut changed = bytes.to_vec();
        changed[first.frames[id.0 as usize].payload_range.start + 3] = 63;
        let other = open(Bytes::from(changed));
        let anchor = EntityAnchor::Frame(id);
        let lineage = other.resolve_lineage(anchor);
        let root = lineage
            .slots
            .iter()
            .flat_map(|slot| &slot.siblings)
            .find(|n| n.target == crate::targets::FLV_TAG)
            .unwrap();
        let foreign = inspect_lineage_node(&other, root).unwrap();
        let mut fields = EvidenceFields::new(&first, anchor);
        fields.observe(id, &foreign);
        let evidence = fields.finish();
        assert_ne!(first.snapshot_ref(), other.snapshot_ref());
        assert!(foreign.damaged_length(&first, id).is_none());
        assert_eq!(evidence.input_records.len(), 2);
        let saved = serde_json::to_vec(&evidence.input_records).unwrap();
        let restored: Vec<RecordFingerprint> = serde_json::from_slice(&saved).unwrap();
        assert_eq!(restored, evidence.input_records);
        assert!(restored.iter().all(|input| input.matches(&reopened)));
        assert!(restored[0].matches(&other));
        assert!(!restored[1].matches(&other));
        let length = evidence
            .fields
            .iter()
            .find(|f| f.role == EvidenceRole::PayloadLength)
            .unwrap();
        assert!(matches!(&length.resolution, FieldResolution::Observed(o) if o.value == Some(64)));
    }

    #[test]
    fn framing_never_invents_a_value_for_a_short_prefix_or_loses_empty_units() {
        use analyzer_core::{
            EntityAnchor, EvidenceFields, EvidenceRole, FieldResolution, LengthFailure,
            MappingCoverage,
        };
        let header = b"\x27\x01\0\0\0";
        let session = video_file_and_capture(&[
            tag_bytes(9, &[header, b"\0\0\x01"]),
            tag_bytes(9, &[header, b"\0\0\0\x05"]),
            tag_bytes(9, &[header, b"\0\0\0\0\0\0\0\0\0\0\0\x03\x41"]),
        ]);
        let index = session.framing().unwrap();
        assert_eq!(
            index.failures(FrameId(0)).unwrap().terminal,
            Some(LengthFailure::IncompletePrefix {
                prefix: 0..3,
                expected: 4
            })
        );
        assert!(session.payload_shortfall(FrameId(0)).is_none());
        let evidence = EvidenceFields::new(&session, EntityAnchor::Frame(FrameId(0))).finish();
        let field = evidence
            .fields
            .iter()
            .find(|f| f.role == EvidenceRole::PayloadLength)
            .unwrap();
        assert!(
            matches!(&field.resolution, FieldResolution::Truncated(o) if o.value.is_none()),
            "{field:?}"
        );
        let empty = session.payload_shortfall(FrameId(1)).unwrap();
        assert_eq!(empty.lengths.available_bytes.value, 0);
        assert_eq!(empty.lengths.missing_bytes.value, 5);
        assert_eq!(empty.prefix.wire_coverage, MappingCoverage::Unavailable);
        assert!(empty.prefix.wire_rx.is_empty());
        let failure = index.failures(FrameId(2)).unwrap();
        assert_eq!(failure.first_empty, Some(0..4));
        assert_eq!(failure.empty_count, 2);
        let tail = session.payload_shortfall(FrameId(2)).unwrap();
        let start = session.frames[2].payload_range.start;
        assert_eq!(tail.prefix.media, start + 8..start + 12);
        assert_eq!(tail.lengths.declared_bytes.value, 3);
        assert_eq!(tail.lengths.available_bytes.value, 1);
        assert_eq!(tail.lengths.missing_bytes.value, 2);
    }

    #[test]
    fn only_the_selected_composition_field_has_a_clock() {
        use crate::{
            CompositionClock, EntityAnchor, FieldExplanation, FieldMeasurement,
            inspect_lineage_node,
        };

        let payload = b"\0\0\0\x02\x09\xf0";
        let multi = b"\xa6\x11avc1\x01\0\0\x05\0\0\0\x09\xf0\x02\0\0\x05\0\0";
        let session = video_file_and_capture(&[
            tag_bytes(9, &[b"\x27\x01\0\0\0", payload]),
            tag_bytes(9, &[multi, b"\x21\x09\xf0"]),
            tag_bytes(9, &[multi, b"\0\x09\xf0"]),
            tag_bytes(9, &[b"\xa6\x01avc1\x05\0\0\0", payload]),
            tag_bytes(9, &[b"\xa1avc1\xff\xff\xf4", payload]),
            tag_bytes(9, &[b"\xa1avc1\0\0\0", payload]),
            tag_bytes(9, &[b"\x27\x01\0\0\x21", payload]),
            tag_bytes(9, &[b"\xa7\x02\0\0\0\x01avc1\0\0\x0c", payload]),
        ]);
        for (i, (values, bound)) in [
            (&[0][..], true),
            (&[0, 33], false),
            (&[0, 0], false),
            (&[0], false),
            (&[-12], true),
            (&[0], true),
            (&[33], true),
            (&[12], true),
        ]
        .into_iter()
        .enumerate()
        {
            let frame = &session.frames[i];
            let selected = session
                .queries()
                .container()
                .unwrap()
                .composition_input(frame.id);
            assert_eq!(selected.is_some(), bound);
            let lineage = session.resolve_lineage(EntityAnchor::Frame(frame.id));
            let root = lineage
                .slots
                .iter()
                .flat_map(|slot| &slot.siblings)
                .find(|node| node.target == crate::targets::FLV_TAG)
                .unwrap();
            let view = inspect_lineage_node(&session, root).unwrap();
            let offsets = view
                .tree
                .nodes
                .iter()
                .filter_map(|node| {
                    let FieldMeasurement::CompositionOffsetMs(offset_ms) =
                        FieldExplanation::new(node).measurement?
                    else {
                        return None;
                    };
                    let clock = view.composition_clock(&session, frame.id, node.id);
                    if let Some(input) = selected {
                        assert_eq!(input.track, frame.track_id);
                        assert_eq!(input.field.descriptor().key, node.desc.key);
                        assert_eq!(
                            input.media_end,
                            frame.byte_range.start + node.span.byte_range().end
                        );
                    }
                    assert_eq!(
                        clock,
                        bound.then_some(CompositionClock {
                            dts_ms: 22,
                            offset_ms,
                            pts_ms: 22 + offset_ms,
                        }),
                        "record {i}"
                    );
                    Some(offset_ms)
                })
                .collect::<Vec<_>>();
            assert_eq!(offsets, values, "record {i}");
        }
    }

    #[test]
    fn signed_tag_times_agree_for_file_capture_and_truncated_video() {
        let mut tag = tag_bytes(9, &[b"\x17\x02\0\0\0"]).to_vec();
        tag[4..8].copy_from_slice(&[0xff, 0xff, 0xfe, 0xff]);
        let session = video_file_and_capture(&[Bytes::copy_from_slice(&tag)]);
        assert_eq!(session.frames[0].dts_ms, -2);
        let time = session.frame_time(session.frames[0].id).unwrap();
        assert_eq!(time.ticks, 0xffff_fffe);
        assert_eq!(time.micros(), -2_000);

        let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        file.extend_from_slice(&tag[..tag.len() - 1]);
        let draft = ingest_flv(&ByteSource::from_bytes("short.flv", file.into())).unwrap();
        assert!(draft.frames[0].is_corrupted);
        assert_eq!(draft.frames[0].dts_ms, -2);
    }

    #[test]
    fn enhanced_video_metadata_keeps_its_tag_and_never_includes_control_records() {
        let info = b"\x02\x00\x0bonColorInfo\x03\x00\x00\x09";
        let metadata = tag_bytes(9, &[b"\x94vp09", info]);
        let session = video_file_and_capture(&[
            tag_bytes(9, &[b"\x90vp09\x00\x1f\x82\x01\x01\x01\x00\x00"]),
            metadata.clone(),
            tag_bytes(9, &[b"\x92vp09"]),
            tag_bytes(9, &[b"\xd0\x00"]),
            tag_bytes(9, &[b"\x90vp09\xff"]),
        ]);
        let reader = session.queries().container().unwrap();
        let ids = session
            .frames
            .iter()
            .filter(|f| reader.is_video_metadata(f.id))
            .map(|f| f.id)
            .collect::<Vec<_>>();
        assert_eq!(ids, [FrameId(1)]);
        let record = &session.frames[1];
        assert_eq!(record.kind, FrameKind::Signaling);
        assert!(record.sub_units.is_empty());
        assert!(session.frames[4].is_corrupted);
        let stack = session.resolve_lineage(crate::EntityAnchor::Packet(record.packet_ids[0]));
        let view = crate::inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert_eq!(view.error_message, None);
        assert_eq!(view.raw_bytes, metadata);
    }

    fn first_ivf_frame(data: &'static [u8]) -> Bytes {
        use ivf_formats::{IvfFrame, IvfHeader};

        let (_, frames) = IvfHeader::decode_prefix(Bytes::from_static(data)).unwrap();
        IvfFrame::decode_prefix(frames).unwrap().0.payload
    }

    #[test]
    fn video_sequence_end_retires_the_slots_and_configuration_only_once() {
        use crate::presentation::MissingDependency;

        let vp9 = first_ivf_frame(include_bytes!("../../../decode/tests/vp9.ivf"));
        let key = tag_bytes(9, &[b"\x93vp09", &vp9]);
        let show = tag_bytes(9, &[b"\xa3vp09\x88"]);
        let end = tag_bytes(9, &[b"\x92vp09"]);
        let script = tag_bytes(18, &[b"\x02\0\x01x"]);
        let s = video_file_and_capture(&[
            tag_bytes(9, &[b"\x90vp09\x00\x1f\x82\x01\x01\x01\x00\x00"]),
            key.clone(),
            audio_tag(b"\xaf\0\x11\x88"),
            script.clone(),
            tag_bytes(9, &[b"\xd2\x00"]), // StartSeek, despite the low nibble
            show.clone(),
            end.clone(),
            end,
            tag_bytes(9, &[b"\xd0\x01"]),
            show.clone(), // Cannot reach back through the end markers.
            key,
            show,
            audio_tag(b"\xaf\x01\x42"),
            script,
        ]);
        let graph = s.presentation();
        let track = |i: usize| s.frames[i].track_id;
        let displayed = |i| graph.displays_for_record(FrameId(i)).next().unwrap().target;
        assert_eq!(s.tracks.len(), 4);
        assert_eq!(track(1), track(5));
        assert_eq!(track(1), track(8));
        assert_eq!(displayed(5).unwrap(), displayed(1).unwrap());
        assert_ne!(track(9), track(1));
        assert_eq!(track(9), track(11));
        assert_eq!(displayed(9), Err(MissingDependency::EmptySlot(0)));
        assert_eq!(s.nearest_restart_before(FrameId(9)), None);
        assert!(s.frames[9].is_error_propagated);
        assert_eq!(s.nearest_restart_before(FrameId(11)), Some(FrameId(10)));
        assert_eq!(displayed(11).unwrap(), displayed(10).unwrap());
        assert_ne!(displayed(11), displayed(1));
        assert!(!s.frames[11].is_error_propagated);
        assert!(
            graph
                .sample_for_record(FrameId(1))
                .unwrap()
                .configuration
                .is_some()
        );
        assert!(
            graph
                .sample_for_record(FrameId(10))
                .unwrap()
                .configuration
                .is_none()
        );
        assert!(s.tracks[track(10).0 as usize].decoder_config.is_none());
        assert_eq!(track(2), track(12));
        assert_eq!(track(3), track(13));
    }

    #[test]
    fn legacy_video_sequence_end_drops_the_old_nal_width_and_parameter_sets() {
        use crate::{DecoderParameters, SampleFraming};

        let avcc = [
            1, 0x42, 0, 0x1e, 0xfd, 0xe1, 0, 8, 0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4, 1, 0, 4,
            0x68, 0xce, 0x3c, 0x80,
        ];
        let s = video_file_and_capture(&[
            tag_bytes(9, &[b"\x17\0\0\0\0", &avcc]),
            tag_bytes(9, &[b"\x57\0\x02\0\0\0"]), // AVC command, not an end
            tag_bytes(9, &[b"\x17\x01\0\0\0\0\x04\x65\xb8\x4a\x80"]),
            tag_bytes(9, &[b"\x17\x02\0\0\0"]),
            tag_bytes(9, &[b"\x17\x01\0\0\0\0\0\0\x04\x65\xb8\x4a\x80"]),
        ]);
        assert_eq!(s.tracks.len(), 2);
        assert_eq!(s.frames[0].track_id, s.frames[3].track_id);
        assert_ne!(s.frames[3].track_id, s.frames[4].track_id);
        assert_eq!(s.sample_nalu_length_size(FrameId(2)), Some(2));
        assert_eq!(s.sample_nalu_length_size(FrameId(4)), Some(4));
        for i in [2, 4] {
            let frame = &s.frames[i];
            let source = flv_picture_access(&s, frame.id).unwrap();
            assert_eq!(source.restart, Some(frame.sub_units[0]));
            assert_eq!(source.first_vcl, frame.sub_units[0]);
        }
        let history = &s.framing().unwrap().widths;
        assert_eq!(
            history.binding(FrameId(4)).unwrap().state,
            StateVersion::fallback(4)
        );
        assert_eq!(
            history
                .users(FrameId(0))
                .unwrap()
                .iter()
                .copied()
                .collect::<Vec<_>>(),
            [FrameId(2)]
        );
        assert!(s.avc_parameter_sets(s.frames[2].sub_units[0]).is_some());
        assert!(s.avc_parameter_sets(s.frames[4].sub_units[0]).is_none());
    }

    #[test]
    fn video_codec_switch_cannot_show_a_picture_from_a_previous_track() {
        use crate::presentation::MissingDependency;

        let vp9 = first_ivf_frame(include_bytes!("../../../decode/tests/vp9.ivf"));
        let vp8 = first_ivf_frame(include_bytes!("../../../decode/tests/vp8.ivf"));
        let session = video_file_and_capture(&[
            tag_bytes(9, &[b"\x93vp09", &vp9]),
            tag_bytes(9, &[b"\x93vp08", &vp8]),
            tag_bytes(9, &[b"\xa3vp09\x88"]), // show_existing_frame, slot 0
            tag_bytes(9, &[b"\xa3vp09", &[0x86, 0, 0x40, 0x90, 0x80]]),
        ]);
        let graph = session.presentation();
        assert_eq!(graph.pictures().len(), 3);
        assert_eq!(graph.displays().len(), 4);
        let format = |i: usize| crate::indexed_vp9_picture(&session, graph.pictures()[i].id);
        let old = format(0).unwrap();
        assert!(old.size.is_some() && old.color.is_some());
        assert!(format(1).is_none());
        let new = format(2).unwrap();
        assert!(new.size.is_none() && new.color.is_none());
        assert_eq!(
            graph.displays()[2].target,
            Err(MissingDependency::EmptySlot(0))
        );
        assert_eq!(session.tracks.len(), 3);
        for (i, codec) in [crate::codecs::VP9, crate::codecs::VP8, crate::codecs::VP9]
            .into_iter()
            .enumerate()
        {
            let frame = &session.frames[i];
            assert_eq!(session.tracks[i].codec, codec);
            assert_eq!(frame.track_id, session.tracks[i].id);
            assert_eq!(frame.gop_index, u32::from(i < 2));
            assert!(!frame.is_corrupted);
        }
        assert_eq!(session.nearest_restart_before(FrameId(2)), None);
    }

    #[test]
    fn video_codec_switch_preserves_old_avcc_and_resets_only_video_state() {
        use crate::{DecoderParameters, SampleFraming};

        // Baseline SPS/PPS 0. Replace the one-byte prefix with two bytes
        // before switching codecs. The final AVC tag has no sequence header.
        let mut avcc = [
            1, 0x42, 0, 0x1e, 0xfc, 0xe1, 0, 8, 0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4, 1, 0, 4,
            0x68, 0xce, 0x3c, 0x80,
        ];
        let initial = tag_bytes(9, &[b"\x17\0\0\0\0", &avcc]);
        avcc[4] = 0xfd;
        let vpcc = [0, 31, 0x82, 1, 1, 1, 0, 0];
        let script = tag_bytes(18, &[b"\x02\0\x01x"]);
        let session = video_file_and_capture(&[
            initial,
            tag_bytes(9, &[b"\x90avc1", &avcc]),
            tag_bytes(9, &[b"\x17\x01\0\0\0\0\x04\x65\xb8\x4a\x80"]),
            audio_tag(b"\xaf\0\x11\x88"),
            script.clone(),
            tag_bytes(9, &[b"\x90vp09", &vpcc]),
            tag_bytes(9, &[b"\x57\0\0\0\0\0"]), // legacy AVC seek command
            tag_bytes(9, &[b"\xd0\x01"]),       // Enhanced seek command without a FourCC
            tag_bytes(9, &[b"\x17\x01\0\0\0\0\0\0\x04\x65\xb8\x4a\x80"]),
            audio_tag(b"\xaf\x01\x42"),
            script,
        ]);
        let frames = &session.frames;
        assert_eq!(session.tracks.len(), 5);
        let track = |i: usize| &session.tracks[frames[i].track_id.0 as usize];
        assert_eq!(track(0), track(1));
        assert_eq!(track(1), track(2));
        assert_eq!(track(2).decoder_config.as_deref(), Some(avcc.as_slice()));
        assert!(track(2).width.is_some() && track(2).height.is_some());
        assert_eq!(track(5).codec, crate::codecs::VP9);
        assert_eq!(track(5).decoder_config.as_deref(), Some(vpcc.as_slice()));
        for i in [6, 7] {
            assert_eq!(frames[i].kind, FrameKind::Signaling);
            assert_eq!(track(i), track(5));
        }
        assert_eq!(track(8).codec, crate::codecs::AVC);
        assert_ne!(track(8).id, track(2).id);
        assert_eq!((track(8).width, track(8).height), (None, None));
        assert!(track(8).decoder_config.is_none());
        assert_eq!(session.sample_nalu_length_size(frames[2].id), Some(2));
        assert_eq!(session.sample_nalu_length_size(frames[8].id), Some(4));
        let configuration = |i: usize| {
            session
                .presentation()
                .sample_for_record(frames[i].id)
                .unwrap()
                .configuration
        };
        assert!(configuration(2).is_some());
        assert!(configuration(8).is_none());
        assert!(
            session
                .avc_parameter_sets(frames[2].sub_units[0])
                .and_then(|sets| sets.decoder_ebsp(0))
                .is_some()
        );
        assert!(session.avc_parameter_sets(frames[8].sub_units[0]).is_none());
        assert_eq!(track(9), track(3));
        assert_eq!(track(10), track(4));
        let mapping = |i: usize| {
            session
                .flv_config_at(frames[i].byte_range.start)
                .audio_mapping
        };
        assert!(mapping(3).is_some());
        assert_eq!(mapping(9), mapping(3));
    }

    #[test]
    fn aac_uses_only_the_asc_for_sample_rate_and_channels() {
        for (asc, rate, channels) in [
            (
                &[0x11, 0x80, 4, 0xc4, 0, 0, 0, 0][..],
                Some(48_000),
                Some(1),
            ),
            (&[0x11, 0xb8], Some(48_000), Some(8)),
            (&[0x11, 0x80, 4, 0xc0, 0, 0, 0, 0], Some(48_000), None),
            (&[0x16, 0x90], None, Some(2)), // Reserved sampling frequency index 13.
        ] {
            let header = audio_tag(&[b"\xaf\x00".as_slice(), asc].concat());
            let data = audio_tag(b"\xaf\x01\x42");
            let mut file = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
            for tag in [header, data] {
                file.extend_from_slice(&tag);
                file.extend_from_slice(&(tag.len() as u32).to_be_bytes());
            }
            let session = crate::Inputs::from_bytes("aac.flv", file.into(), None).unwrap();
            let track = &session.tracks[0];
            assert_eq!(track.channels, channels);
            assert_eq!(track.sample_rate, rate);
            assert_eq!(track.decoder_config.as_deref(), Some(asc));
            assert_eq!(session.frames[0].kind, FrameKind::Config);
            assert_eq!(session.frames[1].kind, FrameKind::Audio);
        }
    }

    #[test]
    fn aac_raw_and_empty_tags_preserve_the_last_known_format() {
        let mut draft = IngestDraft::default();
        let mut indexer = FlvTagIndexer::default();
        let mut offset = 13;
        for (body, expected) in [
            (b"\xaf\x01\x42".as_slice(), (None, None)),
            (b"\xaf\x00", (None, None)),
            (b"\xaf\x00\xf8", (None, None)),
            (b"\xaf\x00\x11\x88", (Some(48_000), Some(1))),
            (b"\xaf\x00", (Some(48_000), Some(1))),
            (b"\xaf\x01\x42", (Some(48_000), Some(1))),
        ] {
            let tag = audio_tag(body);
            indexer.push_tag(&mut draft, &tag, offset).unwrap();
            offset += tag.len() + 4;
            let track = &draft.tracks[0];
            assert_eq!((track.sample_rate, track.channels), expected);
        }
    }

    #[test]
    fn opus_head_and_modex_keep_exact_payloads_and_pcm_clock() {
        use wire_codec::WireEncode;
        let mut head = OpusHead::stereo_48k(312);
        head.input_sample_rate = std::num::NonZeroU32::new(16_000);
        let raw = head.encode_to_bytes().unwrap();
        let config = audio_tag(&[b"\x90Opus".as_slice(), &raw].concat());
        let payload = b"\xfc\xff\xfe";
        // 500,000 ns offset before the coded frame's FourCC.
        let data = audio_tag(&[b"\x97\x02\x07\xa1\x20\x01Opus".as_slice(), payload].concat());
        let mut file = b"FLV\x01\x04\0\0\0\x09\0\0\0\0".to_vec();
        for tag in [config, data] {
            file.extend_from_slice(&tag);
            file.extend_from_slice(&(tag.len() as u32).to_be_bytes());
        }
        let session = crate::Inputs::from_bytes("opus.flv", file.into(), None).unwrap();
        let track = &session.tracks[0];
        assert_eq!(track.sample_rate, Some(48_000));
        assert_eq!(track.channels, Some(2));
        assert_eq!(track.decoder_config.as_ref(), Some(&raw));
        assert_eq!(session.frames[0].kind, FrameKind::Config);
        assert_eq!(
            session
                .source
                .slice(session.frames[0].payload_range.clone())
                .unwrap(),
            raw.as_ref()
        );
        let frame = &session.frames[1];
        assert_eq!(frame.kind, FrameKind::Audio);
        assert_eq!(frame.codec, crate::codecs::OPUS);
        assert_eq!(
            session.source.slice(frame.payload_range.clone()).unwrap(),
            payload
        );
        assert_eq!(session.frame_time(frame.id).unwrap().micros(), 22_500);
        assert_eq!(frame.duration_ms, Some(20));
        for (frame, target, path, local) in [
            (
                &session.frames[0],
                crate::targets::OPUS_HEAD,
                "pre_skip",
                10..12,
            ),
            (frame, crate::targets::OPUS_PACKET, "config", 0..1),
            (frame, crate::targets::OPUS_PACKET, "frames", 1..3),
        ] {
            let unit = session.sub_unit(frame.sub_units[0]).unwrap();
            assert_eq!(unit.byte_range, frame.payload_range);
            assert_eq!(unit.inspect_target, target);
            let stack = session.resolve_lineage(crate::EntityAnchor::SubUnit(unit.id));
            for slot in &stack.slots {
                let node = slot.active_node().unwrap();
                let view = crate::inspect_lineage_node(&session, node).unwrap();
                assert_eq!(view.error_message, None);
                let delta = frame.payload_range.start - node.byte_range.start;
                let span = view.tree.find_by_path(path).unwrap().span;
                assert_eq!(span.byte_range(), delta + local.start..delta + local.end);
            }
        }
    }

    #[test]
    fn opus_multitrack_and_control_tags_do_not_become_single_stream_packets() {
        let mut draft = IngestDraft::default();
        let mut indexer = FlvTagIndexer::default();
        let mut offset = 13;
        for body in [
            b"\x91Opus\x80\xff\xfe".as_slice(),
            b"\x95\x01Opus\x05\xf8\xff\xfe", // OneTrack, ID 5
            b"\x95\x11Opus\x01\0\0\x03\xf8\xff\xfe\x02\0\0\x03\xfc\xff\xfe",
            b"\x92Opus",
            b"\x94Opus\0\x02",
            b"\x90Opusbad",
            b"\x91Opus\xff", // code 3 missing the count
        ] {
            let tag = audio_tag(body);
            indexer.push_tag(&mut draft, &tag, offset).unwrap();
            offset += tag.len() + 4;
        }
        assert_eq!(draft.packets.len(), 7);
        assert_eq!(draft.frames[0].codec, crate::codecs::OPUS);
        assert!(draft.frames[0].summary.contains("2.5ms"));
        assert_eq!(draft.frames[0].duration_ms, None);
        for i in [1, 2] {
            assert!(matches!(draft.frames[i].codec, CodecKind::Unknown(_)));
            assert_ne!(draft.frames[i].track_id, draft.frames[0].track_id);
            assert_eq!(draft.packets[i].byte_range, draft.frames[i].byte_range);
        }
        assert_eq!(draft.frames[3].kind, FrameKind::Signaling);
        assert_eq!(draft.frames[4].kind, FrameKind::Signaling);
        for i in 1..=4 {
            assert!(draft.frames[i].sub_units.is_empty());
        }
        assert!(draft.frames[5].is_corrupted);
        assert!(draft.frames[6].is_corrupted);
    }

    #[test]
    fn empty_nal_is_diagnosed_without_losing_the_following_slice() {
        let mut draft = IngestDraft::default();
        let mut indexer = FlvTagIndexer::default();
        let tag = Bytes::from_static(&[
            9, 0, 0, 15, 0, 0, 0, 0, 0, 0, 0, 0x17, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0x65, 0x88,
        ]);
        indexer.push_tag(&mut draft, &tag, 13).unwrap();
        assert!(draft.frames[0].is_corrupted);
        assert_eq!(draft.frames[0].sub_units.len(), 1);
        assert_eq!(draft.sub_units[0].byte_range, 37..39);
    }

    #[test]
    fn a_rejected_vp9_configuration_blocks_restart_until_replaced() {
        use crate::presentation::{ActionKind, MissingDependency, Restart};
        use ivf_formats::{IvfFrame, IvfHeader};

        let (_, frames) = IvfHeader::decode_prefix(Bytes::from_static(include_bytes!(
            "../../../decode/tests/vp9.ivf"
        )))
        .unwrap();
        let key = IvfFrame::decode_prefix(frames).unwrap().0.payload;
        let picture = tag_bytes(9, &[b"\x93vp09", &key]);
        let truncated = tag_bytes(9, &[b"\x90vp09\0"]);
        let valid = tag_bytes(9, &[b"\x90vp09", &[0, 31, 0x82, 1, 1, 1, 0, 0]]);
        let s = video_file_and_capture(&[
            truncated.clone(),
            picture.clone(),
            tag_bytes(9, &[b"\xa3vp09\x88"]),
            valid,
            picture.clone(),
            truncated,
            picture,
        ]);
        let graph = s.presentation();
        for id in [FrameId(1), FrameId(2), FrameId(6)] {
            assert_eq!(graph.restart(id), Restart::MissingConfiguration);
            let frame = s.frame(id).unwrap();
            assert!(!frame.is_corrupted);
            assert!(frame.is_error_propagated);
            let action = graph.actions_for_record(id).next().unwrap();
            assert_eq!(
                action.kind,
                ActionKind::Unresolved(MissingDependency::Configuration)
            );
            assert_eq!(action.units, frame.sub_units);
            assert_eq!(
                graph.displays_for_record(id).next().unwrap().target,
                Err(MissingDependency::Configuration)
            );
        }
        assert!(s.nearest_restart_before(FrameId(1)).is_none());
        assert_eq!(graph.restart(FrameId(4)), Restart::Candidate);
        assert_eq!(s.nearest_restart_before(FrameId(6)), Some(FrameId(4)));
        assert_eq!(graph.pictures().len(), 1);
        assert!(
            graph
                .displays_for_record(FrameId(4))
                .next()
                .unwrap()
                .target
                .is_ok()
        );
        let unit = s.sub_units_of(FrameId(1))[0];
        assert_eq!(s.source.slice_bytes(unit.byte_range.clone()).unwrap(), key);
        let original = crate::indexed_vp9_picture(&s, graph.pictures()[0].id).unwrap();
        assert!(original.size.is_some() && original.color.is_some());
    }

    #[test]
    fn vp9_replacing_a_valid_configuration_stops_inheritance_without_erasing_old_pictures() {
        let config = tag_bytes(9, &[b"\x90vp09", &[0, 31, 0x82, 1, 1, 1, 0, 0]]);
        let key = tag_bytes(
            9,
            &[
                b"\x93vp09",
                &[0x82, 0x49, 0x83, 0x42, 0x20, 0, 0xf0, 0, 0xf6, 0],
            ],
        );
        let inter = tag_bytes(9, &[b"\xa3vp09", &[0x86, 0, 0x40, 0x90, 0x80]]);
        let s = video_file_and_capture(&[config.clone(), key, inter.clone(), config, inter]);
        let format = |id| {
            let picture = s
                .presentation()
                .displays_for_record(FrameId(id))
                .next()
                .unwrap()
                .target
                .unwrap();
            crate::indexed_vp9_picture(&s, picture).unwrap()
        };
        assert!(format(1).size.is_some() && format(1).color.is_some());
        assert_eq!(format(2), format(1));
        assert!(format(4).size.is_none() && format(4).color.is_none());
    }

    #[test]
    fn enhanced_seek_commands_do_not_create_decoder_configs_or_mask_the_track_codec() {
        let mut draft = IngestDraft::default();
        let mut indexer = FlvTagIndexer::default();
        let mut offset = 13;
        for (command, name) in [(0, "StartSeek"), (1, "EndSeek")] {
            let bytes = Bytes::from(vec![9, 0, 0, 2, 0, 0, 1, 0, 0, 0, 0, 0xd0, command]);
            indexer.push_tag(&mut draft, &bytes, offset).unwrap();
            let frame = draft.frames.last().unwrap();
            assert_eq!(frame.kind, FrameKind::Signaling);
            assert!(frame.summary.contains(name));
            assert!(frame.sub_units.is_empty() && !frame.is_corrupted);
            assert_eq!(frame.gop_index, 0);
            offset += bytes.len() + 4;
        }
        let bytes = Bytes::from_static(&[9, 0, 0, 5, 0, 0, 1, 0, 0, 0, 0, 0x17, 2, 0, 0, 0]);
        indexer.push_tag(&mut draft, &bytes, offset).unwrap();
        assert_eq!(draft.tracks.len(), 1);
        assert_eq!(draft.tracks[0].codec, crate::codecs::AVC);
    }

    #[test]
    fn end_of_sequence_is_indexed_without_starting_a_gop() {
        let bytes = Bytes::from_static(&[
            9, 0, 0, 5, 0, 0, 1, 0, 0, 0, 0, // video tag header
            0x17, 2, 0, 0, 0, // keyframe bit set, AVC EndOfSequence
        ]);
        let mut draft = IngestDraft::default();
        let mut indexer = FlvTagIndexer::default();
        indexer.push_tag(&mut draft, &bytes, 13).unwrap();
        let frame = &draft.frames[0];
        assert_eq!(frame.kind, FrameKind::Signaling);
        assert_eq!(frame.gop_index, 0);
        assert_eq!(frame.byte_range, 13..29);
        assert_eq!(draft.packets[0].frame_id, Some(frame.id));
        assert_eq!(frame.packet_ids, [draft.packets[0].id]);
        assert!(frame.sub_units.is_empty());
        assert!(!frame.is_corrupted);
    }

    #[test]
    fn unreadable_bodies_cannot_supply_picture_dependencies_or_mask_a_later_delta() {
        let mut file = b"FLV\x01\x05\0\0\0\x09\0\0\0\0".to_vec();
        for tag in [
            audio_tag(b"\xaf"),
            tag_bytes(9, &[b"\x27\x01"]),
            tag_bytes(9, &[b"\x27\x01\0\0\0\0\0\0\x02\x41\x80"]),
        ] {
            file.extend_from_slice(&tag);
            file.extend_from_slice(&(tag.len() as u32).to_be_bytes());
        }
        let session = crate::Inputs::from_bytes("damaged.flv", file.into(), None).unwrap();
        assert_eq!(session.frames.len(), 3);
        for frame in session.frames.iter().take(2) {
            assert_eq!(frame.kind, FrameKind::Unit);
            assert!(frame.is_corrupted);
        }
        assert_eq!(session.frames[2].kind, FrameKind::VideoDelta);
        assert_eq!(
            session
                .diagnostics
                .iter()
                .filter(|issue| issue.code == "MISSING_DECODER_CONFIG")
                .map(|issue| issue.frame_id)
                .collect::<Vec<_>>(),
            [Some(FrameId(2))],
        );
    }

    #[test]
    fn each_truncation_distinguishes_structure_from_media_and_clean_eof() {
        use crate::{EntityAnchor, Inputs, inspect_lineage_node};
        let tag = tag_bytes(9, &[b"\x17\x02\0\0\0"]);
        let file = [
            b"FLV\x01\x01\0\0\0\x09\0\0\0\0".as_slice(),
            &tag,
            b"\0\0\0\x10",
        ]
        .concat();
        for n in 9..=file.len() {
            let s =
                Inputs::from_bytes("short.flv", Bytes::copy_from_slice(&file[..n]), None).unwrap();
            let issues: Vec<_> = s
                .diagnostics
                .iter()
                .filter(|d| d.severity == DiagnosticSeverity::Error)
                .collect();
            let (start, required, target) = match n {
                13 | 33 => {
                    assert!(issues.is_empty(), "{n}: {issues:?}");
                    continue;
                }
                9..=12 => (9, 4, crate::targets::FLV_PREVIOUS_TAG_SIZE),
                14..=23 => (13, 11, crate::targets::FLV_TAG),
                24..=28 => {
                    assert_eq!(issues.len(), 1, "cut {n}: {issues:?}");
                    assert_eq!(s.frames[0].kind, FrameKind::Unit);
                    assert_eq!(issues[0].code, "CORRUPTED_FRAME");
                    assert_eq!(issues[0].frame_id, Some(FrameId(0)));
                    assert!(s.frames[0].is_corrupted);
                    continue;
                }
                _ => (29, 4, crate::targets::FLV_PREVIOUS_TAG_SIZE),
            };
            assert_eq!(s.frames.len(), usize::from(n >= 29), "cut {n}");
            assert!(s.frames.iter().all(|f| !f.is_corrupted));
            assert_eq!(issues.len(), 1, "cut {n}");
            let issue = issues[0];
            assert_eq!(
                (issue.frame_id, issue.packet_id, issue.timestamp_ms),
                (None, None, None)
            );
            assert_eq!(
                issue.evidence,
                Some(DiagnosticEvidence::Container {
                    target,
                    start,
                    end: n,
                    problem: ContainerProblem::Truncated {
                        required_bytes: required
                    },
                })
            );
            let stack = s.resolve_lineage(EntityAnchor::Issue(issue.id));
            let node = stack.active_node().unwrap();
            assert_eq!(node.byte_range, start..n);
            let view = inspect_lineage_node(&s, node).unwrap();
            assert!(view.error_message.is_some(), "cut {n}");
            assert_eq!(view.raw_bytes, &file[start..n]);
            if n > start && required == 4 {
                let stack = s.resolve_lineage(s.media_byte_anchor(n - 1).unwrap());
                assert_eq!(stack.active_node().unwrap().target, target);
            }
        }
    }

    #[test]
    fn an_unknown_tag_header_ends_the_index_without_a_synthetic_track() {
        let bytes =
            Bytes::from_static(b"FLV\x01\x01\0\0\0\x09\0\0\0\0\x1f\0\0\0\0\0\0\0\0\0\0tail");
        let session = crate::Inputs::from_bytes("invalid.flv", bytes, None).unwrap();
        assert!(
            session.frames.is_empty() && session.packets.is_empty() && session.tracks.is_empty()
        );
        assert_eq!(session.diagnostics.len(), 1);
        assert_eq!(session.diagnostics[0].code, "FLV_INVALID_TAG_HEADER");
        assert!(session.diagnostics[0].title.contains("flv.tag_type"));
        assert!(matches!(
            session.diagnostics[0].evidence,
            Some(DiagnosticEvidence::Container {
                start: 13,
                end: 24,
                problem: ContainerProblem::Invalid,
                ..
            })
        ));
    }

    #[test]
    fn extended_header_round_trips_and_invalid_offsets_are_rejected() {
        use crate::{ExportRange, export_sample_bytes};

        let mut bytes = vec![
            b'F', b'L', b'V', 1, 1, 0, 0, 0, 12, 0xaa, 0xbb, 0xcc, // header + extension
            0, 0, 0, 0, // PreviousTagSize0
            9, 0, 0, 5, 0, 0, 1, 0, 0, 0, 0, 0x17, 2, 0, 0, 0, 0, 0, 0, 16,
        ];
        let session =
            crate::Inputs::from_bytes("extended.flv", bytes.clone().into(), None).unwrap();
        assert_eq!(session.container_header_range, Some(0..12));
        let stack = session.resolve_lineage(crate::EntityAnchor::ContainerHeader);
        let view = crate::inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        assert_eq!(
            view.tree
                .find_by_path("extension")
                .unwrap()
                .span
                .byte_range(),
            9..12
        );
        assert_eq!(
            session.media_byte_anchor(12),
            Some(crate::EntityAnchor::SourceBytes(12))
        );
        assert_eq!(session.frames[0].byte_range, 16..32);
        let export = |session: &crate::AnalysisSession| {
            export_sample_bytes(
                session,
                ExportRange {
                    start_frame: 0,
                    end_frame: 0,
                    snap_to_gop_idr: false,
                },
            )
            .unwrap()
        };
        assert_eq!(export(&session).as_ref(), &bytes);
        // Regenerate both pointers while copying the extension and tag verbatim.
        let mut damaged = bytes[..32].to_vec();
        damaged[15] = 7;
        let damaged = crate::Inputs::from_bytes("damaged.flv", damaged.into(), None).unwrap();
        assert_eq!(damaged.diagnostics.len(), 2);
        assert_eq!(export(&damaged).as_ref(), &bytes);
        // A complete extended header followed by three pointer bytes is
        // distinct from an offset outside the available header.
        bytes[8] = 33;
        let short = crate::Inputs::from_bytes("short.flv", bytes.clone().into(), None).unwrap();
        assert!(short.frames.is_empty());
        assert!(matches!(
            short.diagnostics[0].evidence,
            Some(DiagnosticEvidence::Container {
                start: 33,
                end: 36,
                problem: ContainerProblem::Truncated { required_bytes: 4 },
                ..
            })
        ));
        for len in [8, 37] {
            bytes[8] = len;
            assert!(crate::Inputs::from_bytes("invalid.flv", bytes.clone().into(), None).is_err());
        }
    }
}
