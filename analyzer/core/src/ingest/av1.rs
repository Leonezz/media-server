use std::ops::Range;

use codec_av1::obu::{Av1Obu, Av1ObuType};
use codec_vp8::frame::Vp8FrameHeader;
use codec_vp9::header::Vp9FrameHeader;
use wire_codec::{ByteReader, WireDecode};

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId,
        PacketRecord, SubUnit, SubUnitId, SubUnitKind, TrackId, TrackKind,
    },
    source::ByteSource,
};

const IVF_HEADER_LEN: usize = 32;
const IVF_FRAME_HEADER_LEN: usize = 12;

/// Ingest an IVF container (`DKIF`, 32-byte file header + 12-byte frame headers) carrying AV1/VP8/VP9.
pub fn ingest_ivf(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.len() < IVF_HEADER_LEN || &bytes[..4] != b"DKIF" {
        return Err(AnalyzerError::ParseFailed {
            context: "IVF header".to_owned(),
            detail: "missing DKIF magic or truncated 32-byte header".to_owned(),
        });
    }

    let fourcc = &bytes[8..12];
    let codec = match fourcc {
        b"AV01" => CodecKind::Av1,
        b"VP80" => CodecKind::Vp8,
        b"VP90" => CodecKind::Vp9,
        other => CodecKind::Unknown(String::from_utf8_lossy(other).into_owned()),
    };
    let width = u16::from_le_bytes([bytes[12], bytes[13]]) as u32;
    let height = u16::from_le_bytes([bytes[14], bytes[15]]) as u32;
    let tb_den = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]).max(1);
    let tb_num = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]).max(1);

    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        container_header_range: Some(0..IVF_HEADER_LEN),
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Video,
            codec: codec.clone(),
            label: format!("IVF ({} {}x{})", codec.short_name(), width, height),
            timescale: tb_den,
            decoder_config: None,
            width: Some(width),
            height: Some(height),
            sample_rate: None,
            channels: None,
        }],
        ..Default::default()
    };

    let mut offset = IVF_HEADER_LEN;
    let mut gop_index = 0u32;

    while offset + IVF_FRAME_HEADER_LEN <= bytes.len() {
        let frame_size = u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let pts_ticks = u64::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
            bytes[offset + 8],
            bytes[offset + 9],
            bytes[offset + 10],
            bytes[offset + 11],
        ]);
        let payload_start = offset + IVF_FRAME_HEADER_LEN;
        let declared_end = payload_start.saturating_add(frame_size);
        let truncated = declared_end > bytes.len();
        let payload_end = declared_end.min(bytes.len());
        let frame_range = offset..payload_end;
        let payload_range = payload_start..payload_end;
        let time = crate::FrameTime {
            domain: crate::ClockDomain::MediaPts { timescale: tb_den },
            ticks: pts_ticks,
            elapsed_ticks: pts_ticks.into(),
            numerator: tb_num,
            denominator: tb_den,
        };
        let pts_ms = time.micros() / 1000;

        let frame_id = FrameId(draft.frames.len() as u32);
        draft.frame_times.insert(frame_id, time);
        let packet_id = PacketId(draft.packets.len() as u32);
        let payload = &bytes[payload_range.clone()];

        let mut is_key = false;
        let mut is_corrupted = truncated;
        let mut sub_units = Vec::new();
        let mut inspect_target = InspectTarget::RawBytes;

        let summary = match codec {
            CodecKind::Av1 => {
                inspect_target = InspectTarget::Av1Obu;
                let (key, err) = collect_av1_subunits(
                    source,
                    payload_range.clone(),
                    frame_id,
                    &mut draft.sub_units,
                    &mut sub_units,
                );
                is_key = key;
                is_corrupted |= err;
                format!(
                    "IVF AV1 frame #{} ({} OBUs, {}B)",
                    draft.frames.len(),
                    sub_units.len(),
                    payload.len()
                )
            }
            CodecKind::Vp8 => {
                inspect_target = InspectTarget::Vp8Frame;
                if let Ok(hdr) = Vp8FrameHeader::inspect(payload) {
                    is_key = hdr.kind.frame_type().is_keyframe();
                } else {
                    is_corrupted = true;
                }
                let sub_id = SubUnitId(draft.sub_units.len() as u32);
                draft.sub_units.push(SubUnit {
                    id: sub_id,
                    frame_id,
                    kind: SubUnitKind::Vp8Frame,
                    label: format!("VP8 Frame ({}B)", payload.len()),
                    byte_range: payload_range.clone(),
                    inspect_target: InspectTarget::Vp8Frame,
                });
                sub_units.push(sub_id);
                if is_key {
                    "VP8 Keyframe".to_owned()
                } else {
                    "VP8 Interframe".to_owned()
                }
            }
            CodecKind::Vp9 => {
                inspect_target = InspectTarget::Vp9FrameHeader;
                if let Ok(hdr) =
                    <Vp9FrameHeader as wire_codec::WireInspect>::inspect_slice(payload).parsed
                {
                    is_key = hdr.is_keyframe();
                } else {
                    is_corrupted = true;
                }
                let sub_id = SubUnitId(draft.sub_units.len() as u32);
                draft.sub_units.push(SubUnit {
                    id: sub_id,
                    frame_id,
                    kind: SubUnitKind::Vp9Frame,
                    label: format!("VP9 Frame Header ({}B)", payload.len()),
                    byte_range: payload_range.clone(),
                    inspect_target: InspectTarget::Vp9FrameHeader,
                });
                sub_units.push(sub_id);
                if is_key {
                    "VP9 Keyframe".to_owned()
                } else {
                    "VP9 Interframe".to_owned()
                }
            }
            _ => format!("IVF Frame ({}B)", payload.len()),
        };

        if is_key {
            gop_index = gop_index.saturating_add(1);
        }

        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: time.micros(),
            protocol: "IVF".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: frame_range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target,
            summary: summary.clone(),
        });

        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind: if is_key {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            },
            codec: codec.clone(),
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: Some((tb_num as i64 * 1000 / tb_den as i64).max(1)),
            byte_range: frame_range,
            payload_range,
            gop_index,
            sub_units,
            packet_ids: vec![packet_id],
            is_corrupted,
            is_error_propagated: false,
            summary,
        });

        if truncated {
            break;
        }
        offset = payload_end;
    }

    Ok(draft)
}

