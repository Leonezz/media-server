//! Inspect the container in packet coordinates, then offset the codec trace once.
use codec_av1::obu::Av1Obu;
use codec_h264::nalu::NalUnit;
use codec_hevc::nalu::HevcNalUnit;
use codec_vp8::frame::Vp8Frame;
use codec_vp9::{header::Vp9FrameHeader, superframe::Vp9Superframe};
use tokio_util::bytes::Bytes;
use wire_codec::{
    ByteCursor, StructSchema, SyntaxTree, WireCodecError, WireCodecResult, WireInspect, WireSchema,
};

use crate::{
    AnalysisSession, CodecKind, InspectTarget,
    ingest::{
        annexb::start_code_len,
        ivf::{IvfFrame, IvfHeader},
    },
};

pub(super) fn inspect(
    session: &AnalysisSession,
    target: InspectTarget,
    slice: &Bytes,
    frame: Option<crate::FrameId>,
) -> (Bytes, SyntaxTree, Option<String>) {
    let (raw, mut tree, error) = match target {
        InspectTarget::IvfHeader => {
            return super::from_report(slice, IvfHeader::inspect_bytes(slice.clone()));
        }
        InspectTarget::IvfFrame => {
            super::from_report(slice, IvfFrame::inspect_bytes(slice.clone()))
        }
        InspectTarget::AnnexB => super::from_report(slice, AnnexB::inspect_bytes(slice.clone())),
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
    // Legacy layer-only requests lack a frame ID. Their codec is
    // unambiguous only when the container has exactly one track.
    let codec = match frame {
        Some(id) => session.frame(id).map(|f| &f.codec),
        None => match session.tracks.as_slice() {
            [track] => Some(&track.codec),
            _ => None,
        },
    };
    let (subtree, codec_error) = match codec {
        Some(CodecKind::H264) => codec_tree::<NalUnit>(body),
        Some(CodecKind::Hevc) => codec_tree::<HevcNalUnit>(body),
        Some(CodecKind::Vp8) => codec_tree::<Vp8Frame>(body),
        Some(CodecKind::Vp9) => inspect_vp9(body),
        Some(CodecKind::Av1) => codec_tree::<ObuStream>(body),
        _ => return (raw, tree, error),
    };
    tree.mount_subtree(payload.id, offset, subtree);
    (raw, tree, error.or(codec_error))
}

fn codec_tree<T: WireInspect>(body: Bytes) -> (SyntaxTree, Option<String>) {
    let report = T::inspect_bytes(body);
    (report.tree, report.parsed.err().map(|e| e.to_string()))
}

pub(super) fn inspect_vp9(body: Bytes) -> (SyntaxTree, Option<String>) {
    let len = body.len();
    let report = Vp9Superframe::inspect_bytes(body);
    let mut tree = report.tree;
    let frames = match report.parsed {
        Ok(sample) => sample.frames,
        Err(err) => return (tree, Some(err.to_string())),
    };
    // The splitter returns the entire sample for an ordinary frame. A real
    // index can also describe just one frame, but then excludes the index bytes.
    if let [frame] = frames.as_slice()
        && frame.len() == len
    {
        return codec_tree::<Vp9FrameHeader>(frame.clone());
    }
    let mut error = None;
    for (index, frame) in frames.into_iter().enumerate() {
        let Some(parent) = tree
            .nodes
            .iter()
            .find(|n| n.name() == "frames" && n.index == Some(index as u32))
        else {
            continue;
        };
        let (header, err) = codec_tree::<Vp9FrameHeader>(frame);
        tree.mount_subtree(parent.id, parent.span.start.byte, header);
        if let Some(err) = err {
            error.get_or_insert_with(|| format!("VP9 frame[{index}]: {err}"));
        }
    }
    (tree, error)
}

#[derive(WireSchema)]
#[wire(name = "annex_b")]
#[wire_transient(start_code, hex)]
#[wire_transient(payload)]
struct AnnexB;

impl WireInspect for AnnexB {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> WireCodecResult<Self> {
        let mut prefix = [0; 4];
        let n = c.peek_up_to(&mut prefix);
        let len = start_code_len(&prefix[..n]);
        // The ingester also accepts a single bare NAL with a file extension hint.
        if len != 0 {
            c.bytes(Self::F.start_code, len)?;
        }
        c.bytes(Self::F.payload, c.remaining().max(1))?;
        Ok(Self)
    }
}

#[derive(WireSchema)]
#[wire(name = "av1_obu_stream")]
#[wire_scope(obu)]
#[wire_transient(unparsed)]
pub(super) struct ObuStream;

impl WireInspect for ObuStream {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> WireCodecResult<Self> {
        // Bound the trace independently of the frame size for streams made up
        // of thousands of empty or padding OBUs.
        for index in 0..16_384 {
            if !c.has_remaining() {
                return Ok(Self);
            }
            if let Err(err) = c.scope_indexed(Self::F.obu, index, Av1Obu::decode_wire) {
                if c.has_remaining() {
                    c.remaining_bytes(Self::F.unparsed);
                }
                return Err(WireCodecError::Malformed(err.to_string()));
            }
        }
        if c.has_remaining() {
            c.remaining_bytes(Self::F.unparsed);
            return Err(WireCodecError::InvalidData(
                "AV1 OBU inspection limit exceeded",
            ));
        }
        Ok(Self)
    }
}

#[cfg(test)]
mod tests {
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
    fn ivf_rejects_a_declared_header_smaller_than_its_fixed_fields() {
        for size in [0u16, 16, 31] {
            let mut raw = ivf(b"VP90", &[0x88]).to_vec();
            raw[6..8].copy_from_slice(&size.to_le_bytes());
            let error = AnalysisSession::from_bytes("bad.ivf", raw.into(), None).unwrap_err();
            assert!(error.to_string().contains("header_size"));
        }
    }

    #[test]
    fn ivf_packet_and_frame_agree_on_invalid_vp_samples() {
        for (fourcc, payload) in [
            (b"VP80", &[][..]),
            (b"VP90", &[][..]),
            (b"VP90", &[0x88, 0, 0xc1, 1, 1, 0xc1][..]), // invalid second header
            (b"VP90", &[0x88, 0x8b, 0xc1, 1, 2, 0xc1][..]), // inconsistent sizes
        ] {
            let session =
                AnalysisSession::from_bytes("bad.ivf", ivf(fourcc, payload), None).unwrap();
            assert!(session.frames[0].is_corrupted, "{fourcc:?} {payload:?}");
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
    fn vp9_only_wraps_indexed_samples_and_keeps_valid_siblings_after_a_bad_header() {
        let (plain, err) = inspect_vp9(Bytes::from_static(&[0x88]));
        assert!(err.is_none());
        assert_eq!(plain.root().unwrap().name(), "vp9_uncompressed_header");
        let (single, err) = inspect_vp9(Bytes::from_static(&[0x88, 0xc0, 1, 0xc0]));
        assert!(err.is_none());
        assert!(single.find_by_path("superframe_index").is_some());
        let (broken, err) = inspect_vp9(Bytes::from_static(&[0, 0x8b, 0xc1, 1, 1, 0xc1]));
        assert!(err.is_some());
        assert_eq!(
            broken
                .find_by_path("frame_to_show_map_idx")
                .unwrap()
                .span
                .start
                .byte,
            1
        );
        assert!(broken.find_by_path("superframe_index").is_some());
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
