use codec_h26x::annexb::find_annexb_nalu_ranges;

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        CodecKind, FrameId, FrameKind, InspectTarget, MediaFrame, MediaTrack, PacketId,
        PacketRecord, SubUnitId, TrackId, TrackKind,
    },
    source::ByteSource,
};

/// Ingest a raw Annex-B elementary bitstream (`00 00 01` / `00 00 00 01` start-code delimited).
pub fn ingest_annexb(source: &ByteSource, is_hevc: bool) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.is_empty() {
        return Err(AnalyzerError::ParseFailed {
            context: "Annex-B stream".to_owned(),
            detail: "input is empty".to_owned(),
        });
    }

    let nalu_ranges = find_annexb_nalu_ranges(bytes);
    if nalu_ranges.is_empty() {
        return Err(AnalyzerError::ParseFailed {
            context: "Annex-B stream".to_owned(),
            detail: "no NAL units found".to_owned(),
        });
    }

    let codec = if is_hevc {
        CodecKind::Hevc
    } else {
        CodecKind::H264
    };
    let track_id = TrackId(0);
    let mut draft = IngestDraft {
        tracks: vec![MediaTrack {
            id: track_id,
            kind: TrackKind::Video,
            codec: codec.clone(),
            label: format!("{} Elementary Stream", codec.short_name()),
            timescale: 1000,
            decoder_config: None,
            width: None,
            height: None,
            sample_rate: None,
            channels: None,
        }],
        ..Default::default()
    };

    let mut frame_dts_ms = 0i64;
    let mut gop_index = 0u32;

    for (sc_range, nalu_range) in nalu_ranges {
        let nalu_bytes = &bytes[nalu_range.clone()];
        let packet_id = PacketId(draft.packets.len() as u32);
        if nalu_bytes.is_empty() {
            // Keep a dangling or consecutive start code addressable without
            // synthesizing a picture or advancing the media clock.
            draft.packets.push(PacketRecord {
                id: packet_id,
                index: draft.packets.len(),
                arrival_us: frame_dts_ms.saturating_mul(1000),
                protocol: "Annex-B".into(),
                seq: Some(packet_id.0),
                byte_range: sc_range,
                frame_id: None,
                extra_frame_ids: Vec::new(),
                inspect_target: InspectTarget::AnnexB,
                summary: "Missing NAL unit after Annex-B start code".into(),
            });
            continue;
        }
        let frame_id = FrameId(draft.frames.len() as u32);
        let id = SubUnitId(draft.sub_units.len() as u32);
        let (unit, kind) = super::index_nalu(id, frame_id, nalu_range.start, nalu_bytes, is_hevc);
        if kind == FrameKind::VideoKey {
            gop_index = gop_index.saturating_add(1);
        }
        let summary = unit.label.clone();
        draft.sub_units.push(unit);
        let full_range = sc_range.start..nalu_range.end;

        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: frame_dts_ms.saturating_mul(1000),
            protocol: "Annex-B".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: full_range.clone(),
            frame_id: Some(frame_id),
            extra_frame_ids: Vec::new(),
            inspect_target: InspectTarget::AnnexB,
            summary: summary.clone(),
        });

        draft.frames.push(MediaFrame {
            id: frame_id,
            track_id,
            index: draft.frames.len(),
            kind,
            codec: codec.clone(),
            dts_ms: frame_dts_ms,
            pts_ms: frame_dts_ms,
            cts_ms: 0,
            duration_ms: (kind != FrameKind::Config).then_some(33),
            byte_range: full_range,
            payload_range: nalu_range,
            gop_index,
            sub_units: vec![id],
            packet_ids: vec![packet_id],
            is_corrupted: is_hevc && nalu_bytes.len() < 2,
            is_error_propagated: false,
            summary,
        });

        if kind != FrameKind::Config {
            frame_dts_ms += 33;
        }
    }

    Ok(draft)
}
