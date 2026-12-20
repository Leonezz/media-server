use crate::index::BuiltinSession;
use std::ops::Range;

use super::{av1::Av1Index, extract_avcc_ps_subunits, split_length_prefixed_sub_units, vp};
use codec_av1::av1c::Av1CodecConfigurationRecord;
use codec_h264::avc_decoder_configuration_record::AvcDecoderConfigurationRecord;
use codec_opus::{
    head::{OpusChannelMapping, OpusHead},
    packet::OpusPacketSummary,
};
use codec_vp8::vpcc::{VpCodec, VpCodecConfigurationRecord};
use flv_formats::{
    header::FLVHeader,
    tag::{
        FLVTag,
        audio_tag_header::{AudioTagHeader, SoundFormat},
        enhanced::{
            ex_audio::ex_audio_header::{AudioFourCC, AudioPacketType},
            ex_video::ex_video_header::{VideoFourCC, VideoPacketType},
        },
        flv_tag_body::FLVTagBody,
        flv_tag_header::{FLVTagHeader, FLVTagType},
        video_tag_header::{AVCPacketType, CodecID, FrameTypeFLV, VideoTagHeader},
    },
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnit,
        SubUnitId, TrackId, TrackKind,
    },
    source::ByteSource,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlvConfig {
    avcc_len_size: u8,
    hvcc_len_size: u8,
    pub opus_multistream: bool,
}

impl FlvConfig {
    pub(crate) fn nalu_length_size(&self, codec: &CodecKind) -> Option<u8> {
        match codec.id() {
            Some(crate::codecs::AVC_ID) => Some(self.avcc_len_size),
            Some(crate::codecs::HEVC_ID) => Some(self.hvcc_len_size),
            _ => None,
        }
    }
}

impl Default for FlvConfig {
    fn default() -> Self {
        Self {
            avcc_len_size: 4,
            hvcc_len_size: 4,
            opus_multistream: false,
        }
    }
}

/// Sparse changes in byte order. Lazy inspection must use the configuration
/// in effect at this tag, even after more sequence headers have arrived.
#[derive(Debug, Clone, Default)]
pub(crate) struct FlvConfigs(crate::SnapshotVec<(usize, FlvConfig)>);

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
        self.0.last().map(|(_, config)| *config).unwrap_or_default()
    }

    pub(crate) fn at(&self, offset: usize) -> FlvConfig {
        let end = self.0.partition_point(|(start, _)| *start <= offset);
        match end.checked_sub(1) {
            Some(index) => self.0[index].1,
            None => FlvConfig::default(),
        }
    }

    pub(crate) fn record(&mut self, start: usize, config: FlvConfig) {
        if config != self.current() {
            self.0.push((start, config));
        }
    }
}

/// Decoder state shared by file indexing and an HTTP-FLV capture's append-only draft.
/// Each indexer belongs to a single stream. Pass the absolute start of the tag header.
#[derive(Debug, Default)]
pub struct FlvTagIndexer {
    video_track_idx: Option<usize>,
    audio_track_idx: Option<usize>,
    multitrack_audio_idx: Option<usize>,
    script_track_idx: Option<usize>,
    current_gop_index: u32,
    av1: Av1Index,
    invalid_vp_config: bool,
}

impl FlvTagIndexer {
    /// Append one complete FLV tag, including its header, at its offset in the container.
    pub fn push_tag(
        &mut self,
        draft: &mut IngestDraft,
        bytes: &Bytes,
        offset: usize,
    ) -> AnalyzerResult<()> {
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
        process_decoded_flv_tag(&tag, bytes, offset..end, draft, self);
        Ok(())
    }
}

pub fn ingest_flv(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    read_tags(source, |_, _| Ok(()))
}

