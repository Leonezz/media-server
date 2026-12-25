//! Local MPEG-2 Program Stream (`.ps` / `.mpg` / `.mpeg`) ingest with `WireInspect` records.

use mpegps_adapter::MpegPsDemuxer;
use mpegps_formats::{PsRecord, START_CODE_PREFIX, stream_id};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode};

use crate::{
    errors::AnalyzerResult,
    ingest::IngestDraft,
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

pub fn ingest_mpegps(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let raw = source.as_slice();
    let mut draft = IngestDraft::default();

    let mut offset = 0usize;
    let mut pkt_idx = 0u32;
    while offset + 4 <= raw.len() {
        let mut reader = ByteReader::from_slice(&raw[offset..]);
        let start = offset;
        let record = match PsRecord::decode(&mut reader) {
            Ok(rec) => rec,
            Err(_) => break,
        };
        let consumed = (raw.len() - offset) - reader.remaining();
        if consumed == 0 {
            break;
        }
        let end = start + consumed;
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
            id: PacketId(pkt_idx),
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
        pkt_idx = pkt_idx.saturating_add(1);
        offset = end;
    }

    let mut demuxer = MpegPsDemuxer::new();
    let mut frames = demuxer.push(raw).unwrap_or_default();
    frames.extend(demuxer.flush_eof().unwrap_or_default());

    let mut video_track: Option<TrackId> = None;
    let mut audio_track: Option<TrackId> = None;
    for (idx, frame) in frames.iter().enumerate() {
        let (is_video, codec, kind, pts_ns, dts_ns, len) = match frame {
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
                let kind = if matches!(frame_info.frame_type, codec_common::FrameType::KeyFrame) {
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
                )
            }
            media_core::MediaFrame::AudioConfig {
                timestamp_nano,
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
        let frame_id = FrameId(idx as u32);
        let sub_id = SubUnitId(draft.sub_units.len() as u32);
        draft.sub_units.push(SubUnit {
            id: sub_id,
            frame_id,
            kind: crate::units::MPEG_PS_RECORD,
            label: format!("PS Record ({len}B)"),
            byte_range: 0..raw.len(),
            inspect_target: crate::targets::MPEG_PS_RECORD,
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
            byte_range: 0..raw.len(),
            payload_range: 0..raw.len(),
            gop_index: 0,
            sub_units: vec![sub_id],
            packet_ids: Vec::new(),
            is_corrupted: false,
            is_error_propagated: false,
            summary: format!("PS {:?} ({len}B)", kind),
        });
    }
    Ok(draft)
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
