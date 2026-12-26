//! Both fixtures encode the same three synthetic 128×96 I420 pictures at 30 fps.
//! For zero-based frame k, Y = 16 + 28*((x/16 + 2*(y/16) + k) % 8).
//! In chroma coordinates U/V = 48 + 20*((x/8 + 3*plane + k) % 8), plane 0/1.
//! VTM 24.0, encoder_lowdelay_P_vtm.cfg, QP 37, internal 10 bit, level 3.1,
//! AUD and decoded-picture hash SEI enabled. VTM and FFmpeg agree on all pixels.
//! SVT-AV2 0.1, preset 5, CRF 120, lp 1. The concatenated IVF payloads
//! match the separately encoded raw .obu output byte for byte.
use std::path::Path;

use analyzer_inputs::{
    AnalysisSession, CodecKind, EntityAnchor, FrameId, FrameKind, Inputs, InspectView, IvfSession,
    PacketId, SubUnitKind, TrackCapabilityReason, TrackId, codecs, detect_format, formats,
    inspect_lineage_node, record_preview_compatible, targets, units,
};
use tokio_util::bytes::Bytes;
use wire_codec::SyntaxValue;

const VVC: &[u8] = include_bytes!("vtm.vvc");
const IVF: &[u8] = include_bytes!("svt-av2.ivf");

fn raw_av2() -> Bytes {
    // Independent record boundaries in the SVT file. The second record
    // contains two temporal delimiters, so record and frame counts differ.
    [&IVF[44..286], &IVF[298..]].concat().into()
}

fn view(s: &AnalysisSession, anchor: EntityAnchor) -> InspectView {
    let lineage = s.resolve_lineage(anchor);
    inspect_lineage_node(s, lineage.active_node().unwrap()).unwrap()
}

fn syntax_only(s: &AnalysisSession, codec: CodecKind) {
    let track = TrackId(0);
    assert_eq!(s.tracks.len(), 1);
    assert_eq!(s.tracks[0].codec, codec);
    let caps = s.track_capabilities(track).unwrap();
    assert!(caps.discovered && caps.demux_supported && caps.syntax_inspectable);
    assert!(!caps.preview_compatible && !caps.indexed);
    assert_eq!(
        caps.reason,
        Some(TrackCapabilityReason::NoPreviewDecoder { codec })
    );
    assert_eq!(s.indexed_samples(track), 0);
    assert!(s.nearest_decode_time(0).is_none());
    for frame in &s.frames {
        assert_eq!(frame.kind, FrameKind::Unit);
        assert!(!frame.is_corrupted, "{}", frame.summary);
        assert!(!record_preview_compatible(s, frame));
        assert_eq!(s.presentation().displays_for_record(frame.id).count(), 0);
        assert_eq!(s.presentation().actions_for_record(frame.id).count(), 0);
        assert!(frame.duration_ms.is_none());
        if s.format != formats::IVF {
            assert!(s.frame_time(frame.id).is_none());
            assert!(s.nearest_presentation(track, 0).is_none());
        }
    }
}

