use codec_h26x::annexb::NalPlacement;
use wire_codec::nalu::find_annexb_nalu_ranges;

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    ingest::IngestDraft,
    model::{
        FrameId, FrameKind, MediaFrame, MediaTrack, PacketId, PacketRecord, SubUnitId, TrackId,
        TrackKind,
    },
    source::ByteSource,
};

/// Ingest a raw Annex-B elementary bitstream (`00 00 01` / `00 00 00 01` start-code delimited).
pub fn ingest_annexb(source: &ByteSource, is_hevc: bool) -> AnalyzerResult<IngestDraft> {
    ingest_annexb_observed(source, is_hevc, &mut ())
}

pub(super) fn ingest_annexb_observed(
    source: &ByteSource,
    is_hevc: bool,
    observer: &mut dyn crate::IndexObserver,
) -> AnalyzerResult<IngestDraft> {
    let bytes = source.as_slice();
    if bytes.is_empty() {
        return Err(AnalyzerError::EmptyInput("Annex-B"));
    }

    let mut nalu_ranges = find_annexb_nalu_ranges(bytes).peekable();
    if nalu_ranges.peek().is_none() {
        return Err(AnalyzerError::MissingNalUnits { bytes: bytes.len() });
    }

    let codec = if is_hevc {
        crate::codecs::HEVC
    } else {
        crate::codecs::AVC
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
            source_track_id: None,
            init_packet: None,
            container_info: None,
        }],
        ..Default::default()
    };

    let mut frame_dts_ms = 0i64;
    let mut indexed = false;
    let mut gop_index = 0u32;
    let mut avc = codec_h264::picture::PictureBoundary::default();
    let mut fields = FieldPairing::default();
    let mut hevc = codec_hevc::picture::PictureBoundary::default();

    for (full_range, nalu_range) in nalu_ranges {
        observer.checkpoint(crate::IndexPhase::Reading {
            offset: full_range.start,
            bytes: bytes.len(),
        })?;
        let nalu_bytes = &bytes[nalu_range.clone()];
        let packet_id = PacketId(draft.packets.len() as u32);
        let nal = source.slice_bytes(nalu_range.clone())?;
        let (placement, dimensions) = if is_hevc {
            (hevc.observe(nal), hevc.picture_dimensions())
        } else {
            let placement = avc.observe(nal);
            (
                fields.observe(&mut draft, &avc, nalu_bytes, placement),
                avc.picture_dimensions(),
            )
        };
        // Annex B has no sample entry. Describe the initial visible picture
        // without applying a later SPS retroactively to the whole track.
        let track = &mut draft.tracks[track_id.0 as usize];
        if track.width.is_none()
            && let Some((w, h)) = dimensions
        {
            track.width = Some(w);
            track.height = Some(h);
        }
        if nalu_bytes.is_empty() {
            // Keep a dangling or consecutive start code addressable without
            // synthesizing a picture or advancing the media clock.
            draft.packets.push(PacketRecord {
                id: packet_id,
                index: draft.packets.len(),
                arrival_us: frame_dts_ms.saturating_mul(1000),
                protocol: "Annex-B".into(),
                seq: Some(packet_id.0),
                byte_range: full_range,
                frame_id: None,
                extra_frame_ids: Vec::new(),
                inspect_target: crate::targets::ANNEX_B,
                summary: "Missing NAL unit after Annex-B start code".into(),
            });
            continue;
        }
        let frame_id = FrameId(draft.frames.len() as u32);
        let id = SubUnitId(draft.sub_units.len() as u32);
        let mut sample = super::NaluSample::default();
        let (mut unit, kind) = sample.index(id, frame_id, nalu_range.start, nalu_bytes, is_hevc);
        let picture = matches!(kind, FrameKind::VideoKey | FrameKind::VideoDelta);
        let starts_picture = picture && placement != NalPlacement::SamePicture;
        if starts_picture && kind == FrameKind::VideoKey {
            gop_index = gop_index.saturating_add(1);
        }
        let summary = unit.label.clone();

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
                is_corrupted: sample.damaged,
                is_error_propagated: false,
                summary: summary.clone(),
            });
        } else {
            let frame = draft.frames.last_mut().expect("prefix or previous slice");
            frame.is_corrupted |= sample.damaged;
            unit.frame_id = frame.id;
            frame.byte_range.end = full_range.end;
            frame.payload_range.end = nalu_range.end;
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
                    "{} ({} NALs, {}B)",
                    match (is_hevc, frame.kind) {
                        (true, FrameKind::VideoKey) => "HEVC IRAP access unit",
                        (true, _) => "HEVC non-IRAP access unit",
                        (false, FrameKind::VideoKey) => "H.264 IDR frame",
                        (false, _) => "H.264 non-IDR frame",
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
            inspect_target: crate::targets::ANNEX_B,
            summary,
        });
        draft.sub_units.push(unit);

        if starts_picture {
            indexed = true;
            frame_dts_ms += 33;
        }
    }

    if is_hevc {
        draft.container_configs.video_track = Some(Box::new(crate::TrackCapabilities {
            discovered: true,
            demux_supported: true,
            indexed,
            syntax_inspectable: true,
            preview_compatible: indexed,
            reason: (!indexed).then(crate::codecs::hevc_base_layer),
        }));
    }
    Ok(draft)
}

