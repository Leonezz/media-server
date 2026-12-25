//! Local MPEG-2 Program Stream (`.ps` / `.mpg` / `.mpeg`) ingest with `WireInspect` records
//! and exact PES payload byte ranges (`ByteBacking::Reassembled` for multi-PES video AUs).

use std::ops::Range;

use mpegps_adapter::MpegPsDemuxer;
use mpegps_formats::{PsRecord, START_CODE_PREFIX, stream_id};
use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteReader, WireDecode};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    AnalyzerError, ByteBacking, SourceUnit,
    errors::AnalyzerResult,
    ingest::{ContainerConfigs, IngestDraft, Projection, UnitInput},
    model::{
        FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnit, SubUnitId,
        TrackId, TrackKind,
    },
    source::ByteSource,
};

pub fn looks_like_mpegps(bytes: &[u8]) -> bool {
    bytes.len() >= 14
        && bytes[..3] == START_CODE_PREFIX
        && bytes[3] == stream_id::PACK_HEADER
        && (bytes[4] & 0xC0) == 0x40
}

pub(crate) fn project_units(configs: &ContainerConfigs, input: UnitInput<'_>) -> Projection {
    let ranges = configs.mpegps.get(&input.frame.id)?;
    let raw = input.source.as_slice();
    if ranges.len() == 1 {
        let range = ranges[0].clone();
        if range.end > raw.len() {
            return Some(Err(AnalyzerError::InvalidRange(
                "MPEG-PS payload range out of bounds".to_owned(),
            )));
        }
        let unit = SourceUnit {
            unit: input.frame.sub_units.first().copied(),
            packet: input.frame.packet_ids.first().copied(),
            target: input
                .frame
                .sub_units
                .first()
                .and_then(|id| input.units.get(id.0 as usize))
                .map_or(crate::targets::MPEG_PS_RECORD, |s| s.inspect_target),
            backing: ByteBacking::StreamSlice {
                outer_range: input.frame.byte_range.clone(),
                layer_range: range,
            },
            before: 0,
            after: 0,
        };
        return Some(Ok(vec![unit]));
    }
    let total: usize = ranges.iter().map(|r| r.len()).sum();
    let mut assembled = BytesMut::with_capacity(total);
    for r in ranges {
        if r.end > raw.len() {
            return Some(Err(AnalyzerError::InvalidRange(
                "MPEG-PS reassembled payload range out of bounds".to_owned(),
            )));
        }
        assembled.extend_from_slice(&raw[r.clone()]);
    }
    let unit = SourceUnit {
        unit: input.frame.sub_units.first().copied(),
        packet: input.frame.packet_ids.first().copied(),
        target: crate::targets::MPEG_PS_RECORD,
        backing: ByteBacking::Reassembled {
            bytes: assembled.freeze(),
            source_ranges: ranges.clone(),
        },
        before: 0,
        after: 0,
    };
    Some(Ok(vec![unit]))
}

#[derive(Clone)]
struct PesSpan {
    packet_id: PacketId,
    packet_range: Range<usize>,
    payload_range: Range<usize>,
}