/// Ingest a raw AV1 low-overhead OBU stream (`obu_has_size_field = 1`).
pub fn ingest_av1_obu(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.is_empty() {
        return Err(AnalyzerError::ParseFailed {
            context: "AV1 OBU stream".to_owned(),
            detail: "input is empty".to_owned(),
        });
    }

    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Video,
            codec: CodecKind::Av1,
            label: "AV1 Low-Overhead OBU".to_owned(),
            timescale: 1000,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
        }],
        ..Default::default()
    };

    let full_slice = source.slice_bytes(0..bytes.len())?;
    let mut reader = ByteReader::from_bytes(full_slice);
    let mut offset = 0usize;
    let mut pts_ms = 0i64;
    let mut gop_index = 0u32;

    while !reader.is_empty() {
        let start = offset;
        let prev_rem = reader.remaining();
        let obu = match Av1Obu::decode(&mut reader) {
            Ok(o) => o,
            Err(err) => {
                let frame_id = FrameId(draft.frames.len() as u32);
                let pkt_id = PacketId(draft.packets.len() as u32);
                let range = start..bytes.len();
                draft.packets.push(PacketRecord {
                    id: pkt_id,
                    index: draft.packets.len(),
                    arrival_us: pts_ms * 1000,
                    protocol: "AV1-OBU".to_owned(),
                    seq: Some(draft.packets.len() as u32),
                    byte_range: range.clone(),
                    frame_id: Some(frame_id),
                    extra_frame_ids: Vec::new(),
                    inspect_target: InspectTarget::Av1Obu,
                    summary: format!("Corrupted OBU: {err}"),
                });
                draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id,
                    index: draft.frames.len(),
                    kind: FrameKind::VideoDelta,
                    codec: CodecKind::Av1,
                    dts_ms: pts_ms,
                    pts_ms,
                    cts_ms: 0,
                    duration_ms: None,
                    byte_range: range.clone(),
                    payload_range: range,
                    gop_index,
                    sub_units: Vec::new(),
                    packet_ids: vec![pkt_id],
                    is_corrupted: true,
                    is_error_propagated: false,
                    summary: format!("Corrupted AV1 OBU: {err}"),
                });
                break;
            }
        };
        let consumed = prev_rem - reader.remaining();
        let end = start + consumed;
        offset = end;

        let obu_type = obu.header.obu_type;
        let is_config = obu_type == Av1ObuType::SequenceHeader;
        let is_key = is_config || obu_type == Av1ObuType::TemporalDelimiter;
        if is_key {
            gop_index = gop_index.saturating_add(1);
        }

        let frame_id = FrameId(draft.frames.len() as u32);
        let pkt_id = PacketId(draft.packets.len() as u32);
        let sub_id = SubUnitId(draft.sub_units.len() as u32);
        let range = start..end;
        let mut sub_units = vec![sub_id];

        draft.sub_units.push(SubUnit {
            id: sub_id,
            frame_id,
            kind: SubUnitKind::Av1Obu {
                obu_type: obu_type.as_u8(),
            },
            label: format!("OBU {:?} ({consumed}B)", obu_type),
            byte_range: range.clone(),
            inspect_target: InspectTarget::Av1Obu,
        });

        if is_config && !obu.payload.is_empty() {
            let payload_start = end - obu.payload.len();
            let seq_sub_id = SubUnitId(draft.sub_units.len() as u32);
            draft.sub_units.push(SubUnit {
                id: seq_sub_id,
                frame_id,
                kind: SubUnitKind::Av1SequenceHeader,
                label: format!("AV1 Sequence Header ({}B)", obu.payload.len()),
                byte_range: payload_start..end,
                inspect_target: InspectTarget::Av1SequenceHeader,
            });
            sub_units.push(seq_sub_id);
        }

        let kind = if is_config {
            FrameKind::Config
        } else if obu_type == Av1ObuType::Frame || obu_type == Av1ObuType::FrameHeader {
            if draft
                .frames
                .last()
                .is_some_and(|f| f.kind == FrameKind::Config)
            {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            }
        } else {
            FrameKind::VideoDelta
        };
        let summary = format!("AV1 OBU {:?}", obu_type);

        draft.packets.push(PacketRecord {
            id: pkt_id,
            index: draft.packets.len(),
            arrival_us: pts_ms * 1000,
            protocol: "AV1-OBU".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: InspectTarget::Av1Obu,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind,
            codec: CodecKind::Av1,
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: if is_config { None } else { Some(33) },
            byte_range: range.clone(),
            payload_range: range,
            gop_index,
            sub_units,
            packet_ids: vec![pkt_id],
            is_corrupted: false,
            is_error_propagated: false,
            summary,
        });

        if !is_config && obu_type != Av1ObuType::TemporalDelimiter {
            pts_ms += 33;
        }
    }

    Ok(draft)
}