/// Annex B exposes two access units for a complementary pair. Delay
/// assigning intervening prefix NALs to either display record until the
/// next slice has selected its own parameter sets.
#[derive(Default)]
struct FieldPairing {
    pending: Option<(usize, codec_h264::slice::SliceHeader)>,
}

impl FieldPairing {
    fn observe(
        &mut self,
        draft: &mut IngestDraft,
        boundary: &codec_h264::picture::PictureBoundary,
        nal: &[u8],
        placement: NalPlacement,
    ) -> NalPlacement {
        use codec_h264::nalu_type::NALUType::*;
        let Some(&header) = nal.first() else {
            self.pending = None;
            return placement;
        };
        match codec_h264::nalu_type::NALUType::from_header_byte(header) {
            SPS | PPS | SPSExtension | AccessUnitDelimiter | SEI | FillerData => return placement,
            IDRSlice | NonIDRSlice if placement == NalPlacement::SamePicture => return placement,
            IDRSlice | NonIDRSlice => {}
            _ => {
                self.pending = None;
                return placement;
            }
        }
        let previous = self.pending.take();
        let Some(slice) = boundary
            .last_slice()
            .filter(|s| s.field_pic_flag == Some(true))
        else {
            return placement;
        };
        if let Some((index, first)) = previous
            && first.complementary_field(slice)
        {
            Self::attach_prefix(draft, index);
            return NalPlacement::SamePicture;
        }
        let index = draft.frames.len() - usize::from(placement == NalPlacement::AfterPrefix);
        self.pending = Some((index, slice.clone()));
        placement
    }

    fn attach_prefix(draft: &mut IngestDraft, index: usize) {
        if draft.frames.len() == index + 1 {
            return;
        }
        let prefix = draft.frames.split_off(index + 1);
        let first = &mut draft.frames[index];
        for frame in prefix {
            for unit in frame.sub_units {
                draft.sub_units[unit.0 as usize].frame_id = first.id;
                first.sub_units.push(unit);
            }
            for packet in frame.packet_ids {
                let record = &mut draft.packets[packet.0 as usize];
                record.frame_id = Some(first.id);
                record.arrival_us = first.dts_ms.saturating_mul(1000);
                first.packet_ids.push(packet);
            }
        }
    }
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

    fn framed(units: &[&[u8]]) -> Bytes {
        let mut raw = Vec::new();
        for (i, unit) in units.iter().enumerate() {
            if i % 2 == 0 {
                raw.push(0);
            }
            raw.extend_from_slice(&[0, 0, 1]);
            raw.extend_from_slice(unit);
        }
        Bytes::from(raw)
    }

    fn stream(format: InputFormat, units: &[&[u8]]) -> AnalysisSession {
        crate::Inputs::from_source(ByteSource::from_bytes("slices", framed(units)), format).unwrap()
    }