pub(crate) fn read_tags(
    source: &ByteSource,
    mut checkpoint: impl FnMut(usize, &mut IngestDraft) -> AnalyzerResult<()>,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.len() < 13 {
        return Err(AnalyzerError::ShortHeader {
            format: "FLV",
            needed: 13,
            available: bytes.len(),
        });
    }

    let header = FLVHeader::decode_exact(source.slice_bytes(0..FLVHeader::LEN)?).ctx(
        AnalyzerError::RecordingHeader,
        |error| {
            frame!("analyzer.flv_header", format = "FLV", bytes = bytes.len())
                .with_reason(error.diagnostic())
        },
    )?;

    let header_len = header.data_offset() as usize;
    if header_len < FLVHeader::LEN || header_len > bytes.len() - 4 {
        return Err(AnalyzerError::InvalidDataOffset {
            offset: header_len,
            bytes: bytes.len(),
        });
    }
    let mut draft = IngestDraft {
        container_header_range: Some(0..header_len),
        ..Default::default()
    };

    let mut indexer = FlvTagIndexer::default();

    // PreviousTagSize0 follows the entire header, including any extension.
    let mut offset = header_len + 4;

    while offset + FLVTagHeader::LEN <= bytes.len() {
        checkpoint(offset, &mut draft)?;
        let tag_start = offset;
        let header_slice = source.slice_bytes(tag_start..tag_start + FLVTagHeader::LEN)?;
        let tag_hdr = match FLVTagHeader::decode_exact(header_slice) {
            Ok(h) => h,
            Err(err) => {
                // Record a trailing corrupted frame/tag entry if the remaining bytes fail header decode.
                let track_id = ensure_track(
                    &mut draft.tracks,
                    &mut indexer.script_track_idx,
                    TrackKind::Script,
                    CodecKind::Unknown("Raw".to_owned()),
                    "Container Diagnostics",
                );
                let frame_id = FrameId(draft.frames.len() as u32);
                draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id,
                    index: draft.frames.len(),
                    kind: FrameKind::Script,
                    codec: CodecKind::Unknown("Corrupted".to_owned()),
                    dts_ms: draft.frames.last().map(|f| f.dts_ms).unwrap_or(0),
                    pts_ms: draft.frames.last().map(|f| f.pts_ms).unwrap_or(0),
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: tag_start..bytes.len(),
                    payload_range: tag_start..bytes.len(),
                    gop_index: indexer.current_gop_index,
                    sub_units: Vec::new(),
                    packet_ids: Vec::new(),
                    is_corrupted: true,
                    is_error_propagated: false,
                    summary: format!(
                        "Corrupted FLV tag header at byte {tag_start} ({})",
                        err.diagnostic_or("flv.header").code()
                    ),
                });
                break;
            }
        };

        let tag_len = FLVTagHeader::LEN + tag_hdr.data_size as usize;
        let tag_end = tag_start.saturating_add(tag_len);
        let truncated = tag_end > bytes.len();
        let clamped_end = tag_end.min(bytes.len());
        let tag_range = tag_start..clamped_end;

        let dts_ms = tag_hdr.timestamp as i64;
        let frame_id = FrameId(draft.frames.len() as u32);
        let packet_id = PacketId(draft.packets.len() as u32);

        if truncated {
            let track_id = match tag_hdr.tag_type {
                FLVTagType::Video => ensure_track(
                    &mut draft.tracks,
                    &mut indexer.video_track_idx,
                    TrackKind::Video,
                    crate::codecs::AVC,
                    "Video Track #0",
                ),
                FLVTagType::Audio => ensure_track(
                    &mut draft.tracks,
                    &mut indexer.audio_track_idx,
                    TrackKind::Audio,
                    crate::codecs::AAC,
                    "Audio Track #1",
                ),
                FLVTagType::Script => ensure_track(
                    &mut draft.tracks,
                    &mut indexer.script_track_idx,
                    TrackKind::Script,
                    CodecKind::Unknown("AMF0".to_owned()),
                    "Script / Metadata",
                ),
            };
            draft.packets.push(PacketRecord {
                id: packet_id,
                index: draft.packets.len(),
                arrival_us: dts_ms.saturating_mul(1000),
                protocol: "FLV-Tag".to_owned(),
                seq: Some(draft.packets.len() as u32),
                byte_range: tag_range.clone(),
                frame_id: Some(frame_id),
                extra_frame_ids: Vec::new(),
                inspect_target: crate::targets::FLV_TAG,
                summary: format!(
                    "Truncated FLV {:?} tag ({} / {} bytes)",
                    tag_hdr.tag_type,
                    clamped_end - tag_start,
                    tag_len
                ),
            });
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind: match tag_hdr.tag_type {
                    FLVTagType::Video => FrameKind::VideoDelta,
                    FLVTagType::Audio => FrameKind::Audio,
                    FLVTagType::Script => FrameKind::Script,
                },
                codec: CodecKind::Unknown("Truncated".to_owned()),
                dts_ms,
                pts_ms: dts_ms,
                cts_ms: 0,
                duration_ms: None,
                byte_range: tag_range.clone(),
                payload_range: tag_start + FLVTagHeader::LEN..clamped_end,
                gop_index: indexer.current_gop_index,
                sub_units: Vec::new(),
                packet_ids: vec![packet_id],
                is_corrupted: true,
                is_error_propagated: false,
                summary: format!(
                    "Truncated FLV tag (declared {tag_len}B, got {}B)",
                    clamped_end - tag_start
                ),
            });
            break;
        }

        let tag_bytes = source.slice_bytes(tag_range.clone())?;
        if let Err(err) = indexer.push_tag(&mut draft, &tag_bytes, tag_start) {
            let code = err.diagnostic_or("flv.tag").code();
            let (track_id, kind) = match tag_hdr.tag_type {
                FLVTagType::Video => (
                    ensure_track(
                        &mut draft.tracks,
                        &mut indexer.video_track_idx,
                        TrackKind::Video,
                        crate::codecs::AVC,
                        "Video Track #0",
                    ),
                    FrameKind::VideoDelta,
                ),
                FLVTagType::Audio => (
                    ensure_track(
                        &mut draft.tracks,
                        &mut indexer.audio_track_idx,
                        TrackKind::Audio,
                        crate::codecs::AAC,
                        "Audio Track #1",
                    ),
                    FrameKind::Audio,
                ),
                FLVTagType::Script => (
                    ensure_track(
                        &mut draft.tracks,
                        &mut indexer.script_track_idx,
                        TrackKind::Script,
                        CodecKind::Unknown("AMF0".to_owned()),
                        "Script / Metadata",
                    ),
                    FrameKind::Script,
                ),
            };
            draft.packets.push(PacketRecord {
                id: packet_id,
                index: draft.packets.len(),
                arrival_us: dts_ms.saturating_mul(1000),
                protocol: "FLV-Tag".to_owned(),
                seq: Some(draft.packets.len() as u32),
                byte_range: tag_range.clone(),
                frame_id: Some(frame_id),
                extra_frame_ids: Vec::new(),
                inspect_target: crate::targets::FLV_TAG,
                summary: format!(
                    "Corrupted {:?} tag at byte {tag_start} ({code})",
                    tag_hdr.tag_type
                ),
            });
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind,
                codec: CodecKind::Unknown("Malformed".to_owned()),
                dts_ms,
                pts_ms: dts_ms,
                cts_ms: 0,
                duration_ms: None,
                byte_range: tag_range,
                payload_range: tag_start + FLVTagHeader::LEN..clamped_end,
                gop_index: indexer.current_gop_index,
                sub_units: Vec::new(),
                packet_ids: vec![packet_id],
                is_corrupted: true,
                is_error_propagated: false,
                summary: format!("Tag decode error at byte {tag_start} ({code})"),
            });
        }

        // Advance past FLV tag + 4-byte PreviousTagSize if present.
        offset = if tag_end + 4 <= bytes.len() {
            tag_end + 4
        } else {
            tag_end
        };
    }

    Ok(draft)
}