#[test]
fn vvc_mounts_each_nal_at_its_real_annex_b_offset() {
    let s = Inputs::from_bytes("unknown.bin", Bytes::from_static(VVC), None).unwrap();
    assert_eq!(s.format, formats::VVC_ANNEX_B);
    syntax_only(&s, codecs::VVC);
    assert_eq!(s.tracks[0].width.zip(s.tracks[0].height), Some((128, 96)));
    let expected = [
        (0, 4, 20),
        (7, 11, 15),
        (124, 128, 16),
        (144, 148, 17),
        (162, 166, 17),
        (187, 190, 8),
        (306, 309, 24),
        (364, 368, 20),
        (371, 374, 0),
        (404, 407, 24),
        (462, 466, 20),
        (469, 472, 0),
        (497, 500, 24),
    ];
    assert_eq!(s.packets.len(), expected.len());
    assert_eq!(s.sub_units.len(), expected.len());
    for (i, &(start, payload, code)) in expected.iter().enumerate() {
        let end = expected.get(i + 1).map_or(VVC.len(), |next| next.0);
        assert_eq!(s.packets[i].byte_range, start..end);
        let unit = &s.sub_units[i];
        assert_eq!(unit.byte_range, payload..end);
        assert_eq!(unit.inspect_target, targets::VVC_NALU);
        assert_eq!(
            unit.kind,
            SubUnitKind::Tagged {
                schema: units::VVC_NALU,
                code
            }
        );
        let packet = view(&s, EntityAnchor::Packet(PacketId(i as u32)));
        assert!(packet.error_message.is_none(), "{:?}", packet.error_message);
        assert_eq!(packet.target, targets::ANNEX_B);
        let header = packet.tree.find_by_path("nal_unit_type").unwrap();
        assert_eq!(
            header.span.byte_range(),
            payload - start + 1..payload - start + 2
        );
        assert_eq!(header.span.effective_bits, 5);
        let bare = view(&s, EntityAnchor::SubUnit(unit.id));
        assert_eq!(bare.raw_bytes.as_ref(), &VVC[payload..end]);
        assert_eq!(
            bare.tree
                .find_by_path("nal_unit_type")
                .unwrap()
                .span
                .byte_range(),
            1..2
        );
    }
    let sps = view(&s, EntityAnchor::Packet(PacketId(1)));
    assert_eq!(
        sps.tree
            .find_by_path("sps_pic_width_max_in_luma_samples")
            .unwrap()
            .value,
        SyntaxValue::UInt(128)
    );
}

#[test]
fn vvc_keeps_leading_zeroes_and_checks_required_prefixes_per_packet() {
    let leading = [&[0, 0][..], VVC].concat();
    let s = Inputs::from_bytes("leading", leading.into(), None).unwrap();
    assert_eq!(s.packets[0].byte_range, 0..9);
    assert_eq!(s.sub_units[0].byte_range, 6..9);
    let first = view(&s, EntityAnchor::Packet(PacketId(0)));
    assert_eq!(
        first
            .tree
            .find_by_path("leading_zero_8bits")
            .unwrap()
            .span
            .byte_range(),
        0..2
    );
    let mut missing = VVC.to_vec();
    missing.remove(7); // Strip the required zero_byte in front of the SPS.
    let s = Inputs::from_bytes(
        "missing.vvc",
        missing.into(),
        Some(Path::new("missing.vvc")),
    )
    .unwrap();
    assert!(!s.frames[0].is_corrupted);
    assert!(s.frames[1].is_corrupted);
    assert!(!s.frames[2].is_corrupted);
    assert!(
        view(&s, EntityAnchor::Packet(PacketId(1)))
            .error_message
            .is_some()
    );
    // The NAL itself can still be inspected independently of the damaged framing.
    assert!(
        view(&s, EntityAnchor::SubUnit(s.sub_units[1].id))
            .error_message
            .is_none()
    );
}

