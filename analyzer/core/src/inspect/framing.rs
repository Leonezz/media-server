//! Inspect the container in packet coordinates, then offset the codec trace once.
use crate::{AnalysisSession, CodecKind, InspectTarget};
use codec_av1::obu::Av1ObuStream;
use codec_h26x::annexb::AnnexB;
use codec_h264::nalu::NalUnit;
use codec_hevc::nalu::HevcNalUnit;
use codec_vp8::frame::Vp8Frame;
use codec_vp9::superframe::Vp9Superframe;
use ivf_formats::{IvfFrame, IvfHeader};
use tokio_util::bytes::Bytes;
use wire_codec::{
    ByteCursor, StructSchema, SyntaxTree, WireCodecError, WireInspect, WireInspectWith, WireSchema,
};

/// The format decoder consumes the fixed header. The file's DataOffset
/// also accounts for any extension, which belongs to this same tree.
#[derive(WireSchema)]
#[wire(name = "flv_header")]
#[wire_transient(extension)]
pub(super) struct FileHeader;

impl WireInspect for FileHeader {
    type Error = flv_formats::errors::FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        use flv_formats::header::FLVHeader;
        let header = FLVHeader::decode_wire(c)?;
        let extension = (header.data_offset() as usize).saturating_sub(FLVHeader::LEN);
        if extension > 0 {
            c.advance(Self::F.extension, extension)?;
        }
        Ok(Self)
    }
}

#[derive(WireSchema)]
#[wire(name = "flv")]
pub(super) struct BackPointer {
    #[wire(unit = "bytes")]
    previous_tag_size: u32,
}

impl WireInspect for BackPointer {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Ok(Self {
            previous_tag_size: c.u32_be(Self::F.previous_tag_size)?,
        })
    }
}

pub(super) fn previous_size(
    session: &AnalysisSession,
    backing: &crate::ByteBacking,
    slice: &Bytes,
) -> (Bytes, SyntaxTree, Option<String>) {
    let report = BackPointer::inspect_bytes(slice.clone());
    let error = match report.parsed {
        Err(e) => Some(e.to_string()),
        Ok(value) => {
            let expected = match backing {
                crate::ByteBacking::StreamSlice { layer_range, .. } => {
                    session.source_gap(layer_range.start).and_then(|(_, n)| n)
                }
                _ => None,
            };
            expected
                .filter(|&n| n != value.previous_tag_size as usize)
                .map(|n| {
                    format!(
                        "PreviousTagSize is {} B, expected {n} B",
                        value.previous_tag_size
                    )
                })
        }
    };
    (slice.clone(), report.tree, error)
}

#[derive(WireSchema)]
#[wire(name = "source")]
#[wire_transient(unparsed)]
pub(super) struct Raw;

impl WireInspect for Raw {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        if c.has_remaining() {
            c.remaining_bytes(Self::F.unparsed);
        }
        Ok(Self)
    }
}

pub(super) fn inspect(
    session: &AnalysisSession,
    target: InspectTarget,
    slice: &Bytes,
    frame: Option<crate::FrameId>,
    parameters: &super::VideoParameters,
) -> (Bytes, SyntaxTree, Option<String>) {
    let (raw, mut tree, error) = match target {
        InspectTarget::IvfHeader => {
            return super::from_report(slice, IvfHeader::inspect_bytes(slice.clone()));
        }
        InspectTarget::IvfFrame => {
            super::from_report(slice, IvfFrame::inspect_bytes(slice.clone()))
        }
        InspectTarget::AnnexB => super::from_report(
            slice,
            AnnexB::inspect_bytes_with(slice.clone(), AnnexB::payload_range(slice)),
        ),
        _ => unreachable!("framing target"),
    };
    // Even a truncated payload has a span covering precisely the received bytes.
    let Some(payload) = tree.find_by_path("payload") else {
        return (raw, tree, error);
    };
    let range = payload.span.byte_range();
    if range.is_empty() && error.is_some() {
        return (raw, tree, error);
    }
    let offset = range.start as u32;
    let body = raw.slice(range);
    let codec = frame.and_then(|id| session.frame(id)).map(|f| &f.codec);
    let (subtree, codec_error) = match codec {
        Some(CodecKind::H264) => super::trace(NalUnit::inspect_bytes_with(body, parameters.avc())),
        Some(CodecKind::Hevc) => {
            super::trace(HevcNalUnit::inspect_bytes_with(body, parameters.hevc()))
        }
        Some(CodecKind::Vp8) => super::trace(Vp8Frame::inspect_bytes(body)),
        Some(CodecKind::Vp9) => super::trace(Vp9Superframe::inspect_sample(body)),
        Some(CodecKind::Av1) => super::trace(Av1ObuStream::inspect_bytes(body)),
        _ => return (raw, tree, error),
    };
    tree.mount_subtree(payload.id, offset, subtree);
    (raw, tree, error.or(codec_error))
}