    #[test]
    fn unlabelled_streams_need_an_unambiguous_sequence_header() {
        use crate::{
            formats::{AVC_ANNEX_B, HEVC_ANNEX_B},
            ingest::detect::detect_format,
        };

        let hevc_aud: &[u8] = &[0x46, 1, 0x10];
        for (format, nals) in [
            (AVC_ANNEX_B, [AUD, SEI, SPS, PPS, IDR_0]),
            (
                HEVC_ANNEX_B,
                [hevc_aud, &[0x4e, 1, 0x80], HEVC_SPS, HEVC_PPS, HEVC_IDR0],
            ),
        ] {
            let input = framed(&nals);
            assert_eq!(detect_format(&input, None), format);
            let padded = Bytes::from([&[0, 0][..], &input].concat());
            for (source, offset) in [(input, 0), (padded, 2)] {
                let session = crate::Inputs::from_bytes("capture.bin", source, None).unwrap();
                assert_eq!(session.format, format);
                assert_eq!(session.packets[0].byte_range.start, offset);
                let size = if format == AVC_ANNEX_B { 32 } else { 128 };
                assert_eq!(
                    session.tracks[0].width.zip(session.tracks[0].height),
                    Some((size, size))
                );
            }
        }
        for sps in [SPS, HEVC_SPS] {
            for cut in 0..sps.len() {
                assert_eq!(
                    detect_format(&framed(&[&sps[..cut]]), None),
                    InputFormat::UNKNOWN,
                    "cut {cut}"
                );
            }
            let extra = [sps, &[0xff]].concat();
            assert_eq!(
                detect_format(&framed(&[&extra]), None),
                InputFormat::UNKNOWN
            );
            for outer in [&[0xb3, 0x14, 0, 0xc0][..], &[0xe0, 0, 4, 0x80, 0, 0]] {
                assert_eq!(
                    detect_format(&framed(&[outer, sps]), None),
                    InputFormat::UNKNOWN
                );
            }
        }
        for nals in [
            &[SPS, HEVC_SPS][..],
            &[AUD, IDR_0],
            &[hevc_aud, HEVC_IDR0],
            &[&[0x27, 0, 0, 0, 0xff, 0xc0]], // MPEG-2 slice resembling an AVC SPS
            &[&[0xb3, 0x14, 0x00, 0xc0, 0x23]], // MPEG-2 sequence header
            &[&[0xb0, 0x32, 0x02]],          // AVS3 sequence header
            &[&[0x00, 0x79, 0, 0x0d]],       // VVC SPS
        ] {
            assert_eq!(detect_format(&framed(nals), None), InputFormat::UNKNOWN);
        }
        let mut invalid = HEVC_SPS.to_vec();
        invalid[1] = 0;
        assert_eq!(
            detect_format(&framed(&[&invalid]), None),
            InputFormat::UNKNOWN
        );
        assert_eq!(detect_format(SPS, None), InputFormat::UNKNOWN);
        let partial = framed(&[hevc_aud, HEVC_IDR0]);
        assert_eq!(
            detect_format(&partial, Some(std::path::Path::new("partial.h265"))),
            HEVC_ANNEX_B
        );
    }