#[test]
fn av2_reuses_one_obu_grammar_for_raw_and_ivf_without_guessing_pictures() {
    let raw = raw_av2();
    let s = Inputs::from_bytes("raw.obu", raw.clone(), Some(Path::new("raw.obu"))).unwrap();
    let ivf = Inputs::from_bytes("source.ivf", Bytes::from_static(IVF), None).unwrap();
    assert_eq!(s.format, formats::AV2_OBU);
    assert_eq!(ivf.format, formats::IVF);
    syntax_only(&s, codecs::AV2);
    syntax_only(&ivf, codecs::AV2);
    // A sequence maximum alone cannot establish the actual picture size.
    assert_eq!((s.tracks[0].width, s.tracks[0].height), (None, None));
    assert_eq!(
        ivf.tracks[0].width.zip(ivf.tracks[0].height),
        Some((128, 96))
    );
    assert_eq!(s.frames.len(), 7);
    assert_eq!(ivf.frames.len(), 2);
    assert_eq!(ivf.ivf_record(FrameId(1)).unwrap().timestamp, 1);
    assert_eq!(ivf.frame_time(FrameId(1)).unwrap().ticks, 1);
    assert_eq!(ivf.frames[0].sub_units.len(), 3);
    assert_eq!(ivf.frames[1].sub_units.len(), 4);
    let expected = [
        (0..2, 2),
        (2..24, 1),
        (24..242, 4),
        (242..244, 2),
        (244..474, 7),
        (474..476, 2),
        (476..495, 7),
    ];
    for (i, (range, code)) in expected.into_iter().enumerate() {
        let raw_unit = &s.sub_units[i];
        let ivf_unit = &ivf.sub_units[i];
        assert_eq!(
            raw_unit.kind,
            SubUnitKind::Tagged {
                schema: units::AV2_OBU,
                code
            }
        );
        assert_eq!(ivf_unit.kind, raw_unit.kind);
        assert_eq!(raw_unit.byte_range, range);
        assert_eq!(ivf_unit.inspect_target, targets::AV2_OBU);
        assert_eq!(&IVF[ivf_unit.byte_range.clone()], &raw[range]);
        let packet = view(&s, EntityAnchor::Packet(PacketId(i as u32)));
        assert!(packet.error_message.is_none(), "{:?}", packet.error_message);
        let embedded = view(&ivf, EntityAnchor::SubUnit(ivf_unit.id));
        assert_eq!(embedded.raw_bytes, packet.raw_bytes);
        let field = |v: &InspectView| v.tree.find_by_path("obu_type").unwrap().span.byte_range();
        assert_eq!(field(&packet), field(&embedded));
    }
    let record = view(&ivf, EntityAnchor::Packet(PacketId(0)));
    assert_eq!(
        record
            .tree
            .find_by_path("obu[1]")
            .unwrap()
            .span
            .byte_range(),
        14..36
    );
    assert_eq!(
        record
            .tree
            .find_by_path("max_frame_width_minus_1")
            .unwrap()
            .value,
        SyntaxValue::UInt(127)
    );
}

#[test]
fn weak_or_conflicting_evidence_does_not_hijack_legacy_formats() {
    let av2 = raw_av2();
    for ext in ["vvc", "h266", "266", "H266"] {
        let path = format!("capture.{ext}");
        assert_eq!(
            detect_format(&VVC[..7], Some(Path::new(&path))),
            formats::VVC_ANNEX_B
        );
    }
    for ext in ["av2", "av2obu", "AV2"] {
        let path = format!("capture.{ext}");
        assert_eq!(
            detect_format(&av2[..2], Some(Path::new(&path))),
            formats::AV2_OBU
        );
    }
    assert_eq!(detect_format(&av2, None), formats::AV2_OBU);
    assert_ne!(detect_format(&av2[..2], None), formats::AV2_OBU);
    assert_ne!(detect_format(&VVC[..13], None), formats::VVC_ANNEX_B);
    assert_eq!(
        detect_format(IVF, Some(Path::new("recording.av2"))),
        formats::IVF
    );
    assert_eq!(
        detect_format(b"\x12\0", Some(Path::new("av1.obu"))),
        formats::AV1_OBU
    );
    assert_eq!(
        detect_format(b"\0\0\x01\x67\x64", None),
        formats::AVC_ANNEX_B
    );
    assert_eq!(
        detect_format(b"\0\0\x01\x42\x01", None),
        formats::HEVC_ANNEX_B
    );
}

#[test]
fn unit_exports_copy_only_selected_bytes_without_inventing_a_keyframe() {
    use analyzer_inputs::{ExportCapability, ExportRange, export_sample_bytes};
    for (input, first, last, bytes) in [
        (Bytes::from_static(VVC), 1, 2, 7..144),
        (raw_av2(), 1, 2, 2..242),
    ] {
        let s = Inputs::from_bytes("sample", input.clone(), None).unwrap();
        assert_eq!(s.export_capability(), ExportCapability::Original);
        let selection = ExportRange {
            start_frame: first,
            end_frame: last,
            snap_to_gop_idr: true,
        };
        let plan = s.export_plan(selection).unwrap();
        assert_eq!(plan.output.start_frame, first);
        assert_eq!(plan.first_picture, None);
        assert_eq!(plan.config_count, 0);
        assert_eq!(plan.total_bytes, bytes.len());
        assert_eq!(
            export_sample_bytes(&s, selection).unwrap(),
            input.slice(bytes)
        );
        let all = ExportRange {
            start_frame: 0,
            end_frame: s.frames.len() - 1,
            snap_to_gop_idr: false,
        };
        assert_eq!(export_sample_bytes(&s, all).unwrap(), input);
    }
}