#[cfg(test)]
mod tests {
    use ivf_formats::IvfHeaderError;
    use std::ops::Range;

    use tokio_util::bytes::{BufMut, BytesMut};
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue};

    use super::*;
    use crate::{
        ByteSource, EntityAnchor, ExportRange, FrameId, InputFormat, InspectView, PacketId,
        export_sample_bytes, inspect_lineage_node,
    };

    fn view(session: &AnalysisSession, anchor: EntityAnchor) -> InspectView {
        let lineage = session.resolve_lineage(anchor);
        inspect_lineage_node(session, lineage.active_node().unwrap()).unwrap()
    }

    #[test]
    fn back_pointer_values_remain_inspectable_on_mismatch_and_unknown_data_is_bounded() {
        let mut bytes = crate::demo::build_demo_flv_bytes().to_vec();
        let end = bytes.len();
        bytes[end - 4..].copy_from_slice(&17u32.to_be_bytes());
        // Keep it shorter than a tag header, so it is a genuinely unparsed tail.
        bytes.extend_from_slice(b"tail");
        let session = AnalysisSession::from_bytes("test.flv", bytes.into(), None).unwrap();
        let v = view(&session, session.media_byte_anchor(end - 2).unwrap());
        assert_eq!(v.target, InspectTarget::FlvPreviousTagSize);
        let field = v.tree.find_by_path("previous_tag_size").unwrap();
        assert_eq!(field.value, SyntaxValue::UInt(17));
        assert!(v.error_message.unwrap().contains("expected"));
        assert_eq!(session.anchor_at_offset(end), None);
        let v = view(&session, session.media_byte_anchor(end + 2).unwrap());
        assert_eq!(v.raw_bytes.as_ref(), b"tail");
        assert_eq!(
            v.tree.find_by_path("unparsed").unwrap().span.byte_range(),
            0..4
        );
    }

    fn packet(session: &AnalysisSession, index: u32) -> InspectView {
        view(session, EntityAnchor::Packet(PacketId(index)))
    }

    fn span(view: &InspectView, path: &str) -> Range<usize> {
        view.tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"))
            .span
            .byte_range()
    }

    fn ivf(fourcc: &[u8; 4], payload: &[u8]) -> Bytes {
        let mut b = BytesMut::new();
        b.extend_from_slice(b"DKIF");
        b.put_u16_le(0);
        b.put_u16_le(34);
        b.extend_from_slice(fourcc);
        b.put_u16_le(640);
        b.put_u16_le(360);
        b.put_u32_le(30_000);
        b.put_u32_le(1_001);
        b.put_u32_le(1);
        b.put_u32_le(0);
        b.extend_from_slice(b"EX");
        b.put_u32_le(payload.len() as u32);
        b.put_u64_le(7);
        b.extend_from_slice(payload);
        b.freeze()
    }

    #[test]
    fn annex_b_preserves_prefix_and_offsets_nal_bits_and_escapes() {
        let bytes = Bytes::from_static(&[
            0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 1, 0x10, 0, 0, 3,
            0, 0x10, 0, 0, 3, 3, 0xc0, 0xf1, 0x83, 0x19, 0x60, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0,
            0, 1,
        ]);
        let session = AnalysisSession::from_source(
            ByteSource::from_bytes("avc", bytes),
            InputFormat::AnnexBH264,
        )
        .unwrap();
        assert_eq!(session.frames.len(), 2);
        let sps = packet(&session, 0);
        assert_eq!(sps.target, InspectTarget::AnnexB);
        assert_eq!(span(&sps, "start_code"), 0..4);
        assert_eq!(span(&sps, "nal_unit_type"), 4..5);
        assert!(sps.tree.ebsp_escapes.contains(&18));
        let idr = packet(&session, 1);
        assert_eq!(span(&idr, "start_code"), 0..3);
        assert_eq!(span(&idr, "nal_unit_type"), 3..4);
        assert_eq!(span(&idr, "body"), 4..7);
        let dangling = packet(&session, 2);
        assert!(dangling.error_message.is_some());
        assert_eq!(span(&dangling, "start_code"), 0..3);
        assert!(session.packets[2].frame_id.is_none());
    }

    #[test]
    fn annex_b_hevc_sei_timing_uses_only_preceding_sps() {
        // libx265 64x64 at 25 fps, GOP 12, 200k bitrate, 400k VBV, hrd=1.
        // Repeat the same picture timing before the SPS to check random access.
        let timing = [0x4e, 1, 1, 2, 1, 0x0a, 0x80];
        let sps = [
            0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0, 0x3c, 0xa0, 0x20, 0x81, 5,
            0x96, 0x56, 0x69, 0x24, 0xca, 0xf0, 0x16, 0x80, 0x80, 0, 0, 3, 0, 0x80, 0, 0, 0x0c,
            0xb0, 0x0e, 0x67, 0x2f, 0, 0x18, 0x6a, 0, 0x30, 0xd6, 0x40,
        ];
        let buffering = [0x4e, 1, 0, 7, 0x80, 4, 0x1e, 0xb0, 0x15, 0xf9, 0x10, 0x80];
        let mut bytes = BytesMut::new();
        let suffix = [0x50, 1, 144, 4, 0x03, 0xe8, 1, 0x90, 0x80];
        for nal in [timing.as_slice(), &sps, &buffering, &timing, &suffix] {
            bytes.extend_from_slice(&[0, 0, 1]);
            bytes.extend_from_slice(nal);
        }
        let session = AnalysisSession::from_source(
            ByteSource::from_bytes("timing.hevc", bytes.freeze()),
            InputFormat::AnnexBHevc,
        )
        .unwrap();
        // FFmpeg trace_headers positions are relative to the NAL header.
        for (i, name, bit, width, value) in [
            (3, "au_cpb_removal_delay_minus1", 32, 8, 1),
            (3, "pic_dpb_output_delay", 40, 6, 2),
            (2, "nal_initial_cpb_removal_delay", 43, 20, 135_000),
            (2, "nal_initial_cpb_removal_offset", 63, 20, 45_000),
        ] {
            let p = packet(&session, i);
            let field = p.tree.find_by_path(name).unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(value));
            assert_eq!(field.span.effective_bits, width);
            let pos = BitPos::from_total_bits(3, bit);
            assert_eq!(field.span.start, pos);
            assert_eq!(p.tree.node_at_bit(pos), BitHit::Node(field.id));
        }
        assert!(session.sub_units[3].label.contains("Prefix SEI"));
        assert!(session.sub_units[4].label.contains("Suffix SEI"));
        let metadata = packet(&session, 4);
        assert_eq!(span(&metadata, "max_content_light_level"), 7..9);
        let early = packet(&session, 0);
        assert!(early.tree.find_by_path("pic_dpb_output_delay").is_none());
        assert_eq!(span(&early, "payload_bytes"), 7..9);
    }

    #[test]
    fn hevc_and_bare_nal_use_the_actual_header_position() {
        for (data, offset) in [
            (&[0, 0, 1, 0x26, 1, 0x80][..], 3),
            (&[0x26, 1, 0x80][..], 0),
        ] {
            let session = AnalysisSession::from_source(
                ByteSource::from_bytes("hevc", Bytes::copy_from_slice(data)),
                InputFormat::AnnexBHevc,
            )
            .unwrap();
            let nal = packet(&session, 0);
            assert!(nal.error_message.is_none());
            assert_eq!(span(&nal, "nal_unit_type"), offset..offset + 1);
            assert_eq!(span(&nal, "payload"), offset..data.len());
        }
    }

    #[test]
    fn ivf_header_extension_and_multiple_obus_have_packet_local_offsets() {
        let bytes = ivf(b"AV01", &[0x12, 0, 0x32, 2, 0xab, 0xcd]);
        let session = AnalysisSession::from_bytes("multi.ivf", bytes.clone(), None).unwrap();
        let header = view(&session, EntityAnchor::ContainerHeader);
        assert_eq!(header.target, InspectTarget::IvfHeader);
        assert_eq!(header.raw_bytes, bytes.slice(..34));
        assert_eq!(span(&header, "fourcc"), 8..12);
        assert_eq!(span(&header, "extension"), 32..34);
        assert_eq!(session.frames[0].payload_range, 46..52);
        assert_eq!(session.sub_units[1].byte_range, 48..52);
        let frame = packet(&session, 0);
        assert_eq!(frame.target, InspectTarget::IvfFrame);
        assert_eq!(frame.raw_bytes, bytes.slice(34..));
        assert_eq!(
            view(&session, EntityAnchor::Frame(FrameId(0))).target,
            frame.target
        );
        assert!(frame.error_message.is_none());
        assert_eq!(span(&frame, "frame_size"), 0..4);
        assert_eq!(span(&frame, "timestamp"), 4..12);
        assert_eq!(span(&frame, "payload"), 12..18);
        assert_eq!(span(&frame, "obu[0]"), 12..14);
        assert_eq!(span(&frame, "obu[1]"), 14..18);
        let body = frame.tree.find_by_path("obu[1].payload").unwrap();
        assert_eq!(body.value, SyntaxValue::BytesRange { start: 16, len: 2 });
        assert_eq!(
            frame.tree.node_at_bit(BitPos::from_byte(17)),
            BitHit::Node(body.id)
        );
        let sample = export_sample_bytes(
            &session,
            ExportRange {
                start_frame: 0,
                end_frame: 0,
                snap_to_gop_idr: false,
            },
        )
        .unwrap();
        assert_eq!(sample, bytes);
    }

    #[test]
    fn ivf_invalid_clocks_preserve_the_source_without_synthesizing_a_timeline() {
        let raw = ivf(b"VP90", &[0x88]);
        for field in [16..20, 20..24] {
            let mut bytes = raw.to_vec();
            bytes[field].fill(0);
            bytes[38..46].copy_from_slice(&u64::MAX.to_le_bytes());
            let session = AnalysisSession::from_bytes("clock.ivf", bytes.into(), None).unwrap();
            assert_eq!(session.frames.len(), 1);
            assert_eq!(session.ivf_record(FrameId(0)).unwrap().timestamp, u64::MAX);
            assert!(session.frame_time(FrameId(0)).is_none());
            assert_eq!(session.frames[0].duration_ms, None);
            assert!(session.nearest_decode_time(0).is_none());
            assert!(
                session
                    .nearest_presentation(session.tracks[0].id, 0)
                    .is_none()
            );
            assert!(
                session
                    .diagnostics
                    .iter()
                    .any(|i| i.code == "IVF_INVALID_TIMEBASE")
            );
            let packet = packet(&session, 0);
            assert_eq!(
                packet.tree.find_by_path("timestamp").unwrap().value,
                SyntaxValue::UInt(u64::MAX)
            );
        }
    }

    #[test]
    fn ivf_record_spacing_is_not_a_declared_duration() {
        let raw = ivf(b"VP90", &[0x88]);
        let mut bytes = raw.to_vec();
        bytes[24..28].copy_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&raw[34..]);
        bytes[51..59].copy_from_slice(&12u64.to_le_bytes());
        let session = AnalysisSession::from_bytes("vfr.ivf", bytes.into(), None).unwrap();
        let t = session.frame_time(FrameId(1)).unwrap();
        assert_eq!((t.ticks, t.numerator, t.denominator), (12, 1001, 30000));
        assert_eq!(session.frames[1].duration_ms, None);
        assert_eq!(session.frames[0].duration_ms, None);
    }

    #[test]
    fn ivf_rejects_a_declared_header_smaller_than_its_fixed_fields() {
        for size in [0u16, 16, 31] {
            let mut raw = ivf(b"VP90", &[0x88]).to_vec();
            raw[6..8].copy_from_slice(&size.to_le_bytes());
            let raw = Bytes::from(raw);
            let (report, rest) = IvfHeader::inspect_prefix(raw.clone());
            assert!(
                matches!(report.parsed, Err(IvfHeaderError::HeaderSize { declared }) if declared == size)
            );
            assert_eq!(rest, raw.slice(8..));
            let field = report.tree.find_by_path("header_size").unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(field.value, SyntaxValue::UInt(u64::from(size)));
            assert_eq!(field.span.byte_range(), 6..8);
            let error = AnalysisSession::from_bytes("bad.ivf", raw, None).unwrap_err();
            assert!(error.public_message().contains(&format!(
                "ivf.header_size byte_offset=6 declared={size} minimum=32"
            )));
            assert!(error.to_string().contains("header_size"));
        }
    }

    #[test]
    fn ivf_header_validation_preserves_unsigned_sizes_and_prefix_progress() {
        for (bytes, field, status, consumed) in [
            (
                b"FAKEprivate".as_slice(),
                "signature",
                NodeStatus::Invalid,
                4,
            ),
            (b"DKIF\0\0\x20", "header_size", NodeStatus::Truncated, 6),
        ] {
            let mut cursor = wire_codec::ByteReader::from_slice(bytes);
            let plain = IvfHeader::decode_wire(&mut cursor).err().unwrap();
            let (report, rest) = IvfHeader::inspect_prefix(Bytes::from_static(bytes));
            assert_eq!(report.parsed.err().unwrap().to_string(), plain.to_string());
            assert_eq!(cursor.remaining(), rest.len());
            assert_eq!(rest, &bytes[consumed..]);
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.status, status);
            assert_eq!(
                node.span.byte_range(),
                if consumed == 4 { 0..4 } else { 6..7 }
            );
        }
        let mut raw = ivf(b"VP90", &[0x88]).to_vec();
        raw[6..8].copy_from_slice(&0x8000u16.to_le_bytes());
        let report = IvfHeader::inspect_bytes(raw.into());
        assert!(matches!(report.parsed, Err(IvfHeaderError::Wire(_))));
        assert_eq!(
            report.tree.find_by_path("header_size").unwrap().value,
            SyntaxValue::UInt(0x8000)
        );
        assert_eq!(
            report.tree.find_by_path("extension").unwrap().status,
            NodeStatus::Truncated
        );
    }

    #[test]
    fn av1_rejects_invalid_sequences_and_over_budget_samples_without_losing_the_packet() {
        for bytes in [vec![0x0a, 1, 0xe0], [0x12, 0].repeat(16_385)] {
            let session =
                AnalysisSession::from_bytes("bad.ivf", ivf(b"AV01", &bytes), None).unwrap();
            assert_eq!(session.frames.len(), 1);
            assert!(session.frames[0].is_corrupted);
            assert_eq!(session.summary.keyframe_count, 0);
            let view = packet(&session, 0);
            assert!(view.error_message.is_some());
            assert_eq!(&view.raw_bytes[12..], bytes.as_slice());
        }
    }

    #[test]
    fn ivf_packet_and_frame_agree_on_invalid_vp_samples() {
        for (fourcc, payload) in [
            (b"VP80", &[][..]),
            (b"VP80", &[0x30, 0, 0, 0x9d, 1, 0x2a, 16, 0, 16, 0][..]),
            (b"VP80", &[0x51, 0, 0, 0x55][..]),
            (b"VP90", &[][..]),
            (b"VP90", &[0x88, 0, 0xc1, 1, 1, 0xc1][..]), // invalid second header
            (b"VP90", &[0x88, 0x8b, 0xc1, 1, 2, 0xc1][..]), // inconsistent sizes
        ] {
            let session =
                AnalysisSession::from_bytes("bad.ivf", ivf(fourcc, payload), None).unwrap();
            assert!(session.frames[0].is_corrupted, "{fourcc:?} {payload:?}");
            assert_eq!(session.frames[0].gop_index, 0);
            assert_eq!(session.summary.keyframe_count, 0);
            let view = packet(&session, 0);
            assert!(view.error_message.is_some(), "{fourcc:?} {payload:?}");
            assert_eq!(span(&view, "payload"), 12..12 + payload.len());
        }
    }

    #[test]
    fn ivf_uses_the_indexed_frame_codec_even_if_another_track_comes_first() {
        let mut session =
            AnalysisSession::from_bytes("clip.ivf", ivf(b"VP90", &[0x88]), None).unwrap();
        let mut vp9 = session.tracks[0].clone();
        vp9.id = crate::TrackId(1);
        session.frames[0].track_id = vp9.id;
        session.tracks[0].codec = CodecKind::Vp8;
        session.tracks.push(vp9);
        let view = packet(&session, 0);
        assert!(view.error_message.is_none());
        assert_eq!(span(&view, "frame_marker"), 12..13);
    }

    #[test]
    fn ivf_routes_vp8_vp9_and_preserves_unknown_payloads() {
        for (fourcc, data, path) in [
            (b"VP80", &[0x31, 0, 0, 0][..], "frame_type"),
            (b"VP90", &[0x88][..], "frame_marker"),
        ] {
            let session = AnalysisSession::from_bytes("clip.ivf", ivf(fourcc, data), None).unwrap();
            let frame = packet(&session, 0);
            assert!(frame.error_message.is_none());
            assert_eq!(span(&frame, path), 12..13);
        }
        let session =
            AnalysisSession::from_bytes("other.ivf", ivf(b"TEST", &[0xff]), None).unwrap();
        let frame = packet(&session, 0);
        assert!(frame.error_message.is_none());
        let raw = frame.tree.find_by_path("payload").unwrap();
        assert_eq!(
            frame.tree.node_at_bit(BitPos::from_byte(12)),
            BitHit::Node(raw.id)
        );
    }

    #[test]
    fn vp9_superframe_offsets_each_header_and_the_trailing_index() {
        // Two show-existing-frame headers, referencing slots 0 and 3.
        let data = [0x88, 0x8b, 0xc1, 1, 1, 0xc1];
        let session = AnalysisSession::from_bytes("vp9.ivf", ivf(b"VP90", &data), None).unwrap();
        let frame = packet(&session, 0);
        assert!(!session.frames[0].is_corrupted);
        assert!(frame.error_message.is_none());
        assert_eq!(span(&frame, "frames[0]"), 12..13);
        assert_eq!(span(&frame, "frames[1]"), 13..14);
        for (index, slot) in [(0, 0), (1, 3)] {
            let path = format!(
                "frames[{index}].vp9_uncompressed_header.header_bits.frame_to_show_map_idx"
            );
            let field = frame.tree.find_by_path(&path).unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(slot));
            let start = BitPos::new(12 + index, 5);
            assert_eq!(field.span.start, start);
            assert_eq!(frame.tree.node_at_bit(start), BitHit::Node(field.id));
        }
        assert_eq!(span(&frame, "superframe_index"), 14..18);
        assert_eq!(span(&frame, "superframe_index.frame_size[1]"), 16..17);
        assert_eq!(span(&frame, "superframe_index.superframe_footer"), 17..18);
    }

    #[test]
    fn truncated_ivf_preserves_headers_and_available_payload() {
        let bytes = ivf(b"AV01", &[0x12, 0, 0x32, 2, 0xab, 0xcd]);
        let open =
            |end| AnalysisSession::from_bytes("short.ivf", bytes.slice(..end), None).unwrap();
        let header = view(&open(13), EntityAnchor::ContainerHeader);
        assert!(header.error_message.is_some());
        assert_eq!(span(&header, "width"), 12..13);
        let partial = open(40);
        assert!(partial.frames.is_empty());
        let prefix = packet(&partial, 0);
        assert!(prefix.error_message.is_some());
        assert_eq!(span(&prefix, "timestamp"), 4..6);
        let clipped = open(51);
        assert!(clipped.frames[0].is_corrupted);
        let frame = packet(&clipped, 0);
        assert!(frame.error_message.is_some());
        assert_eq!(
            frame.tree.find_by_path("payload").unwrap().status,
            NodeStatus::Truncated
        );
        assert_eq!(span(&frame, "obu[0]"), 12..14);
        assert_eq!(span(&frame, "unparsed"), 16..17);
    }
}
