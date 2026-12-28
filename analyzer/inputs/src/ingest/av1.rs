pub use codec_av1::seq::{Av1OperatingPointIdc, Av1OperatingPointIndex};
use codec_av1::{
    errors::Av1CodecResult,
    obu::{Av1Obu, Av1ObuStream, Av1ObuType},
    seq::Av1SequenceState,
};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode};

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    index::BuiltinSession,
    ingest::IngestDraft,
    model::{
        FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnit, SubUnitId,
        SubUnitKind, TrackId, TrackKind,
    },
    presentation::{ConfigurationId, PictureId},
    source::ByteSource,
};

use super::presentation::{Av1, Producers};

fn index(session: &crate::AnalysisSession) -> Option<&Producers<Av1>> {
    let analyzer = session.builtin()?.analyzers.video(crate::codecs::AV1_ID)?;
    (analyzer as &dyn std::any::Any).downcast_ref()
}

/// A track's explicit selection, validated at each sequence change.
/// The mask belongs to the sequence at the requested configuration.
pub fn selected_operating_point(
    session: &crate::AnalysisSession,
    track: TrackId,
) -> Option<Av1OperatingPointIndex> {
    index(session)?.selected_operating_point(track)
}

/// The validated sequence active at this configuration, even if the
/// track switched sequences later or began with an av1C record.
pub fn sequence(
    session: &crate::AnalysisSession,
    id: ConfigurationId,
) -> Option<&codec_av1::seq::Av1SequenceHeader> {
    let track = session.presentation().configuration(id)?.track;
    index(session)?.sequence(track, id)
}

/// A reconstructed picture's dimensions after super-resolution and its
/// intended render size. A sequence maximum alone proves neither of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureSize {
    pub decoded: [usize; 2],
    pub render: [usize; 2],
}

/// Resolve dimensions at the producer, including for a later redisplay.
/// A prefix without a complete frame header supplies no geometry.
pub fn picture_size(session: &crate::AnalysisSession, picture: PictureId) -> Option<PictureSize> {
    let graph = session.presentation();
    let track = graph.action(graph.picture(picture)?.producer)?.track;
    index(session)?.picture_size(track, picture)
}

// Preserve the original public entry point for downstream callers.
pub use super::ivf::ingest_ivf;

/// Ingest a raw AV1 low-overhead OBU stream (`obu_has_size_field = 1`).
pub fn ingest_av1_obu(source: &ByteSource) -> AnalyzerResult<IngestDraft> {
    ingest_av1_obu_observed(source, &mut ())
}

pub(super) fn ingest_av1_obu_observed(
    source: &ByteSource,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.is_empty() {
        return Err(AnalyzerError::EmptyInput("AV1"));
    }

    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Video,
            codec: crate::codecs::AV1,
            label: "AV1 Low-Overhead OBU".to_owned(),
            timescale: 0,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        }],
        ..Default::default()
    };

    let full_slice = source.slice_bytes(0..bytes.len())?;
    let mut reader = ByteReader::from_bytes(full_slice);
    let mut offset = 0usize;
    let pts_ms = 0i64;
    let mut gop_index = 0u32;
    let mut av1 = Av1Index::default();

    while !reader.is_empty() {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset,
            bytes: bytes.len(),
        })?;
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
                    inspect_target: crate::targets::AV1_OBU,
                    summary: format!("Corrupted OBU: {err}"),
                });
                draft.frames.push(MediaFrame {
                    id: frame_id,
                    track_id,
                    index: draft.frames.len(),
                    kind: FrameKind::VideoDelta,
                    codec: crate::codecs::AV1,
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
        let observed = av1.sequence.observe(&obu);
        let is_key = matches!(observed, Ok(true));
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
        } else if !matches!(obu_type, Av1ObuType::Frame | Av1ObuType::FrameHeader) {
            FrameKind::Unit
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
            inspect_target: crate::targets::AV1_OBU,
            summary: summary.clone(),
        });
        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind,
            codec: crate::codecs::AV1,
            dts_ms: pts_ms,
            pts_ms,
            cts_ms: 0,
            duration_ms: None,
            byte_range: range.clone(),
            payload_range: range,
            gop_index,
            sub_units,
            packet_ids: vec![pkt_id],
            is_corrupted: observed.is_err(),
            is_error_propagated: av1.sequence.needs_sequence() && !is_config,
            summary,
        });
    }

    Ok(draft)
}

/// Maps codec-owned AV1 sequence state to source offsets and frame IDs.
#[derive(Debug, Default, Clone)]
pub(crate) struct Av1Index {
    sequence: Av1SequenceState,
}

impl Av1Index {
    /// Index low-overhead OBUs at absolute source offsets.
    /// A sample can carry only delimiters, metadata or configuration. Keep
    /// those units and the source clock without inventing a dependent frame.
    pub fn collect_payload(
        &mut self,
        payload: Bytes,
        payload_start: usize,
        frame_id: FrameId,
        sub_units: &mut crate::SnapshotVec<SubUnit>,
        out_ids: &mut Vec<SubUnitId>,
    ) -> Av1CodecResult<FrameKind> {
        let stream = Av1ObuStream::visit_with_state(payload, &mut self.sequence, |range, obu| {
            index_obu(
                &obu,
                payload_start + range.start..payload_start + range.end,
                frame_id,
                sub_units,
                out_ids,
            );
        })?;
        Ok(if stream.info.frame_count == 0 {
            FrameKind::Unit
        } else if stream.info.is_keyframe {
            FrameKind::VideoKey
        } else {
            FrameKind::VideoDelta
        })
    }

    pub fn invalidate(&mut self) {
        self.sequence.invalidate();
    }

    pub fn install(&mut self, sequence: &codec_av1::seq::Av1SequenceHeader) {
        self.sequence.install(sequence);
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
        kind: SubUnitKind::Tagged {
            schema: crate::units::AV1_OBU,
            code: obu_type.as_u8(),
        },
        label: format!("OBU {obu_type:?} ({}B)", range.len()),
        byte_range: range,
        inspect_target: crate::targets::AV1_OBU,
    });
    out_ids.push(id);
    if obu_type == Av1ObuType::SequenceHeader && !obu.payload.is_empty() {
        let id = SubUnitId(sub_units.len() as u32);
        sub_units.push(SubUnit {
            id,
            frame_id,
            kind: crate::units::AV1_SEQUENCE_HEADER,
            label: format!("AV1 Sequence Header ({}B)", obu.payload.len()),
            byte_range: end - obu.payload.len()..end,
            inspect_target: crate::targets::AV1_SEQUENCE_HEADER,
        });
        out_ids.push(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_key_frame_obus_start_a_gop() {
        let bytes = Bytes::from_static(&[0x12, 0, 0x32, 1, 0x20, 0x1a, 1, 0x10, 0x32, 1, 0x80]);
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