fn process_decoded_flv_tag(
    tag: &FLVTag,
    tag_bytes: &Bytes,
    tag_range: Range<usize>,
    draft: &mut IngestDraft,
    indexer: &mut FlvTagIndexer,
) {
    let FlvTagIndexer {
        video_track_idx,
        audio_track_idx,
        multitrack_audio_idx,
        script_track_idx,
        current_gop_index,
        av1,
        invalid_vp_config,
    } = indexer;
    let mut config = draft.container_configs.flv.current();
    let frame_id = FrameId(draft.frames.len() as u32);
    let packet_id = PacketId(draft.packets.len() as u32);
    let dts_ms = i64::from(tag.tag_header.timestamp);
    let base_ptr = tag_bytes.as_ptr() as usize;
    let body_start_default = tag_range.start + FLVTagHeader::LEN;

    match &tag.body_with_filter.body {
        FLVTagBody::Video { header, body } => {
            let (codec, mut frame_kind, cts_ms, is_seq_hdr, mut summary) =
                classify_video_header(header);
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

            // An empty sequence header still needs its codec's configuration record.
            if (is_seq_hdr || !body.is_empty())
                && frame_kind != FrameKind::Signaling
                && !tag.tag_header.filter_enabled
            {
                if is_seq_hdr {
                    match codec {
                        crate::codecs::AVC => {
                            if let Ok(avcc) =
                                AvcDecoderConfigurationRecord::decode_exact(body.clone())
                            {
                                config.avcc_len_size =
                                    avcc.length_size_minus_one.saturating_add(1).clamp(1, 4);
                                draft.container_configs.flv.record(tag_range.start, config);
                                if let Some(sps) = avcc.primary_sps() {
                                    let track = &mut draft.tracks[track_id.0 as usize];
                                    track.width = Some(sps.get_video_width() as u32);
                                    track.height = Some(sps.get_video_height() as u32);
                                    track.decoder_config = Some(body.clone());
                                }
                            } else {
                                frame_corrupted = true;
                            }
                            let sub_id = SubUnitId(draft.sub_units.len() as u32);
                            draft.sub_units.push(SubUnit {
                                id: sub_id,
                                frame_id,
                                kind: crate::units::AVC_DECODER_CONFIG,
                                label: "AVCDecoderConfigurationRecord (avcC)".to_owned(),
                                byte_range: payload_range.clone(),
                                inspect_target: crate::targets::H264_AVCC_CONFIG,
                            });
                            sub_unit_ids.push(sub_id);

                            extract_avcc_ps_subunits(
                                payload_range.start,
                                body,
                                frame_id,
                                &mut draft.sub_units,
                                &mut sub_unit_ids,
                            );
                        }
                        crate::codecs::HEVC => {
                            if let Ok(hvcc) =
                                codec_hevc::hvcc::HevcDecoderConfigurationRecord::decode_exact(
                                    body.clone(),
                                )
                            {
                                config.hvcc_len_size = hvcc.length_size.byte_len().clamp(1, 4);
                                draft.container_configs.flv.record(tag_range.start, config);
                                draft.tracks[track_id.0 as usize].decoder_config =
                                    Some(body.clone());
                            } else {
                                frame_corrupted = true;
                            }
                            let sub_id = SubUnitId(draft.sub_units.len() as u32);
                            draft.sub_units.push(SubUnit {
                                id: sub_id,
                                frame_id,
                                kind: crate::units::HEVC_DECODER_CONFIG,
                                label: "HEVCDecoderConfigurationRecord (hvcC)".to_owned(),
                                byte_range: payload_range.clone(),
                                inspect_target: crate::targets::HEVC_HVCC_CONFIG,
                            });
                            sub_unit_ids.push(sub_id);
                        }
                        crate::codecs::AV1 => {
                            let id = SubUnitId(draft.sub_units.len() as u32);
                            draft.sub_units.push(SubUnit {
                                id,
                                frame_id,
                                kind: crate::units::AV1_DECODER_CONFIG,
                                label: "AV1CodecConfigurationRecord (av1C)".into(),
                                byte_range: payload_range.clone(),
                                inspect_target: crate::targets::AV1_CONFIG,
                            });
                            sub_unit_ids.push(id);
                            let mut candidate = Av1Index::default();
                            if let Ok(record) =
                                Av1CodecConfigurationRecord::decode_exact(body.clone())
                            {
                                let start = payload_range.end - record.config_obus.len();
                                let parsed = candidate.collect_payload(
                                    record.config_obus.clone(),
                                    start,
                                    frame_id,
                                    &mut draft.sub_units,
                                    &mut sub_unit_ids,
                                );
                                frame_corrupted =
                                    parsed.is_err() || record.parse_sequence_header().is_err();
                            } else {
                                frame_corrupted = true;
                            }
                            if frame_corrupted {
                                av1.invalidate();
                            } else {
                                *av1 = candidate;
                                draft.tracks[track_id.0 as usize].decoder_config =
                                    Some(body.clone());
                            }
                        }
                        crate::codecs::VP8 | crate::codecs::VP9 => {
                            let kind = if codec == crate::codecs::VP8 {
                                VpCodec::Vp8
                            } else {
                                VpCodec::Vp9
                            };
                            let id = SubUnitId(draft.sub_units.len() as u32);
                            draft.sub_units.push(SubUnit {
                                id,
                                frame_id,
                                kind: crate::units::VP_CODEC_CONFIG,
                                label: "VPCodecConfigurationRecord (vpcC)".into(),
                                byte_range: payload_range.clone(),
                                inspect_target: crate::targets::VP_CODEC_CONFIG,
                            });
                            sub_unit_ids.push(id);
                            frame_corrupted =
                                VpCodecConfigurationRecord::decode_vpcc_flexible(body, kind)
                                    .is_err();
                            *invalid_vp_config = frame_corrupted;
                            if !frame_corrupted {
                                draft.tracks[track_id.0 as usize].decoder_config =
                                    Some(body.clone());
                            }
                        }
                        _ => {}
                    }
                    if body.is_empty() && frame_corrupted {
                        summary.push_str(" (missing decoder configuration)");
                    }
                } else if let Some(width) = config.nalu_length_size(&codec) {
                    split_length_prefixed_sub_units(
                        payload_range.start,
                        body,
                        width,
                        codec == crate::codecs::HEVC,
                        frame_id,
                        &mut draft.sub_units,
                        &mut sub_unit_ids,
                        &mut frame_corrupted,
                    );
                } else {
                    match codec {
                        crate::codecs::AV1 => {
                            let parsed = av1.collect_payload(
                                body.clone(),
                                payload_range.start,
                                frame_id,
                                &mut draft.sub_units,
                                &mut sub_unit_ids,
                            );
                            frame_corrupted = parsed.is_err();
                            frame_kind = parsed.unwrap_or(FrameKind::VideoDelta);
                        }
                        crate::codecs::VP8 | crate::codecs::VP9 => {
                            let kind = if codec == crate::codecs::VP8 {
                                VpCodec::Vp8
                            } else {
                                VpCodec::Vp9
                            };
                            let sample = vp::index_sample(
                                kind,
                                body.clone(),
                                payload_range.start,
                                frame_id,
                                &mut draft.sub_units,
                                &mut sub_unit_ids,
                            );
                            frame_corrupted = sample.is_err();
                            frame_kind = if matches!(sample, Ok(true)) && !*invalid_vp_config {
                                FrameKind::VideoKey
                            } else {
                                FrameKind::VideoDelta
                            };
                        }
                        _ => {}
                    }
                }
            }

            if frame_kind == FrameKind::VideoKey {
                if frame_corrupted || tag.tag_header.filter_enabled || body.is_empty() {
                    frame_kind = FrameKind::VideoDelta;
                } else {
                    *current_gop_index = current_gop_index.saturating_add(1);
                }
            }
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
        FLVTagBody::Audio { header, body } => {
            let AudioClassification {
                codec,
                kind,
                multitrack,
                sample_rate,
                channels,
                summary,
            } = classify_audio_header(header);
            let is_seq_hdr = kind == FrameKind::Config;
            let slot = if multitrack {
                multitrack_audio_idx
            } else {
                audio_track_idx
            };
            if let Some(idx) = *slot
                && draft.tracks[idx].codec != codec
                && (codec == crate::codecs::OPUS || draft.tracks[idx].codec == crate::codecs::OPUS)
            {
                // Codec changes delimit independent configuration histories.
                *slot = None;
                config.opus_multistream = false;
                draft.container_configs.flv.record(tag_range.start, config);
            }
            let track_id = ensure_track(
                &mut draft.tracks,
                slot,
                TrackKind::Audio,
                codec.clone(),
                &format!("Audio ({})", codec.short_name()),
            );
            // Legacy FLV AAC rate and channel flags are placeholders. Only
            // the ASC can establish either value, even on later raw packets.
            if codec != crate::codecs::AAC {
                let track = &mut draft.tracks[track_id.0 as usize];
                track.sample_rate = track.sample_rate.or(sample_rate);
                track.channels = track.channels.or(channels);
            }

            let payload_range = subslice_file_range(tag_range.start, base_ptr, body, tag_range.end);
            let mut summary = if is_seq_hdr && codec == crate::codecs::AAC && body.is_empty() {
                "AAC Sequence Header (empty)".to_owned()
            } else {
                summary
            };
            let mut sub_unit_ids = Vec::new();
            let mut frame_corrupted = false;

            if is_seq_hdr
                && codec == crate::codecs::AAC
                && !body.is_empty()
                && !tag.tag_header.filter_enabled
            {
                if let Ok(asc) = codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig::parse(body) {
                    let track = &mut draft.tracks[track_id.0 as usize];
                    track.sample_rate = asc
                        .sampling_frequency
                        .or_else(|| asc.sampling_frequency_index.get_sampling_frequency());
                    track.channels = asc.core_channels().map(u16::from);
                    track.decoder_config = Some(body.clone());
                } else {
                    frame_corrupted = true;
                }
                let sub_id = SubUnitId(draft.sub_units.len() as u32);
                draft.sub_units.push(SubUnit {
                    id: sub_id,
                    frame_id,
                    kind: crate::units::AUDIO_SPECIFIC_CONFIG,
                    label: "AAC AudioSpecificConfig".to_owned(),
                    byte_range: payload_range.clone(),
                    inspect_target: crate::targets::AAC_AUDIO_SPECIFIC_CONFIG,
                });
                sub_unit_ids.push(sub_id);
            }

            let mut arrival_us = dts_ms.saturating_mul(1000);
            let mut duration_ms = None;
            if codec == crate::codecs::OPUS && !tag.tag_header.filter_enabled {
                let track = &mut draft.tracks[track_id.0 as usize];
                // OpusHead.input_sample_rate describes the original input, not the PCM clock.
                track.sample_rate = Some(48_000);
                if is_seq_hdr {
                    match OpusHead::decode_exact(body.clone()) {
                        Ok(head) => {
                            config.opus_multistream =
                                !matches!(head.channel_mapping, OpusChannelMapping::Family0);
                            draft.container_configs.flv.record(tag_range.start, config);
                            track.channels = Some(u16::from(head.output_channel_count.get()));
                            track.decoder_config = Some(body.clone());
                        }
                        Err(_) => {
                            track.channels = None;
                            track.decoder_config = None;
                            frame_corrupted = true;
                        }
                    }
                } else if kind == FrameKind::Audio && !config.opus_multistream {
                    match OpusPacketSummary::inspect(body) {
                        Ok(packet) => {
                            let channels = u16::from(packet.toc.channels().get());
                            track.channels.get_or_insert(channels);
                            let samples = packet.total_samples_48k();
                            // Preserve fractional milliseconds (e.g. 120 samples) in the summary.
                            duration_ms = samples
                                .is_multiple_of(48)
                                .then_some(i64::from(samples / 48));
                            summary = format!("Opus · {channels} ch · {:?}", packet.duration());
                        }
                        Err(_) => frame_corrupted = true,
                    }
                }
                if !body.is_empty()
                    && (is_seq_hdr || (kind == FrameKind::Audio && !config.opus_multistream))
                {
                    let id = SubUnitId(draft.sub_units.len() as u32);
                    let (kind, inspect_target, label) = if is_seq_hdr {
                        (
                            crate::units::OPUS_HEAD,
                            crate::targets::OPUS_HEAD,
                            "OpusHead",
                        )
                    } else {
                        (
                            crate::units::OPUS_PACKET,
                            crate::targets::OPUS_PACKET,
                            "Opus Packet",
                        )
                    };
                    draft.sub_units.push(SubUnit {
                        id,
                        frame_id,
                        kind,
                        inspect_target,
                        label: label.to_owned(),
                        byte_range: payload_range.clone(),
                    });
                    sub_unit_ids.push(id);
                }
                if let AudioTagHeader::Enhanced(ex) = header
                    && let Some(offset_ns) = ex.packet_mod_ex.timestamp_nano
                {
                    let ticks =
                        u64::from(tag.tag_header.timestamp) * 1_000_000 + u64::from(offset_ns);
                    let time = crate::FrameTime {
                        domain: crate::ClockDomain::MediaPts {
                            timescale: 1_000_000_000,
                        },
                        ticks,
                        elapsed_ticks: ticks.into(),
                        numerator: 1,
                        denominator: 1_000_000_000,
                    };
                    arrival_us = time.micros();
                    draft.frame_times.insert(frame_id, time);
                }
            }
            draft.packets.push(PacketRecord {
                id: packet_id,
                index: draft.packets.len(),
                arrival_us,
                protocol: "FLV-Audio".to_owned(),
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
                kind,
                codec,
                dts_ms,
                pts_ms: dts_ms,
                cts_ms: 0,
                duration_ms,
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

pub(crate) fn classify_video_header(
    header: &VideoTagHeader,
) -> (CodecKind, FrameKind, i64, bool, String) {
    match header {
        VideoTagHeader::Legacy(leg) => {
            let codec = match leg.codec_id {
                CodecID::AVC => crate::codecs::AVC,
                CodecID::HEVC => crate::codecs::HEVC,
                CodecID::AV1 => crate::codecs::AV1,
                other => CodecKind::Unknown(format!("{other:?}")),
            };
            let cts_ms = i64::from(leg.composition_time.unwrap_or(0));
            // Legacy AVC seek commands can carry a zero packet type too.
            if let Some(command) = leg.video_command {
                return (
                    codec,
                    FrameKind::Signaling,
                    cts_ms,
                    false,
                    format!("Video Command {command:?}"),
                );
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
                    format!("{} Keyframe (IDR)", codec.short_name())
                }
                _ => format!("{} Coded Frame", codec.short_name()),
            };
            (codec, kind, cts_ms, is_seq_hdr, summary)
        }
        VideoTagHeader::Enhanced(ex) => {
            let track_info = (ex.track_type.is_none() && ex.tracks.len() == 1)
                .then(|| ex.tracks.values().next())
                .flatten();
            let codec = match track_info.map(|t| t.codec) {
                Some(VideoFourCC::AVC) => crate::codecs::AVC,
                Some(VideoFourCC::HEVC) => crate::codecs::HEVC,
                Some(VideoFourCC::AV1) => crate::codecs::AV1,
                Some(VideoFourCC::VP8) => crate::codecs::VP8,
                Some(VideoFourCC::VP9) => crate::codecs::VP9,
                None => CodecKind::Unknown("Enhanced".to_owned()),
            };
            let cts_ms = i64::from(track_info.and_then(|t| t.composition_time).unwrap_or(0));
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
            (codec, kind, cts_ms, is_seq_hdr, summary)
        }
    }
}

pub(crate) struct AudioClassification {
    pub(crate) codec: CodecKind,
    pub(crate) kind: FrameKind,
    multitrack: bool,
    sample_rate: Option<u32>,
    channels: Option<u16>,
    summary: String,
}

pub(crate) fn classify_audio_header(header: &AudioTagHeader) -> AudioClassification {
    match header {
        AudioTagHeader::Legacy(leg) => {
            let codec = match leg.sound_format {
                SoundFormat::AAC => crate::codecs::AAC,
                other => CodecKind::Unknown(format!("{other:?}")),
            };
            let is_seq_hdr = leg.is_aac_sequence_header();
            let sample_rate = match leg.sound_rate {
                flv_formats::tag::audio_tag_header::SoundRate::KHZ5D5 => Some(5500),
                flv_formats::tag::audio_tag_header::SoundRate::KHZ11 => Some(11025),
                flv_formats::tag::audio_tag_header::SoundRate::KHZ22 => Some(22050),
                flv_formats::tag::audio_tag_header::SoundRate::KHZ44 => Some(44100),
            };
            let channels = match leg.sound_type {
                flv_formats::tag::audio_tag_header::SoundType::Mono => Some(1),
                flv_formats::tag::audio_tag_header::SoundType::Stereo => Some(2),
            };
            let summary = if is_seq_hdr {
                "AAC Sequence Header (ASC)".to_owned()
            } else {
                format!("{} Audio Frame", codec.short_name())
            };
            AudioClassification {
                codec,
                kind: if is_seq_hdr {
                    FrameKind::Config
                } else {
                    FrameKind::Audio
                },
                multitrack: false,
                sample_rate,
                channels,
                summary,
            }
        }
        AudioTagHeader::Enhanced(ex) => {
            // Even OneTrack wrappers may interleave different track IDs. Never
            // assign the first HashMap entry's codec to an entire wrapper.
            let multitrack = ex.track_type.is_some() || ex.tracks.len() != 1;
            let (codec, summary) = if multitrack {
                (
                    CodecKind::Unknown("Enhanced multitrack audio".into()),
                    format!(
                        "Enhanced multitrack audio {:?} (not decoded)",
                        ex.packet_type
                    ),
                )
            } else {
                let codec = match ex.tracks.values().next().map(|t| t.codec) {
                    Some(AudioFourCC::AAC) => crate::codecs::AAC,
                    Some(AudioFourCC::OPUS) => crate::codecs::OPUS,
                    Some(other) => CodecKind::Unknown(format!("{other:?}")),
                    None => CodecKind::Unknown("EnhancedAudio".to_owned()),
                };
                let summary = format!("Enhanced {} {:?}", codec.short_name(), ex.packet_type);
                (codec, summary)
            };
            AudioClassification {
                codec,
                kind: match ex.packet_type {
                    AudioPacketType::SequenceStart => FrameKind::Config,
                    AudioPacketType::CodedFrames => FrameKind::Audio,
                    _ => FrameKind::Signaling,
                },
                multitrack,
                sample_rate: None,
                channels: None,
                summary,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn audio_tag(body: &[u8]) -> Bytes {
        let mut tag = vec![
            8,
            0,
            0,
            u8::try_from(body.len()).unwrap(),
            0,
            0,
            22,
            0,
            0,
            0,
            0,
        ];
        tag.extend_from_slice(body);
        tag.into()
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
        let slice = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: 0,
                end_frame: 0,
                snap_to_gop_idr: false,
            },
        )
        .unwrap();
        assert_eq!(slice.as_ref(), &bytes);
        for len in [8, 33] {
            bytes[8] = len;
            assert!(crate::Inputs::from_bytes("invalid.flv", bytes.clone().into(), None).is_err());
        }
    }
}
