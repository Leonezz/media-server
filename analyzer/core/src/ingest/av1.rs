use codec_av1::{
    obu::{Av1Obu, Av1ObuType},
    seq::{Av1SequenceHeader, is_av1_frame_obu_keyframe},
};
use tokio_util::bytes::Bytes;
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

// Preserve the original public entry point for downstream callers.
pub use super::ivf::ingest_ivf;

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
    let mut av1 = Av1Index::default();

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
        let is_key = av1.is_keyframe(&obu);
        if is_key {
            gop_index = gop_index.saturating_add(1);
        }

        let frame_id = FrameId(draft.frames.len() as u32);
        let pkt_id = PacketId(draft.packets.len() as u32);
        let range = start..end;
        let mut sub_units = Vec::new();
        index_obu(
            &obu,
            range.clone(),
            frame_id,
            &mut draft.sub_units,
            &mut sub_units,
        );
        let kind = if is_config {
            FrameKind::Config
        } else if is_key {
            FrameKind::VideoKey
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

/// Sequence state needed to interpret the first bits of a frame OBU.
#[derive(Default)]
pub struct Av1Index {
    reduced_still_picture_header: bool,
}

impl Av1Index {
    fn is_keyframe(&mut self, obu: &Av1Obu) -> bool {
        match obu.header.obu_type {
            Av1ObuType::SequenceHeader => {
                self.reduced_still_picture_header =
                    Av1SequenceHeader::from_obu(obu).is_ok_and(|s| s.reduced_still_picture_header);
                false
            }
            Av1ObuType::Frame | Av1ObuType::FrameHeader => {
                is_av1_frame_obu_keyframe(&obu.payload, self.reduced_still_picture_header)
            }
            _ => false,
        }
    }

    /// Index low-overhead OBUs at absolute source offsets.
    /// Returns (contains a key frame, encountered a malformed OBU).
    pub fn collect_payload(
        &mut self,
        payload: Bytes,
        payload_start: usize,
        frame_id: FrameId,
        sub_units: &mut crate::SnapshotVec<SubUnit>,
        out_ids: &mut Vec<SubUnitId>,
    ) -> (bool, bool) {
        let mut reader = ByteReader::from_bytes(payload);
        let mut offset = payload_start;
        let mut is_key = false;
        while !reader.is_empty() {
            let remaining = reader.remaining();
            let Ok(obu) = Av1Obu::decode(&mut reader) else {
                return (is_key, true);
            };
            let end = offset + (remaining - reader.remaining());
            is_key |= self.is_keyframe(&obu);
            index_obu(&obu, offset..end, frame_id, sub_units, out_ids);
            offset = end;
        }
        (is_key, false)
    }
}

fn index_obu(
    obu: &Av1Obu,
    range: std::ops::Range<usize>,
    frame_id: FrameId,
    sub_units: &mut crate::SnapshotVec<SubUnit>,
    out_ids: &mut Vec<SubUnitId>,
) {
    let obu_type = obu.header.obu_type;
    let id = SubUnitId(sub_units.len() as u32);
    let end = range.end;
    sub_units.push(SubUnit {
        id,
        frame_id,
        kind: SubUnitKind::Av1Obu {
            obu_type: obu_type.as_u8(),
        },
        label: format!("OBU {obu_type:?} ({}B)", range.len()),
        byte_range: range,
        inspect_target: InspectTarget::Av1Obu,
    });
    out_ids.push(id);
    if obu_type == Av1ObuType::SequenceHeader && !obu.payload.is_empty() {
        let id = SubUnitId(sub_units.len() as u32);
        sub_units.push(SubUnit {
            id,
            frame_id,
            kind: SubUnitKind::Av1SequenceHeader,
            label: format!("AV1 Sequence Header ({}B)", obu.payload.len()),
            byte_range: end - obu.payload.len()..end,
            inspect_target: InspectTarget::Av1SequenceHeader,
        });
        out_ids.push(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_key_frame_obus_start_a_gop() {
        let bytes = Bytes::from_static(&[0x12, 0, 0x32, 1, 0x20, 0x1a, 1, 0, 0x32, 1, 0x80]);
        let source = ByteSource::from_bytes("frames.obu", bytes);
        let draft = ingest_av1_obu(&source).unwrap();
        assert_eq!(
            draft.frames.iter().map(|f| f.gop_index).collect::<Vec<_>>(),
            [0, 0, 1, 1]
        );
        assert_eq!(draft.frames[1].kind, FrameKind::VideoDelta);
        assert_eq!(draft.frames[2].kind, FrameKind::VideoKey);
        assert_eq!(draft.frames[3].kind, FrameKind::VideoDelta);
    }
}