pub fn ingest_mpegps(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let raw = source.as_slice();
    let mut draft = IngestDraft::default();
    draft.container_configs.packet_units = Some(project_units);

    let mut demuxer = MpegPsDemuxer::new();
    let mut video_track: Option<TrackId> = None;
    let mut audio_track: Option<TrackId> = None;
    let mut video_pes: Vec<PesSpan> = Vec::new();
    let mut audio_pes: Vec<PesSpan> = Vec::new();
    let mut next_frame_id = 0u32;

    let mut offset = 0usize;
    let mut pkt_idx = 0u32;
    while offset + 4 <= raw.len() {
        let mut reader = ByteReader::from_slice(&raw[offset..]);
        let start = offset;
        let record = PsRecord::decode(&mut reader).ctx(AnalyzerError::InvalidRecord, |e| {
            frame!("mpegps.decode_record", offset = start).with_reason(e.diagnostic())
        })?;
        let consumed = (raw.len() - offset) - reader.remaining();
        if consumed == 0 {
            break;
        }
        let end = start + consumed;
        let packet_id = PacketId(pkt_idx);
        let summary = match &record {
            PsRecord::PackHeader(p) => format!("PS Pack Header (SCR={})", p.scr.base),
            PsRecord::SystemHeader(_) => "PS System Header".to_owned(),
            PsRecord::ProgramStreamMap(psm) => {
                format!(
                    "PSM (v{}, {} streams)",
                    psm.psm_version,
                    psm.elementary_streams.len()
                )
            }
            PsRecord::Pes(pes) => format!("PES {:#04x} ({}B)", pes.stream_id, pes.payload.len()),
            PsRecord::ProgramEnd => "PS Program End".to_owned(),
        };
        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: 0,
            protocol: "MPEG-PS".to_owned(),
            seq: None,
            byte_range: start..end,
            frame_id: None,
            extra_frame_ids: Vec::new(),
            inspect_target: crate::targets::MPEG_PS_RECORD,
            summary,
        });
        if let PsRecord::Pes(ref pes) = record {
            let payload_start = end.saturating_sub(pes.payload.len());
            let span = PesSpan {
                packet_id,
                packet_range: start..end,
                payload_range: payload_start..end,
            };
            if (stream_id::VIDEO_MIN..=stream_id::VIDEO_MAX).contains(&pes.stream_id) {
                video_pes.push(span);
            } else if (stream_id::AUDIO_MIN..=stream_id::AUDIO_MAX).contains(&pes.stream_id) {
                audio_pes.push(span);
            }
        }
        let emitted = demuxer
            .push(&raw[start..end])
            .ctx(AnalyzerError::InvalidRecord, |e| {
                frame!("mpegps.demux_record", offset = start).with_reason(e.diagnostic())
            })?;
        append_emitted_frames(
            &mut draft,
            emitted,
            &mut video_track,
            &mut audio_track,
            &mut video_pes,
            &mut audio_pes,
            &mut next_frame_id,
            start..end,
        );
        pkt_idx = pkt_idx.saturating_add(1);
        offset = end;
    }

    let tail = demuxer.flush_eof().ctx(AnalyzerError::InvalidRecord, |e| {
        frame!("mpegps.flush_eof", offset = offset).with_reason(e.diagnostic())
    })?;
    append_emitted_frames(
        &mut draft,
        tail,
        &mut video_track,
        &mut audio_track,
        &mut video_pes,
        &mut audio_pes,
        &mut next_frame_id,
        offset..offset,
    );
    Ok(draft)
}