    #[test]
    fn field_pairs_keep_intervening_headers_and_each_slice_in_source_order() {
        let bytes = include_bytes!("../../../../codec/h264/tests/fixtures/paff-fields-cabac.264");
        let mut units: Vec<_> = find_annexb_nalu_ranges(bytes)
            .map(|(_, r)| &bytes[r])
            .collect();
        let first = units.iter().position(|n| n[0] & 31 == 5).unwrap();
        let pps = units[1];
        units.splice(first + 1..first + 1, [AUD, pps, SEI]);
        let s = stream(crate::formats::AVC_ANNEX_B, &units);
        let frames: Vec<_> = s
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .collect();
        assert_eq!(frames.len(), 7);
        let key = frames[0];
        assert_eq!(key.sub_units.len(), 5);
        assert_eq!(key.packet_ids.len(), 5);
        for (i, f) in frames.iter().enumerate() {
            assert_eq!(f.dts_ms, 33 * i as i64);
            assert_eq!(f.duration_ms, Some(33));
            let picture = s.picture_references(f.id).unwrap();
            assert_eq!(picture.slices.len(), 2);
            assert_eq!(picture.slices[0].sub_unit_id, f.sub_units[0]);
            assert_eq!(picture.slices[1].sub_unit_id, *f.sub_units.last().unwrap());
            for (&unit, &packet) in f.sub_units.iter().zip(&f.packet_ids) {
                let u = s.sub_unit(unit).unwrap();
                assert_eq!(u.frame_id, f.id);
                let p = &s.packets[packet.0 as usize];
                assert_eq!(p.frame_id, Some(f.id));
                assert_eq!(p.arrival_us, f.dts_ms * 1000);
                assert!(
                    p.byte_range.start <= u.byte_range.start
                        && u.byte_range.end <= p.byte_range.end
                );
                assert_eq!(
                    s.source.slice(u.byte_range.clone()).unwrap(),
                    units[unit.0 as usize]
                );
            }
        }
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
        let session = stream(crate::formats::AVC_ANNEX_B, &units);
        assert_eq!(session.frames.len(), 5);
        assert_eq!(session.summary.keyframe_count, 1);
        assert_eq!(session.packets.len(), units.len());
        assert_eq!(session.sub_units.len(), units.len());
        let mut offset = 0;
        for (i, (kind, dts, count)) in [
            (FrameKind::Script, 0, 1),
            (FrameKind::Config, 0, 1),
            (FrameKind::Config, 0, 1),
            (FrameKind::VideoKey, 0, 3),
            (FrameKind::VideoDelta, 33, 4),
        ]
        .into_iter()
        .enumerate()
        {
            let frame = &session.frames[i];
            assert_eq!((frame.kind, frame.dts_ms), (kind, dts));
            assert_eq!(frame.gop_index, u32::from(i >= 3));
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
                start_frame: 4,
                end_frame: 4,
                snap_to_gop_idr: true,
            },
        )
        .unwrap();
        assert_eq!(export.as_ref(), session.source.as_slice());