fn collect_av1_subunits(
    source: &ByteSource,
    payload_range: Range<usize>,
    frame_id: FrameId,
    sub_units: &mut crate::SnapshotVec<SubUnit>,
    out_ids: &mut Vec<SubUnitId>,
) -> (bool, bool) {
    let Ok(buf) = source.slice_bytes(payload_range.clone()) else {
        return (false, true);
    };
    let mut reader = ByteReader::from_bytes(buf);
    let mut offset = payload_range.start;
    let mut is_key = false;
    let mut has_error = false;

    while !reader.is_empty() {
        let start = offset;
        let prev_rem = reader.remaining();
        match Av1Obu::decode(&mut reader) {
            Ok(obu) => {
                let consumed = prev_rem - reader.remaining();
                let end = start + consumed;
                offset = end;

                if obu.header.obu_type == Av1ObuType::SequenceHeader {
                    is_key = true;
                }
                let sub_id = SubUnitId(sub_units.len() as u32);
                sub_units.push(SubUnit {
                    id: sub_id,
                    frame_id,
                    kind: SubUnitKind::Av1Obu {
                        obu_type: obu.header.obu_type.as_u8(),
                    },
                    label: format!("OBU {:?} ({consumed}B)", obu.header.obu_type),
                    byte_range: start..end,
                    inspect_target: InspectTarget::Av1Obu,
                });
                out_ids.push(sub_id);

                if obu.header.obu_type == Av1ObuType::SequenceHeader && !obu.payload.is_empty() {
                    let payload_start = end - obu.payload.len();
                    let seq_id = SubUnitId(sub_units.len() as u32);
                    sub_units.push(SubUnit {
                        id: seq_id,
                        frame_id,
                        kind: SubUnitKind::Av1SequenceHeader,
                        label: format!("AV1 SequenceHeader ({}B)", obu.payload.len()),
                        byte_range: payload_start..end,
                        inspect_target: InspectTarget::Av1SequenceHeader,
                    });
                    out_ids.push(seq_id);
                }
            }
            Err(_) => {
                has_error = true;
                break;
            }
        }
    }

    (is_key, has_error)
}