#[test]
fn damaged_obu_in_ivf_preserves_the_next_unit_and_record() {
    let mut bytes = IVF.to_vec();
    // A one-byte sequence header OBU has no body. Keep its valid length
    // prefix intact so the next OBU remains independently inspectable.
    bytes[45] = 4;
    let s = Inputs::from_bytes("damaged.ivf", bytes.into(), None).unwrap();
    assert!(s.frames[0].is_corrupted && !s.frames[1].is_corrupted);
    assert_eq!(s.frames[0].sub_units.len(), 3);
    assert_eq!(s.sub_units[0].byte_range, 44..46);
    assert_eq!(s.sub_units[0].kind, SubUnitKind::RawPayload);
    assert_eq!(s.sub_units[1].byte_range, 46..68);
    let bad = view(&s, EntityAnchor::SubUnit(s.sub_units[0].id));
    assert!(bad.error_message.is_some());
    let next = view(&s, EntityAnchor::SubUnit(s.sub_units[1].id));
    assert!(next.error_message.is_none());
    assert_eq!(
        next.tree
            .find_by_path("max_frame_width_minus_1")
            .unwrap()
            .value,
        SyntaxValue::UInt(127)
    );
    // An incomplete length consumes only the current IVF payload.
    let mut bytes = IVF.to_vec();
    bytes[44..52].fill(0x80);
    let s = Inputs::from_bytes("damaged.ivf", bytes.into(), None).unwrap();
    assert_eq!(s.frames[0].sub_units.len(), 1);
    assert_eq!(s.sub_units[0].byte_range, 44..286);
    assert_eq!(s.sub_units[1].byte_range, 298..300);
    assert!(s.frames[0].is_corrupted && !s.frames[1].is_corrupted);
}

#[test]
fn malformed_records_keep_their_extent_and_a_known_next_boundary() {
    let raw = Bytes::from_static(&[1, 4, 1, 8, 0x80]);
    let s = Inputs::from_bytes("bad.av2", raw, Some(Path::new("bad.av2"))).unwrap();
    assert_eq!(s.packets.len(), 3);
    assert_eq!(s.packets[0].byte_range, 0..2);
    assert_eq!(s.packets[2].byte_range, 4..5);
    assert!(s.frames[0].is_corrupted && s.frames[2].is_corrupted);
    assert!(!s.frames[1].is_corrupted);
    assert!(
        view(&s, EntityAnchor::Packet(PacketId(2)))
            .error_message
            .is_some()
    );
    let mut vvc = VVC.to_vec();
    vvc[11] |= 0x80;
    let s = Inputs::from_bytes("bad.vvc", vvc.into(), Some(Path::new("bad.vvc"))).unwrap();
    assert!(s.frames[1].is_corrupted && !s.frames[2].is_corrupted);
    assert!(
        view(&s, EntityAnchor::Packet(PacketId(1)))
            .error_message
            .is_some()
    );
    assert!(
        Inputs::from_bytes(
            "bare.vvc",
            Bytes::from_static(&VVC[11..124]),
            Some(Path::new("bare.vvc"))
        )
        .is_err()
    );
    let s = Inputs::from_bytes("cut.ivf", Bytes::from_static(&IVF[..IVF.len() - 1]), None).unwrap();
    assert!(!s.frames[0].is_corrupted && s.frames[1].is_corrupted);
    assert_eq!(s.frames[1].payload_range.end, IVF.len() - 1);
    assert!(
        view(&s, EntityAnchor::Packet(PacketId(1)))
            .error_message
            .is_some()
    );
}