#[allow(clippy::too_many_arguments)]
fn append_emitted_frames(
    draft: &mut IngestDraft,
    frames: Vec<media_core::MediaFrame>,
    video_track: &mut Option<TrackId>,
    audio_track: &mut Option<TrackId>,
    video_pes: &mut Vec<PesSpan>,
    audio_pes: &mut Vec<PesSpan>,
    next_frame_id: &mut u32,
    fallback_range: Range<usize>,
) {
    let mut audio_cursor = 0usize;
    let mut consumed_audio = false;
    for frame in frames {
        let (is_video, codec, kind, pts_ns, dts_ns, len, is_config, video_dims, audio_meta) =
            match &frame {
                media_core::MediaFrame::VideoConfig {
                    timestamp_nano,
                    config,
                    ..
                } => {
                    let codec = match config.as_ref() {
                        codec_common::video::VideoConfig::Hevc(_) => crate::codecs::HEVC,
                        _ => crate::codecs::AVC,
                    };
                    (
                        true,
                        codec,
                        FrameKind::Config,
                        *timestamp_nano,
                        *timestamp_nano,
                        0,
                        true,
                        config.dimensions(),
                        None,
                    )
                }
                media_core::MediaFrame::Video {
                    frame_info,
                    payload,
                } => {
                    let codec = match payload {
                        codec_common::video::VideoFrameUnit::Hevc { .. } => crate::codecs::HEVC,
                        _ => crate::codecs::AVC,
                    };
                    let kind = if matches!(frame_info.frame_type, codec_common::FrameType::KeyFrame)
                    {
                        FrameKind::VideoKey
                    } else {
                        FrameKind::VideoDelta
                    };
                    (
                        true,
                        codec,
                        kind,
                        frame_info.timestamp.pts(),
                        frame_info.timestamp.dts(),
                        payload.bytes_cnt(4),
                        false,
                        None,
                        None,
                    )
                }
                media_core::MediaFrame::AudioConfig {
                    timestamp_nano,
                    audio_format,
                    config,
                    ..
                } => {
                    let codec = match config.as_ref() {
                        codec_common::audio::AudioConfig::G711(c) => match c.law() {
                            codec_common::audio::G711Law::ALaw => crate::codecs::G711_PCMA,
                            codec_common::audio::G711Law::MuLaw => crate::codecs::G711_PCMU,
                        },
                        codec_common::audio::AudioConfig::G722(_) => crate::codecs::G722,
                        _ => crate::codecs::AAC,
                    };
                    (
                        false,
                        codec,
                        FrameKind::Config,
                        *timestamp_nano,
                        *timestamp_nano,
                        0,
                        true,
                        None,
                        Some((
                            audio_format.sample_rate.as_hz(),
                            u16::from(audio_format.channels.count()),
                        )),
                    )
                }
                media_core::MediaFrame::Audio {
                    frame_info,
                    payload,
                } => {
                    let codec = match frame_info.codec_id {
                        codec_common::audio::AudioCodecCommon::G711ALawLogarithmicPCM => {
                            crate::codecs::G711_PCMA
                        }
                        codec_common::audio::AudioCodecCommon::G711MULawLogarithmicPCM => {
                            crate::codecs::G711_PCMU
                        }
                        codec_common::audio::AudioCodecCommon::G722 => crate::codecs::G722,
                        _ => crate::codecs::AAC,
                    };
                    (
                        false,
                        codec,
                        FrameKind::Audio,
                        frame_info.timestamp_nano,
                        frame_info.timestamp_nano,
                        payload.len(),
                        false,
                        None,
                        Some((
                            frame_info.format.sample_rate.as_hz(),
                            u16::from(frame_info.format.channels.count()),
                        )),
                    )
                }
                media_core::MediaFrame::Metadata { .. } => continue,
            };
        let track_id = if is_video {
            *video_track.get_or_insert_with(|| {
                let id = TrackId(draft.tracks.len() as u32);
                draft.tracks.push(MediaTrack {
                    id,
                    kind: TrackKind::Video,
                    codec: codec.clone(),
                    label: format!("MPEG-PS Video ({})", codec.short_name()),
                    timescale: 90_000,
                    decoder_config: None,
                    width: None,
                    height: None,
                    sample_rate: None,
                    channels: None,
                    source_track_id: None,
                    init_packet: None,
                    container_info: None,
                });
                id
            })
        } else {
            *audio_track.get_or_insert_with(|| {
                let id = TrackId(draft.tracks.len() as u32);
                draft.tracks.push(MediaTrack {
                    id,
                    kind: TrackKind::Audio,
                    codec: codec.clone(),
                    label: format!("MPEG-PS Audio ({})", codec.short_name()),
                    timescale: 90_000,
                    decoder_config: None,
                    width: None,
                    height: None,
                    sample_rate: None,
                    channels: None,
                    source_track_id: None,
                    init_packet: None,
                    container_info: None,
                });
                id
            })
        };
        let track = &mut draft.tracks[track_id.0 as usize];
        if let Some((width, height)) = video_dims {
            track.width = Some(width);
            track.height = Some(height);
        }
        if let Some((sample_rate, channels)) = audio_meta {
            if is_config {
                track.sample_rate = Some(sample_rate);
                track.channels = Some(channels);
            } else {
                track.sample_rate.get_or_insert(sample_rate);
                track.channels.get_or_insert(channels);
            }
        }

        let frame_id = FrameId(*next_frame_id);
        *next_frame_id = next_frame_id.saturating_add(1);

        let (byte_range, payload_range, packet_ids, reassembled_ranges) = if is_video {
            if video_pes.is_empty() {
                (
                    fallback_range.clone(),
                    fallback_range.clone(),
                    Vec::new(),
                    None,
                )
            } else {
                let first = &video_pes[0];
                let last = &video_pes[video_pes.len() - 1];
                let br = first.packet_range.start..last.packet_range.end;
                let pr = first.payload_range.start..last.payload_range.end;
                let pids: Vec<PacketId> = video_pes.iter().map(|s| s.packet_id).collect();
                let payload_ranges: Vec<Range<usize>> =
                    video_pes.iter().map(|s| s.payload_range.clone()).collect();
                if !is_config {
                    video_pes.clear();
                }
                (br, pr, pids, Some(payload_ranges))
            }
        } else if let Some(pes) = audio_pes.first() {
            consumed_audio |= !is_config;
            let pr = if !is_config
                && len > 0
                && pes.payload_range.start + audio_cursor + len <= pes.payload_range.end
            {
                let s = pes.payload_range.start + audio_cursor;
                audio_cursor += len;
                s..s + len
            } else {
                pes.payload_range.clone()
            };
            (
                pes.packet_range.clone(),
                pr.clone(),
                vec![pes.packet_id],
                Some(vec![pr]),
            )
        } else {
            (
                fallback_range.clone(),
                fallback_range.clone(),
                Vec::new(),
                None,
            )
        };

        if let Some(ranges) = reassembled_ranges
            && !is_config
        {
            draft.container_configs.mpegps.insert(frame_id, ranges);
        }

        let (sub_kind, sub_target) = if !is_video && !is_config {
            if codec == crate::codecs::G711_PCMA || codec == crate::codecs::G711_PCMU {
                (crate::units::G711_FRAME, crate::targets::G711_FRAME)
            } else if codec == crate::codecs::G722 {
                (crate::units::G722_FRAME, crate::targets::G722_FRAME)
            } else {
                (crate::units::MPEG_PS_RECORD, crate::targets::MPEG_PS_RECORD)
            }
        } else {
            (crate::units::MPEG_PS_RECORD, crate::targets::MPEG_PS_RECORD)
        };
        let sub_id = SubUnitId(draft.sub_units.len() as u32);
        draft.sub_units.push(SubUnit {
            id: sub_id,
            frame_id,
            kind: sub_kind,
            label: format!("PS {:?} ({len}B)", kind),
            byte_range: payload_range.clone(),
            inspect_target: sub_target,
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind,
            codec: codec.clone(),
            dts_ms: (dts_ns / 1_000_000) as i64,
            pts_ms: (pts_ns / 1_000_000) as i64,
            cts_ms: (pts_ns as i64 - dts_ns as i64) / 1_000_000,
            duration_ms: None,
            byte_range,
            payload_range,
            gop_index: 0,
            sub_units: vec![sub_id],
            packet_ids,
            is_corrupted: false,
            is_error_propagated: false,
            summary: format!("PS {:?} ({len}B)", kind),
        });
    }
    if consumed_audio {
        audio_pes.clear();
    }
}