        let mut stack = session.resolve_lineage(EntityAnchor::Frame(FrameId(3)));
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
                    if node.target == crate::targets::ANNEX_B {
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
    fn annex_b_export_includes_only_the_selected_pictures_leading_delimiter() {
        let session = stream(
            crate::formats::AVC_ANNEX_B,
            &[
                AUD, SPS, PPS, IDR_0, IDR_1, P_0, AUD, SPS, PPS, SEI, IDR_0, IDR_1,
            ],
        );
        let key = session.frames.last().unwrap();
        assert_eq!(
            (key.kind, key.dts_ms, key.gop_index),
            (FrameKind::VideoKey, 66, 2)
        );
        let bytes = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: key.index,
                end_frame: key.index,
                snap_to_gop_idr: true,
            },
        )
        .unwrap();
        let raw = session.source.as_slice();
        let prior_config =
            &raw[session.packets[1].byte_range.start..session.packets[2].byte_range.end];
        let selected = &raw[session.packets[6].byte_range.start..];
        assert_eq!(bytes.as_ref(), [prior_config, selected].concat());
    }

    #[test]
    fn broken_or_unknown_slices_and_explicit_boundaries_never_merge_pictures() {
        let unknown = stream(crate::formats::AVC_ANNEX_B, &[IDR_0, IDR_1]);
        assert_eq!(unknown.frames.len(), 2);
        let session = stream(
            crate::formats::AVC_ANNEX_B,
            &[SPS, PPS, IDR_0, &[0x65], IDR_1, AUD, IDR_0, &[], IDR_1, SEI],
        );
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

    // libx265 ultrafast, 128x128 black, slices=2:bframes=0:aud=1:info=0.
    // FFmpeg trace_headers reports slice_segment_address=8 at bit 19 of
    // the second IDR segment and bit 18 of the second P segment.
    const HEVC_SPS: &[u8] = &[
        0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0, 0x1e, 0xa0, 0x10, 0x20, 0x20,
        0x59, 0x6e, 0x92, 0x93, 0xb, 0xc0, 0x5a, 2, 0, 0, 3, 0, 2, 0, 0, 3, 0, 0x30, 0x10,
    ];
    const HEVC_PPS: &[u8] = &[0x44, 1, 0xc0, 0x73, 0xc1, 9];
    const HEVC_IDR0: &[u8] = &[
        0x28, 1, 0xac, 0x72, 0x23, 0xc0, 7, 0x1f, 0xff, 0xc4, 0x32, 0x5a, 0x91, 0x40, 0x12, 0x16,
        0x2b, 0xe0,
    ];
    const HEVC_P0: &[u8] = &[
        2, 1, 0xd0, 9, 0x78, 0x83, 0x92, 0x60, 0x9f, 0x84, 0x22, 0xa0,
    ];
    const HEVC_P8: &[u8] = &[
        2, 1, 0x61, 0, 0x97, 0x88, 0x39, 0x26, 0x9f, 0x84, 0x22, 0xa0,
    ];

    #[test]
    fn track_size_comes_from_the_first_resolved_picture() {
        for (format, parameters, idr, size) in [
            (crate::formats::AVC_ANNEX_B, [SPS, PPS], IDR_0, 32),
            (
                crate::formats::HEVC_ANNEX_B,
                [HEVC_SPS, HEVC_PPS],
                HEVC_IDR0,
                128,
            ),
        ] {
            let dimensions = |nals: &[&[u8]]| {
                let session = stream(format, nals);
                let track = &session.tracks[0];
                track.width.zip(track.height)
            };
            assert_eq!(dimensions(&[idr]), None);
            assert_eq!(dimensions(&parameters), None);
            let [sps, pps] = parameters;
            assert_eq!(dimensions(&[sps, pps, idr]), Some((size, size)));
            assert_eq!(dimensions(&[idr, sps, pps, idr, sps]), Some((size, size)));
        }
    }

    #[test]
    fn annex_b_track_reports_the_visible_crop_without_a_decoder() {
        for (name, stream, size) in [
            (
                "cropped.h264",
                include_bytes!("../../../decode/tests/avc_cabac.h264").as_slice(),
                (62, 46),
            ),
            (
                "cropped.h265",
                include_bytes!("../../../decode/tests/open_gop.h265").as_slice(),
                (94, 62),
            ),
        ] {
            let s = crate::Inputs::from_bytes(name, Bytes::from_static(stream), None).unwrap();
            let track = &s.tracks[0];
            assert_eq!(track.width.zip(track.height), Some(size));
        }
    }

    #[test]
    fn annex_b_padding_belongs_to_the_packet_but_not_the_parameter_set() {
        for (format, units) in [
            (crate::formats::AVC_ANNEX_B, [SPS, PPS, IDR_0]),
            (
                crate::formats::HEVC_ANNEX_B,
                [HEVC_SPS, HEVC_PPS, HEVC_IDR0],
            ),
        ] {
            for padding in [1, 2, 4, 33] {
                let mut bytes = Vec::new();
                for nal in units {
                    bytes.extend_from_slice(&[0, 0, 0, 1]);
                    bytes.extend_from_slice(nal);
                    bytes.resize(bytes.len() + padding, 0);
                }
                let source = ByteSource::from_bytes("padded", Bytes::from(bytes));
                let session = crate::Inputs::from_source(source, format).unwrap();
                assert_eq!(session.picture_references(FrameId(2)).unwrap().poc, 0);
                let mut start = 0;
                for (i, nal) in units.iter().enumerate() {
                    let end = start + 4 + nal.len();
                    let packet = &session.packets[i];
                    assert_eq!(packet.byte_range, start..end + padding);
                    assert_eq!(session.sub_units[i].byte_range, start + 4..end);
                    let stack = session.resolve_lineage(EntityAnchor::Packet(packet.id));
                    let view =
                        inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
                    let span = |field| view.tree.find_by_path(field).unwrap().span.byte_range();
                    let unit = session.sub_units[i].id;
                    let region = view.region_for_unit(&session, unit);
                    if i == 2 {
                        let region = region.expect("the payload of a coded slice is expandable");
                        assert_eq!(region.start, 4);
                        assert_eq!(view.unit_region(&session, region.branch), Some(region));
                        assert!(
                            view.region_for_unit(&session, session.sub_units[0].id)
                                .is_none()
                        );
                    } else {
                        assert!(region.is_none(), "parameter sets have no slice data");
                    }
                    assert_eq!(span("payload"), 4..4 + nal.len());
                    assert_eq!(
                        span("trailing_zero_8bits"),
                        4 + nal.len()..4 + nal.len() + padding
                    );
                    start = end + padding;
                }
                let export = export_sample_bytes(
                    &session,
                    ExportRange {
                        start_frame: 2,
                        end_frame: 2,
                        snap_to_gop_idr: true,
                    },
                )
                .unwrap();
                assert_eq!(export.as_ref(), session.source.as_slice());
            }
        }
    }

    #[test]
    fn hevc_filler_between_segments_keeps_one_picture_and_one_timestamp() {
        let filler = &[0x4c, 1, 0xff, 0x80][..];
        let session = stream(
            crate::formats::HEVC_ANNEX_B,
            &[HEVC_SPS, HEVC_PPS, HEVC_IDR0, HEVC_P0, filler, HEVC_P8],
        );
        assert_eq!(session.frames.len(), 4);
        let picture = session.picture_references(FrameId(3)).unwrap();
        assert_eq!(picture.slices.len(), 2);
        assert_eq!(picture.slices[1].sub_unit_id, SubUnitId(5));
        for packet in session.packets.range(3..) {
            assert_eq!(packet.frame_id, Some(FrameId(3)));
            assert_eq!(packet.arrival_us, 33_000);
        }
    }

    #[test]
    fn hevc_access_units_keep_prefix_suffix_segment_coordinates_and_export_bytes() {
        let units: &[&[u8]] = &[
            &[0x46, 1, 0x10],
            &[
                0x40, 1, 0xc, 1, 0xff, 0xff, 1, 0x60, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0, 0x1e,
                0xba, 2, 0x40,
            ],
            HEVC_SPS,
            HEVC_PPS,
            &[0x4e, 1, 6, 1, 0xd0, 0x80], // prefix SEI
            HEVC_IDR0,
            &[
                0x28, 1, 0x30, 0xc7, 0x22, 0x3c, 7, 0x1f, 0xff, 0xc4, 0x32, 0x5a, 0x91, 0x40, 0x12,
                0x16, 0x2b, 0xe0,
            ],
            &[0x50, 1, 144, 4, 3, 0xe8, 1, 0x90, 0x80], // suffix SEI
            &[0x46, 1, 0x30],
            HEVC_P0,
            HEVC_P8,
            &[0x4c, 1, 0xff, 0x80], // filler
            &[0x48, 1],             // EOS
            &[0x4a, 1],             // EOB
            &[],                    // dangling start code
        ];
        let session = stream(crate::formats::HEVC_ANNEX_B, units);
        assert_eq!(session.frames.len(), 6);
        assert_eq!(session.summary.keyframe_count, 1);
        assert_eq!(session.packets.len(), units.len());
        assert_eq!(session.sub_units.len(), units.len() - 1);
        for i in 0..4 {
            let frame = &session.frames[i];
            let kind = if i == 0 {
                FrameKind::Script
            } else {
                FrameKind::Config
            };
            assert_eq!((frame.kind, frame.duration_ms), (kind, None));
            assert_eq!(frame.packet_ids, [PacketId(i as u32)]);
            assert_eq!(frame.sub_units, [SubUnitId(i as u32)]);
        }
        for (index, kind, dts, poc, start, end, bit) in [
            (4, FrameKind::VideoKey, 0, 0, 4, 8, 3),
            (5, FrameKind::VideoDelta, 33, 1, 8, 14, 2),
        ] {
            let frame = &session.frames[index];
            assert_eq!((frame.kind, frame.dts_ms, frame.gop_index), (kind, dts, 1));
            let picture = session.picture_references(frame.id).unwrap();
            assert_eq!(picture.slices.len(), 2);
            assert_eq!(picture.poc, poc);
            for (slice, id) in picture.slices.iter().zip([start + 1, start + 2]) {
                assert_eq!(slice.sub_unit_id, SubUnitId(id));
                if kind == FrameKind::VideoDelta {
                    assert_eq!(slice.lists[0], [Some(FrameId(4))]);
                } else {
                    assert!(slice.lists[0].is_empty());
                }
            }
            assert_eq!(
                frame.packet_ids,
                (start..end).map(PacketId).collect::<Vec<_>>()
            );
            let mut stack = session.resolve_lineage(EntityAnchor::Frame(frame.id));
            assert_eq!(
                stack.active_node().unwrap().packet_id,
                Some(PacketId(start + 1))
            );
            stack.step_sibling(1, 1);
            let packet = PacketId(start + 2);
            assert_eq!(
                stack,
                session.resolve_lineage(EntityAnchor::SubUnit(SubUnitId(packet.0)))
            );
            for slot in &stack.slots {
                let node = slot.active_node().unwrap();
                assert_eq!(node.packet_id, Some(packet));
                let view = inspect_lineage_node(&session, node).unwrap();
                let address = view.tree.find_by_path("slice_segment_address").unwrap();
                assert_eq!(address.value, SyntaxValue::UInt(8));
                let offset = if node.target == crate::targets::ANNEX_B {
                    4
                } else {
                    0
                };
                assert_eq!(address.span.start, wire_codec::BitPos::new(offset + 2, bit));
                assert_eq!(&view.raw_bytes[offset as usize..], units[packet.0 as usize]);
            }
        }
        let export = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: 5,
                end_frame: 5,
                snap_to_gop_idr: true,
            },
        )
        .unwrap();
        assert_eq!(export.as_ref(), session.source.as_slice());
    }

    #[test]
    fn hevc_dependent_segments_inherit_the_independent_slices_references() {
        // x265 PPS with dependent segments enabled. FFmpeg trace_headers
        // confirms the synthetic segment headers have addresses 8 and 12.
        let session = stream(
            crate::formats::HEVC_ANNEX_B,
            &[
                HEVC_SPS,
                &[0x44, 1, 0xe0, 0x73, 0xc1, 9],
                HEVC_IDR0,
                HEVC_P0,
                &[2, 1, 0x71, 0x80, 0x9f, 0x84, 0x22, 0xa0],
                &[2, 1, 0x79, 0x80, 0x9f, 0x84, 0x22, 0xa0],
            ],
        );
        assert_eq!(session.frames.len(), 4);
        let picture = session.picture_references(FrameId(3)).unwrap();
        assert_eq!(picture.slices.len(), 3);
        for (i, slice) in picture.slices.iter().enumerate() {
            assert_eq!(slice.sub_unit_id, SubUnitId(i as u32 + 3));
            assert_eq!(slice.dependent, i > 0);
            assert_eq!(slice.lists[0], [Some(FrameId(2))]);
        }
    }

    #[test]
    fn hevc_only_bla_idr_and_cra_open_gops() {
        use codec_hevc::nalu::{HevcNaluHeader, HevcNaluType};

        // Types 22 and 23 are reserved even though is_irap() includes them.
        for ty in 16..=23 {
            let nal = HevcNaluHeader::new(HevcNaluType::try_from_u8(ty).unwrap()).to_bytes();
            let session = stream(crate::formats::HEVC_ANNEX_B, &[&[0x50, 1, 0x80], &nal]);
            let orphan = &session.frames[0];
            assert_eq!((orphan.kind, orphan.duration_ms), (FrameKind::Script, None));
            let frame = &session.frames[1];
            assert_eq!(frame.dts_ms, 0);
            assert_eq!(frame.kind == FrameKind::VideoKey, ty <= 21);
            assert_eq!(frame.gop_index, u32::from(ty <= 21));
        }
    }

    #[test]
    fn hevc_preview_reports_external_or_missing_base_pictures_without_a_sample_entry() {
        use codec_hevc::params::HevcVps;
        use wire_codec::WireEncode;

        let upper = &[0x26, 9, 0x80][..];
        for (internal, has_base) in [(false, true), (true, true), (true, false)] {
            let vps = HevcVps {
                base_layer_internal_flag: internal,
                ..Default::default()
            }
            .to_nalu()
            .encode_to_bytes()
            .unwrap();
            let mut units = vec![vps.as_ref(), HEVC_SPS, HEVC_PPS, upper];
            if has_base {
                units.push(HEVC_IDR0);
            }
            let s = stream(crate::formats::HEVC_ANNEX_B, &units);
            let caps = s.track_capabilities(s.tracks[0].id).unwrap();
            assert!(caps.discovered && caps.demux_supported && caps.syntax_inspectable);
            assert_eq!(caps.indexed, has_base);
            assert_eq!(caps.preview_compatible, internal && has_base);
            assert_eq!(
                caps.reason,
                (!(internal && has_base)).then(crate::codecs::hevc_base_layer)
            );
        }
    }

    #[test]
    fn hevc_foreign_layers_keep_their_bytes_without_splitting_the_base_picture() {
        let enhancement = &[0x26, 9, 0x80][..]; // layer 1 IDR
        let upper_pps = &[0x45, 9, 0xc0][..]; // layer 33
        let units: &[&[u8]] = &[
            HEVC_SPS,
            HEVC_PPS,
            &[0x46, 1, 0x30],
            upper_pps,
            HEVC_IDR0,
            enhancement,
            HEVC_P0,
            enhancement,
            HEVC_P8,
        ];
        let session = stream(crate::formats::HEVC_ANNEX_B, units);
        assert_eq!(session.frames.len(), 4);
        assert_eq!(session.summary.keyframe_count, 1);
        assert_eq!(session.sub_units.len(), units.len());
        let key = &session.frames[2];
        let delta = &session.frames[3];
        assert_eq!(
            (key.kind, key.dts_ms, key.sub_units.len()),
            (FrameKind::VideoKey, 0, 4)
        );
        assert_eq!(
            (delta.kind, delta.dts_ms, delta.gop_index),
            (FrameKind::VideoDelta, 33, 1)
        );
        assert_eq!(delta.packet_ids.len(), 3);
        let picture = session.picture_references(delta.id).unwrap();
        assert_eq!(picture.slices.len(), 2);
        assert_eq!(picture.slices[1].sub_unit_id, SubUnitId(8));
        for (i, unit) in session.sub_units.iter().enumerate() {
            assert_eq!(
                &session.source.as_slice()[unit.byte_range.clone()],
                units[i]
            );
            assert_eq!(session.packets[i].frame_id, Some(unit.frame_id));
        }
        assert!(session.sub_units[3].label.contains("layer 33"));
        let exported = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: 3,
                end_frame: 3,
                snap_to_gop_idr: true,
            },
        )
        .unwrap();
        assert_eq!(exported.as_ref(), session.source.as_slice());

        let upper = stream(crate::formats::HEVC_ANNEX_B, &[upper_pps, enhancement]);
        assert_eq!(upper.summary.keyframe_count, 0);
        assert!(upper.frames.iter().all(|f| f.kind == FrameKind::Script
            && f.duration_ms.is_none()
            && f.dts_ms == 0
            && upper.picture_references(f.id).is_none()));
    }

    #[test]
    fn invalid_nal_headers_mark_their_record_without_losing_the_wire_unit() {
        for (format, bad) in [
            (crate::formats::HEVC_ANNEX_B, &[0x46, 0x00, 0x50][..]),
            (crate::formats::HEVC_ANNEX_B, &[0xc6, 0x01, 0x50]),
            (crate::formats::AVC_ANNEX_B, &[0x89, 0xf0]),
        ] {
            let session = stream(format, &[bad]);
            let frame = &session.frames[0];
            assert!(frame.is_corrupted, "{bad:x?}");
            let unit = session.sub_unit(frame.sub_units[0]).unwrap();
            assert_eq!(session.source.slice(unit.byte_range.clone()).unwrap(), bad);
        }
    }

    #[test]
    fn hevc_missing_or_incompatible_segments_break_grouping() {
        let unknown = stream(crate::formats::HEVC_ANNEX_B, &[HEVC_P0, HEVC_P8]);
        assert_eq!(unknown.frames.len(), 2);
        let mut temporal = HEVC_P8.to_vec();
        temporal[1] = 2;
        for invalid in [
            &HEVC_P8[..3],
            &temporal,
            &[
                2, 1, 0x61, 1, 0x1f, 0xe2, 0xe, 0x49, 0x80, 0x9f, 0x84, 0x22, 0xa0,
            ], // POC 2
        ] {
            let session = stream(
                crate::formats::HEVC_ANNEX_B,
                &[HEVC_SPS, HEVC_PPS, HEVC_P0, invalid, HEVC_P8],
            );
            assert_eq!(session.frames.len(), 5, "{invalid:x?}");
        }
        let repeated = stream(
            crate::formats::HEVC_ANNEX_B,
            &[HEVC_SPS, HEVC_PPS, HEVC_P0, HEVC_P8, HEVC_P8],
        );
        assert_eq!(repeated.frames.len(), 4);
    }
}
