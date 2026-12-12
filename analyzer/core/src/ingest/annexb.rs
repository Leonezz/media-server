use codec_h26x::annexb::find_annexb_nalu_ranges;
use codec_h264::picture::{NalPlacement, PictureBoundary};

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
    let mut avc = PictureBoundary::default();

    for (sc_range, nalu_range) in nalu_ranges {
        let nalu_bytes = &bytes[nalu_range.clone()];
        let packet_id = PacketId(draft.packets.len() as u32);
        let placement = if is_hevc {
            NalPlacement::Start
        } else {
            avc.observe(source.slice_bytes(nalu_range.clone())?)
        };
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
        let (mut unit, kind) =
            super::index_nalu(id, frame_id, nalu_range.start, nalu_bytes, is_hevc);
        let picture = matches!(kind, FrameKind::VideoKey | FrameKind::VideoDelta);
        let starts_picture = picture && placement != NalPlacement::SamePicture;
        if starts_picture && kind == FrameKind::VideoKey {
            gop_index = gop_index.saturating_add(1);
        }
        let summary = unit.label.clone();
        let full_range = sc_range.start..nalu_range.end;

        if placement == NalPlacement::Start {
            draft.frames.push(MediaFrame {
                id: frame_id,
                track_id,
                index: draft.frames.len(),
                kind,
                codec: codec.clone(),
                dts_ms: frame_dts_ms,
                pts_ms: frame_dts_ms,
                cts_ms: 0,
                duration_ms: picture.then_some(33),
                byte_range: full_range.clone(),
                payload_range: nalu_range,
                gop_index,
                sub_units: vec![id],
                packet_ids: vec![packet_id],
                is_corrupted: is_hevc && nalu_bytes.len() < 2,
                is_error_propagated: false,
                summary: summary.clone(),
            });
        } else {
            let frame = draft.frames.last_mut().expect("prefix or previous slice");
            unit.frame_id = frame.id;
            frame.byte_range.end = full_range.end;
            frame.payload_range.end = full_range.end;
            frame.sub_units.push(id);
            frame.packet_ids.push(packet_id);
            if placement == NalPlacement::AfterPrefix {
                frame.kind = kind;
                frame.duration_ms = picture.then_some(33);
                frame.gop_index = gop_index;
                frame.summary.clone_from(&summary);
            }
            if matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
                frame.summary = format!(
                    "H.264 {} access unit ({} NALs, {}B)",
                    if frame.kind == FrameKind::VideoKey {
                        "IDR"
                    } else {
                        "non-IDR"
                    },
                    frame.sub_units.len(),
                    frame.byte_range.len(),
                );
            }
        }
        let frame = &draft.frames[unit.frame_id.0 as usize];
        draft.packets.push(PacketRecord {
            id: packet_id,
            index: draft.packets.len(),
            arrival_us: frame.dts_ms.saturating_mul(1000),
            protocol: "Annex-B".to_owned(),
            seq: Some(draft.packets.len() as u32),
            byte_range: full_range.clone(),
            frame_id: Some(frame.id),
            extra_frame_ids: Vec::new(),
            inspect_target: InspectTarget::AnnexB,
            summary,
        });
        draft.sub_units.push(unit);

        if starts_picture {
            frame_dts_ms += 33;
        }
    }

    Ok(draft)
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::Bytes;
    use wire_codec::SyntaxValue;

    use super::*;
    use crate::{
        AnalysisSession, EntityAnchor, ExportRange, InputFormat, export_sample_bytes,
        inspect_lineage_node,
    };

    // libx264 ultrafast, 32x32 black, slices=2, threads=1. Each slice
    // covers one 16-pixel row, starting at macroblock 0 or 2.
    const SPS: &[u8] = &[
        0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0, 0x3c, 0x0f,
        0x12, 0x26, 0xa0,
    ];
    const PPS: &[u8] = &[0x68, 0xce, 0x0f, 0xc8];
    const IDR_0: &[u8] = &[0x65, 0x88, 0x84, 0x3a, 0x26, 0x28, 0, 9, 2, 0xc9, 0xe0];
    const IDR_1: &[u8] = &[0x65, 0x62, 0x21, 0x0e, 0x89, 0x8a, 0, 2, 0x40, 0xb2, 0x78];
    const P_0: &[u8] = &[0x41, 0x9a, 0x20, 0x26, 0x9c];
    const P_1: &[u8] = &[0x41, 0x66, 0x88, 9, 0xa7];
    const AUD: &[u8] = &[9, 0x10];
    const SEI: &[u8] = &[6, 6, 1, 0xc4, 0x80];

    fn stream(units: &[&[u8]]) -> AnalysisSession {
        let mut raw = Vec::new();
        for (i, unit) in units.iter().enumerate() {
            if i % 2 == 0 {
                raw.push(0);
            }
            raw.extend_from_slice(&[0, 0, 1]);
            raw.extend_from_slice(unit);
        }
        AnalysisSession::from_source(
            ByteSource::from_bytes("slices.h264", Bytes::from(raw)),
            InputFormat::AnnexBH264,
        )
        .unwrap()
    }

    #[test]
    fn slices_share_picture_time_but_keep_individual_packet_and_nal_coordinates() {
        let units = [
            AUD,
            SPS,
            PPS,
            SEI,
            IDR_0,
            IDR_1,
            P_0,
            P_1,
            &[12, 0xff, 0x80],
            &[10, 0x80],
        ];
        let session = stream(&units);
        assert_eq!(session.frames.len(), 4);
        assert_eq!(session.summary.keyframe_count, 1);
        assert_eq!(session.packets.len(), units.len());
        assert_eq!(session.sub_units.len(), units.len());
        let mut offset = 0;
        for (i, (kind, dts, count)) in [
            (FrameKind::Config, 0, 2),
            (FrameKind::Config, 0, 1),
            (FrameKind::VideoKey, 0, 3),
            (FrameKind::VideoDelta, 33, 4),
        ]
        .into_iter()
        .enumerate()
        {
            let frame = &session.frames[i];
            assert_eq!((frame.kind, frame.dts_ms), (kind, dts));
            assert_eq!(frame.gop_index, u32::from(i >= 2));
            assert_eq!(frame.packet_ids.len(), count);
            assert_eq!(frame.sub_units.len(), count);
            let start = offset;
            for (&pid, &sid) in frame.packet_ids.iter().zip(&frame.sub_units) {
                let packet = session.packet(pid).unwrap();
                let unit = session.sub_unit(sid).unwrap();
                assert_eq!(packet.frame_id, Some(frame.id));
                assert_eq!(unit.frame_id, frame.id);
                assert_eq!(packet.arrival_us, dts * 1000);
                assert_eq!(packet.byte_range.start, offset);
                assert_eq!(packet.byte_range.end, unit.byte_range.end);
                assert_eq!(
                    session.source.slice(unit.byte_range.clone()).unwrap(),
                    units[pid.0 as usize]
                );
                offset = packet.byte_range.end;
            }
            assert_eq!(frame.byte_range, start..offset);
        }
        let export = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: 3,
                end_frame: 3,
                snap_to_gop_idr: true,
            },
        )
        .unwrap();
        assert_eq!(export.as_ref(), session.source.as_slice());

        let mut stack = session.resolve_lineage(EntityAnchor::Frame(FrameId(2)));
        assert_eq!(stack.active_node().unwrap().packet_id, Some(PacketId(4)));
        stack.step_sibling(0, 1);
        for mut selected in [
            stack,
            session.resolve_lineage(EntityAnchor::Packet(PacketId(5))),
            session.resolve_lineage(EntityAnchor::SubUnit(SubUnitId(5))),
        ] {
            for slot in &selected.slots {
                let node = slot.active_node().unwrap();
                assert_eq!(node.packet_id, Some(PacketId(5)));
                let view = inspect_lineage_node(&session, node).unwrap();
                let first = view.tree.find_by_path("first_mb_in_slice").unwrap();
                assert_eq!(first.value, SyntaxValue::UInt(2));
                assert_eq!(
                    first.span.start.byte,
                    if node.target == InspectTarget::AnnexB {
                        4
                    } else {
                        1
                    }
                );
            }
            selected.step_sibling(1, -1);
            assert_eq!(
                selected.slots[0].active_node().unwrap().packet_id,
                Some(PacketId(4))
            );
        }
    }

    #[test]
    fn broken_or_unknown_slices_and_explicit_boundaries_never_merge_pictures() {
        let unknown = stream(&[IDR_0, IDR_1]);
        assert_eq!(unknown.frames.len(), 2);
        let session = stream(&[SPS, PPS, IDR_0, &[0x65], IDR_1, AUD, IDR_0, &[], IDR_1, SEI]);
        assert_eq!(session.packets[7].frame_id, None);
        assert_eq!(session.frames.len(), 8);
        assert_eq!(session.frames[5].packet_ids, [PacketId(5), PacketId(6)]);
        assert_eq!(session.frames[6].packet_ids, [PacketId(8)]);
        assert_eq!(session.frames[7].kind, FrameKind::Script);
        assert_eq!(session.frames[7].duration_ms, None);
        assert_eq!(session.frames[6].dts_ms, 4 * 33);
        let export = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: 0,
                end_frame: 7,
                snap_to_gop_idr: false,
            },
        )
        .unwrap();
        assert_eq!(export.as_ref(), session.source.as_slice());
    }
}