/// Safe redacted summary for SIP messages omitting `Authorization` values and URI credentials.
pub fn redacted_sip_summary(raw: &str) -> String {
    match <sip_formats::SipMessage as wire_codec::TextInspect>::parse_text(raw) {
        Ok(msg) => {
            let head = match msg.start_line {
                sip_formats::SipStartLine::Request { method, .. } => {
                    format!("SIP {}", method.as_str())
                }
                sip_formats::SipStartLine::Response { status_code, .. } => {
                    format!("SIP {status_code}")
                }
            };
            match msg.cseq() {
                Ok(cseq) => format!("{head} (CSeq={})", cseq.number),
                Err(_) => head,
            }
        }
        Err(_) => "SIP (malformed)".to_owned(),
    }
}

/// Inspect a standalone `SipMessage` (redacting secret headers in summary) and attach child
/// `Gb28181Sdp` or `ManscdpMessage` syntax trees when present.
pub fn inspect_sip_bytes(slice: &Bytes) -> (Bytes, wire_codec::SyntaxTree, Option<String>) {
    use wire_codec::TextInspect;
    let Ok(text) = std::str::from_utf8(slice) else {
        return (
            slice.clone(),
            wire_codec::SyntaxTree::default(),
            Some("SIP payload is not valid UTF-8".to_owned()),
        );
    };
    let report = sip_formats::SipMessage::inspect_text(text);
    let mut tree = report.tree;
    let err = report.parsed.as_ref().err().map(|e| e.to_string());
    if let Ok(ref msg) = report.parsed
        && !msg.body.is_empty()
        && let Some(ct) = msg.content_type()
        && let Some(body_node) = tree
            .nodes
            .iter()
            .find(|n| n.name() == "body")
            .map(|n| (n.id, n.span.start.byte))
    {
        let child_tree = if ct.to_ascii_lowercase().contains("manscdp") {
            Some(sip_formats::ManscdpMessage::inspect_text(&msg.body).tree)
        } else if ct.to_ascii_lowercase().contains("sdp") {
            Some(sip_formats::Gb28181Sdp::inspect_text(&msg.body).tree)
        } else {
            None
        };
        if let Some(child) = child_tree {
            tree.mount_subtree(body_node.0, body_node.1, child);
        }
    }
    (slice.clone(), tree, err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpegps_formats::{
        ProgramStreamMap, PsPackHeader, PsPesPacket, PtsDtsFlags, ScrClock, Timestamp33,
        stream_type,
    };
    use wire_codec::WireEncode;

    #[test]
    fn ingest_mpegps_records_exact_pes_payload_ranges_and_propagates_errors() {
        let mut buf = Vec::new();
        let pack = PsPackHeader {
            scr: ScrClock::new(0, 0),
            program_mux_rate: 1000,
            pack_stuffing_length: 0,
        };
        buf.extend_from_slice(&pack.encode_to_vec().unwrap());
        let psm = ProgramStreamMap::with_streams(1, vec![(stream_type::G711A, 0xC0)]).unwrap();
        buf.extend_from_slice(&psm.encode_to_vec().unwrap());
        let audio_bytes = vec![0xD5u8; 160];
        let pes = PsPesPacket {
            stream_id: 0xC0,
            pes_packet_length: 0,
            pts_dts_flags: PtsDtsFlags::PtsOnly,
            pts: Some(Timestamp33::new_masked(0)),
            dts: None,
            payload: Bytes::from(audio_bytes.clone()),
        };
        let pes_start = buf.len();
        buf.extend_from_slice(&pes.encode_to_vec().unwrap());
        let pes_end = buf.len();

        let source = ByteSource::from_bytes("test.ps", Bytes::from(buf));
        let draft = ingest_mpegps(&source).unwrap();
        let audio_frame = draft
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .expect("audio frame");
        assert_eq!(audio_frame.byte_range, pes_start..pes_end);
        assert_eq!(audio_frame.payload_range.len(), 160);
        assert_eq!(
            &source.as_slice()[audio_frame.payload_range.clone()],
            audio_bytes.as_slice()
        );

        let sub = &draft.sub_units[audio_frame.sub_units[0].0 as usize];
        assert_eq!(sub.kind, crate::units::G711_FRAME);
        assert_eq!(sub.byte_range, audio_frame.payload_range);
        let audio_track = &draft.tracks[audio_frame.track_id.0 as usize];
        assert_eq!(audio_track.sample_rate, Some(8_000));
        assert_eq!(audio_track.channels, Some(1));

        // Corrupt trailing bytes must return an error instead of silently swallowing.
        let mut corrupt = source.as_slice().to_vec();
        corrupt.extend_from_slice(&[0x00, 0x00, 0x01, 0xBC, 0x00, 0x02, 0xFF, 0xFF]);
        assert!(
            ingest_mpegps(&ByteSource::from_bytes("corrupt.ps", Bytes::from(corrupt))).is_err()
        );
    }

    #[test]
    fn ingest_mpegps_populates_video_and_audio_track_metadata() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            audio::{
                AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, G711Config,
                SampleFormat, SampleRate,
            },
            video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
        };
        use codec_h264::{
            avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
            nalu::NalUnit,
            pps::Pps,
            sps::{Sps, chroma_format_idc::ChromaFormatIdc},
        };
        use mpegps_adapter::MpegPsMuxer;

        let sps_nalu = NalUnit::decode_exact(Bytes::from_static(&[
            0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00,
            0x04, 0x00, 0x00, 0x03, 0x00, 0x28, 0x3c, 0x48, 0x96, 0x58,
        ]))
        .unwrap();
        let pps_nalu =
            NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xcb, 0x83, 0xcb, 0x20])).unwrap();
        let idr_nalu =
            NalUnit::decode_exact(Bytes::from_static(&[0x65, 0x88, 0x84, 0x00, 0x10])).unwrap();
        let sps = Sps::try_from(&sps_nalu).unwrap();
        let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
        let vcfg =
            VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap());
        let expected_dims = vcfg.dimensions().expect("SPS dimensions");

        let mut muxer = MpegPsMuxer::new();
        let mut ps = Vec::new();
        ps.extend_from_slice(
            &muxer
                .mux_frame(&media_core::MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(vcfg),
                    layer_id: None,
                })
                .unwrap(),
        );
        ps.extend_from_slice(
            &muxer
                .mux_frame(
                    &media_core::MediaFrame::audio_config(0, AudioConfig::G711(G711Config::pcma()))
                        .unwrap(),
                )
                .unwrap(),
        );
        ps.extend_from_slice(
            &muxer
                .mux_frame(&media_core::MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(0),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![idr_nalu],
                    },
                })
                .unwrap(),
        );
        ps.extend_from_slice(
            &muxer
                .mux_frame(&media_core::MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G711ALawLogarithmicPCM,
                        FrameType::CodedFrames,
                        SampleRate::Hz8000,
                        SampleFormat::S16,
                        ChannelLayout::Mono,
                        0,
                    ),
                    payload: Bytes::from(vec![0xD5u8; 160]),
                })
                .unwrap(),
        );

        let source = ByteSource::from_bytes("meta.ps", Bytes::from(ps));
        let draft = ingest_mpegps(&source).unwrap();
        let video_track = draft
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .expect("video track");
        assert_eq!(
            (video_track.width, video_track.height),
            (Some(expected_dims.0), Some(expected_dims.1))
        );
        let audio_track = draft
            .tracks
            .iter()
            .find(|t| t.kind == TrackKind::Audio)
            .expect("audio track");
        assert_eq!(audio_track.sample_rate, Some(8_000));
        assert_eq!(audio_track.channels, Some(1));
    }
}
