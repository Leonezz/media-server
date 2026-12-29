//! Both fixtures encode the same three synthetic 128×96 I420 pictures at 30 fps.
//! For zero-based frame k, Y = 16 + 28*((x/16 + 2*(y/16) + k) % 8).
//! In chroma coordinates U/V = 48 + 20*((x/8 + 3*plane + k) % 8), plane 0/1.
//! VTM 24.0, encoder_lowdelay_P_vtm.cfg, QP 37, internal 10 bit, level 3.1,
//! AUD and decoded-picture hash SEI enabled. VTM and FFmpeg agree on all pixels.
//! SVT-AV2 0.1, preset 5, CRF 120, lp 1. The concatenated IVF payloads
//! match the separately encoded raw .obu output byte for byte.
use std::path::Path;

use analyzer_inputs::{
    AnalysisSession, CodecKind, DiagnosticSeverity, EntityAnchor, FrameId, FrameKind, Inputs,
    InspectTarget, InspectView, IvfSession, PacketId, SubUnitId, SubUnitKind,
    TrackCapabilityReason, TrackId, codecs, detect_format, formats,
    ingest::elementary::{FrameSyntax, assemblies},
    inspect_lineage_node,
    presentation::{ActionKind, PictureId, PictureOutput},
    record_preview_compatible, targets, units,
};
use codec_av2::{
    assembly::{Av2Output, Av2RandomAccess},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType},
};
use codec_vvc::{VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcRandomAccess};
use tokio_util::bytes::Bytes;
use wire_codec::{SyntaxValue, WireEncode};

const VVC: &[u8] = include_bytes!("vtm.vvc");
const IVF: &[u8] = include_bytes!("svt-av2.ivf");

#[path = "elementary_video/av2_complete.rs"]
mod av2_complete;
#[path = "elementary_video/av2_inspection.rs"]
mod av2_inspection;

fn raw_av2() -> Bytes {
    // Independent record boundaries in the SVT file. The second record
    // contains two temporal delimiters, so record and frame counts differ.
    [&IVF[44..286], &IVF[298..]].concat().into()
}

// Insert after the first temporal delimiter, leaving the sequence header,
// coded frame and next IVF record untouched.
fn ivf_after_delimiter(extra: &[u8]) -> Bytes {
    let mut bytes = [&IVF[..46], extra, &IVF[46..]].concat();
    let size = u32::from_le_bytes(IVF[32..36].try_into().unwrap());
    bytes[32..36].copy_from_slice(&(size + extra.len() as u32).to_le_bytes());
    bytes.into()
}

fn ivf_records(records: &[(u64, &[u8])]) -> Bytes {
    let mut bytes = IVF[..32].to_vec();
    bytes[24..28].copy_from_slice(&(records.len() as u32).to_le_bytes());
    for &(timestamp, payload) in records {
        bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&timestamp.to_le_bytes());
        bytes.extend_from_slice(payload);
    }
    bytes.into()
}

fn obu(kind: Av2ObuType, payload: &'static [u8]) -> Vec<u8> {
    Av2Obu::try_new(Av2ObuHeader::new(kind), Bytes::from_static(payload))
        .unwrap()
        .encode_to_vec()
        .unwrap()
}

fn view(s: &AnalysisSession, anchor: EntityAnchor) -> InspectView {
    let lineage = s.resolve_lineage(anchor);
    inspect_lineage_node(s, lineage.active_node().unwrap()).unwrap()
}

fn check_video_track(s: &AnalysisSession, codec: CodecKind, samples: usize) {
    let track = TrackId(0);
    assert_eq!(s.tracks.len(), 1);
    assert_eq!(s.tracks[0].codec, codec);
    let caps = s.track_capabilities(track).unwrap();
    assert!(caps.discovered && caps.demux_supported && caps.syntax_inspectable);
    assert_eq!(caps.preview_compatible, samples > 0);
    assert_eq!(caps.indexed, samples > 0);
    if samples == 0 {
        assert!(matches!(
            caps.reason,
            Some(TrackCapabilityReason::PreviewLimit(_))
        ));
    } else {
        assert_eq!(caps.reason, None);
    }
    assert_eq!(s.indexed_samples(track), samples);
    assert!(s.nearest_decode_time(0).is_none());
    for frame in &s.frames {
        assert!(!frame.is_corrupted, "{}", frame.summary);
        assert_eq!(
            record_preview_compatible(s, frame),
            matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
        );
        assert!(s.decode_time_us(frame.id).is_none());
        assert!(frame.duration_ms.is_none());
        if s.format != formats::IVF {
            assert!(s.frame_time(frame.id).is_none());
            assert!(s.nearest_presentation(track, 0).is_none());
        }
    }
}

#[path = "elementary_video/vvc_projection.rs"]
mod vvc_projection;

#[test]
fn vvc_multiview_camera_fields_keep_their_escaped_offsets_in_the_first_au() {
    use wire_codec::{BitHit, BitPos};

    // VTM 24.0 picture, with SDI, shared intrinsics for two views and
    // reversed view positions. The 31-bit skew mantissa crosses 00 00 03.
    let prefix = [
        0, 0, 0, 1, 0, 0xb9, 208, 4, 6, 0, 0x21, 0xa0, 179, 12, 0x95, 0x82, 9, 0xfe, 0, 0x0c, 0x1b,
        0xee, 0, 0, 3, 0, 0x30, 180, 1, 0x4b, 0x80,
    ];
    let stream = [&VVC[..187], &prefix, &VVC[187..]].concat();
    let session =
        Inputs::from_bytes("views.vvc", stream.into(), Some(Path::new("views.vvc"))).unwrap();
    check_video_track(&session, codecs::VVC, 3);
    let unit = &session.sub_units[5];
    assert_eq!(unit.byte_range, 191..187 + prefix.len());
    let packet = view(&session, EntityAnchor::Packet(PacketId(5)));
    let bare = view(&session, EntityAnchor::SubUnit(unit.id));
    assert!(packet.error_message.is_none(), "{:?}", packet.error_message);
    assert!(bare.error_message.is_none(), "{:?}", bare.error_message);
    for (field, offset, bits, value) in [
        ("layer[1].sdi_layer_id", BitPos::new(6, 3), 6, 3),
        (
            "intrinsic.view[0].mantissa_skew_factor",
            BitPos::new(17, 4),
            31,
            0x7000_0001,
        ),
        ("view[1].view_position", BitPos::new(25, 6), 1, 0),
    ] {
        let direct = bare
            .tree
            .find_by_path(field)
            .unwrap_or_else(|| panic!("{field}"));
        let nested = packet
            .tree
            .find_by_path(field)
            .unwrap_or_else(|| panic!("{field}"));
        assert_eq!(direct.value, SyntaxValue::UInt(value));
        assert_eq!(direct.span.start, offset);
        assert_eq!(direct.span.effective_bits, bits);
        assert_eq!(nested.value, direct.value);
        assert_eq!(nested.span, direct.span.shifted_bytes(4));
        assert_eq!(
            packet.tree.node_at_bit(nested.span.start),
            BitHit::Node(nested.id)
        );
    }
}

#[test]
fn vvc_mounts_each_nal_at_its_real_annex_b_offset() {
    let s = Inputs::from_bytes("unknown.bin", Bytes::from_static(VVC), None).unwrap();
    assert_eq!(s.format, formats::VVC_ANNEX_B);
    check_video_track(&s, codecs::VVC, 3);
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
        assert!(bare.error_message.is_none(), "{:?}", bare.error_message);
        let field = match i {
            1 => "sps_sao_enabled_flag",
            2 => "pps_cabac_init_present_flag",
            3 | 4 => "aps_extension_flag",
            5 => "sh_qp_delta",
            8 | 11 => "ph_pic_order_cnt_lsb",
            _ => "nal_unit_type",
        };
        let nested = packet.tree.find_by_path(field).unwrap();
        let direct = bare.tree.find_by_path(field).unwrap();
        assert_eq!(
            nested.span,
            direct.span.shifted_bytes((payload - start) as u32)
        );
        assert_eq!(nested.value, direct.value);
        assert!(bare.tree.find_by_path("missing_context").is_none());
        if i == 5 {
            assert_eq!(direct.value, SyntaxValue::Int(-6));
        }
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
    let index = assemblies(&s).unwrap();
    let graph = s.presentation();
    assert_eq!(index.frames().len(), 3);
    assert_eq!(graph.pictures().len(), 3);
    assert_eq!(graph.displays().len(), 3);
    assert_eq!(graph.configurations().len(), 1);
    let config = &graph.configurations()[0];
    // VvcConfig orders APS by (type, id), so ALF precedes LMCS even
    // though their physical NALs appear in the opposite order.
    assert_eq!(
        config.units,
        [SubUnitId(1), SubUnitId(2), SubUnitId(4), SubUnitId(3)]
    );
    assert!(s.configuration_spans(config.id).map(|span| span.range).eq([
        11..124,
        128..144,
        166..187,
        148..162,
    ]));
    for (i, (group, slice)) in [(0..7, 5), (7..10, 8), (10..13, 11)]
        .into_iter()
        .enumerate()
    {
        let assembled = &index.frames()[i];
        assert_eq!(assembled.group, group);
        assert_eq!(assembled.coded, slice..slice + 1);
        assert_eq!(assembled.record, FrameId(slice as u32));
        assert_eq!(assembled.display_size, Some((128, 96)));
        let FrameSyntax::Vvc {
            access,
            poc_lsb,
            poc,
            output,
            ..
        } = assembled.syntax
        else {
            panic!()
        };
        assert_eq!(
            access,
            if i == 0 {
                VvcRandomAccess::Idr
            } else {
                VvcRandomAccess::None
            }
        );
        assert_eq!(poc_lsb, i as u16);
        assert_eq!(poc, Some(i as i32));
        assert_eq!(output, PictureOutput::Immediate);
        let refs = s.picture_references(assembled.record).unwrap();
        assert_eq!(refs.poc, i as i64);
        assert_eq!(refs.slices[0].sub_unit_id, SubUnitId(slice as u32));
        assert!(
            refs.slices[0].lists[0]
                .iter()
                .copied()
                .eq((0..i).rev().map(|prior| Some(index.frames()[prior].record)))
        );
        assert!(refs.slices[0].lists[1].is_empty());
        assert!(
            s.reference_dependents(assembled.record)
                .iter()
                .copied()
                .eq((i + 1..3).map(|next| index.frames()[next].record))
        );
        assert_eq!(
            s.frames[slice].kind,
            if i == 0 {
                FrameKind::VideoKey
            } else {
                FrameKind::VideoDelta
            }
        );
        for unit in s.sub_units.range(group) {
            assert!(index.for_unit(unit.id).eq([assembled]));
            if unit.frame_id != assembled.record {
                assert_eq!(s.frames[unit.frame_id.0 as usize].kind, FrameKind::Unit);
            }
        }
        let action = graph.action_for_unit(s.sub_units[slice].id).unwrap();
        assert_eq!(action.record, assembled.record);
        assert_eq!(action.configuration, Some(config.id));
        assert_eq!(action.kind, ActionKind::Reconstruct(PictureId(i as u32)));
        assert_eq!(graph.pictures()[i].output, PictureOutput::Immediate);
        assert_eq!(graph.displays()[i].target, Ok(PictureId(i as u32)));
        assert!(s.display_time(graph.displays()[i].id).is_none());
        assert!(
            s.action_spans(action.id)
                .map(|s| s.range)
                .eq([s.sub_units[slice].byte_range.clone()])
        );
        assert_eq!(graph.has_display(assembled.record), Some(true));
    }
}

#[test]
fn vvc_a_new_ph_with_a_missing_pps_keeps_the_preceding_au_and_invalidates_history() {
    let mut invalid = VVC[187..306].to_vec();
    // The embedded PH refers to PPS 1. No AUD intervenes between pictures.
    invalid[5] = (invalid[5] & 0xf8) | 2;
    let bytes = [&VVC[..364], &[0], &invalid, &VVC[371..404], VVC].concat();
    let s = Inputs::from_bytes("repair.vvc", bytes.into(), Some(Path::new("repair.vvc"))).unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 4);
    assert_eq!(index.frames()[0].group, 0..7);
    assert_eq!(index.frames()[1].group, 9..16);
    assert_eq!(s.frames[5].kind, FrameKind::VideoKey);
    assert!(s.frames.range(7..9).all(|f| f.kind == FrameKind::Unit));
    assert_eq!(s.presentation().configurations().len(), 2);
    assert_eq!(s.presentation().configurations()[1].units[0], SubUnitId(10));
    assert_eq!(s.frames[14].kind, FrameKind::VideoKey);
    let orphan = view(&s, EntityAnchor::SubUnit(SubUnitId(7)));
    assert!(orphan.error_message.is_none());
    let missing = s
        .diagnostics
        .iter()
        .find(|d| d.frame_id == Some(FrameId(7)) && d.code == "VVC_ASSEMBLY_UNRESOLVED")
        .expect("the absent declaration is distinct from malformed syntax");
    assert_eq!(missing.packet_id, Some(PacketId(7)));
    assert_eq!(missing.severity, DiagnosticSeverity::Warning);
    assert!(missing.detail.contains("vvc.missing_parameter_set"));
    assert_eq!(
        orphan
            .tree
            .find_by_path("ph_pic_parameter_set_id")
            .unwrap()
            .value,
        SyntaxValue::UInt(1)
    );
    assert_eq!(
        orphan
            .tree
            .find_by_path("missing_context")
            .unwrap()
            .span
            .wire_bits(),
        0
    );
    assert!(orphan.tree.find_by_path("ph_pic_order_cnt_lsb").is_none());
    let repaired = view(&s, EntityAnchor::SubUnit(SubUnitId(14)));
    assert!(repaired.tree.find_by_path("sh_qp_delta").is_some());
}

#[test]
fn vvc_inspection_rejects_an_unrelated_frame_or_a_forged_backing() {
    use analyzer_inputs::{ByteBacking, inspect::inspect_target_bytes};
    let s = Inputs::from_bytes("selected.vvc", Bytes::from_static(VVC), None).unwrap();
    let unit = &s.sub_units[5];
    let correct = s.source.slice_bytes(unit.byte_range.clone()).unwrap();
    let changed = {
        let mut bytes = correct.to_vec();
        bytes[10] ^= 1;
        Bytes::from(bytes)
    };
    let inspect = |frame, backing| {
        inspect_target_bytes(&s, targets::VVC_NALU, "selected", backing, Some(frame)).unwrap()
    };
    let assembled = |bytes| ByteBacking::Reassembled {
        bytes,
        source_ranges: vec![unit.byte_range.clone()],
    };
    let direct = inspect(unit.frame_id, assembled(correct.clone()));
    assert!(direct.tree.find_by_path("sh_qp_delta").is_some());
    for invalid in [
        inspect(unit.frame_id, assembled(changed)),
        inspect(FrameId(8), assembled(correct.clone())),
        inspect(
            unit.frame_id,
            ByteBacking::Decoded {
                bytes: correct.clone(),
            },
        ),
        inspect(
            unit.frame_id,
            ByteBacking::Reassembled {
                bytes: correct,
                source_ranges: vec![190..200, 200..306],
            },
        ),
    ] {
        assert!(invalid.error_message.is_none());
        assert!(invalid.tree.find_by_path("missing_context").is_some());
        assert!(invalid.tree.find_by_path("sh_qp_delta").is_none());
    }
    let damaged = inspect(
        unit.frame_id,
        ByteBacking::Decoded {
            bytes: Bytes::from_static(&[0, 0x41]),
        },
    );
    assert!(damaged.error_message.is_some());
    assert!(damaged.tree.find_by_path("nal_unit_type").is_some());
    assert!(damaged.tree.find_by_path("missing_context").is_none());
}

#[test]
fn vvc_parameter_origin_switches_only_at_the_picture_using_the_replacement() {
    let mut replacement = VVC[124..144].to_vec();
    replacement[11] ^= 0x08; // PPS CABAC initialization flag, unused by the IDR
    let bytes = [&VVC[..364], &replacement, &VVC[187..306]].concat();
    let s = Inputs::from_bytes("pps.vvc", bytes.into(), Some(Path::new("pps.vvc"))).unwrap();
    let graph = s.presentation();
    assert_eq!(graph.configurations().len(), 2);
    for (i, (slice, pps)) in [(5, 2), (8, 7)].into_iter().enumerate() {
        let config = &graph.configurations()[i];
        assert_eq!(
            config.units,
            [SubUnitId(1), SubUnitId(pps), SubUnitId(4), SubUnitId(3)]
        );
        assert_eq!(
            graph
                .action_for_unit(SubUnitId(slice))
                .unwrap()
                .configuration,
            Some(config.id)
        );
    }
    assert_eq!(
        graph.action_for_unit(SubUnitId(2)).unwrap().kind,
        ActionKind::Configure(graph.configurations()[0].id)
    );
    assert_eq!(
        graph.action_for_unit(SubUnitId(7)).unwrap().kind,
        ActionKind::Configure(graph.configurations()[1].id)
    );
}

#[test]
fn vvc_suffix_aps_belongs_to_one_au_and_configures_the_next() {
    // Repeat the LMCS APS from NAL 3 as a suffix after the first picture.
    let suffix = VvcNalUnit::try_new(
        VvcNaluHeader::new(VvcNaluType::SuffixApsNut),
        Bytes::from_static(&VVC[150..162]),
    )
    .unwrap()
    .encode_to_vec()
    .unwrap();
    let bytes = [&VVC[..364], &[0, 0, 0, 1], &suffix, &VVC[364..]].concat();
    let s = Inputs::from_bytes("aps.vvc", bytes.into(), Some(Path::new("aps.vvc"))).unwrap();
    let graph = s.presentation();
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 3);
    assert_eq!(
        index.for_unit(SubUnitId(7)).next().unwrap().record,
        FrameId(5)
    );
    assert_eq!(graph.configurations().len(), 2);
    let previous = &graph.configurations()[0];
    let updated = &graph.configurations()[1];
    assert!(previous.units.contains(&SubUnitId(3)));
    assert!(!previous.units.contains(&SubUnitId(7)));
    assert!(updated.units.contains(&SubUnitId(7)));
    assert!(!updated.units.contains(&SubUnitId(3)));
    assert_eq!(updated.record, FrameId(9));
    assert_eq!(
        graph.action_for_unit(SubUnitId(7)).unwrap().kind,
        ActionKind::Configure(updated.id)
    );
    assert_eq!(s.sub_units[7].byte_range, 368..368 + suffix.len());
}

#[test]
fn vvc_requires_a_complete_slice_grid_and_only_marks_the_proven_idr() {
    // The two-slice framing vectors from codec-vvc use a standalone PH.
    // The synthetic entropy suffixes only serve to delimit the slices.
    for (kind, access) in [
        (VvcNaluType::IdrNLp, VvcRandomAccess::Idr),
        (VvcNaluType::CraNut, VvcRandomAccess::Cra),
        (VvcNaluType::GdrNut, VvcRandomAccess::Gdr),
    ] {
        let mut bytes = VVC[7..124].to_vec();
        let sps = &mut bytes[6..]; // after the start code and NAL header
        sps[1] = 0x0b;
        sps[6] |= 0x80;
        sps[18] &= 0xef;
        let ph = if kind == VvcNaluType::GdrNut {
            [0xa8, 0x03, 0x30]
        } else {
            [0x88, 0x01, 0x80]
        };
        // Entry point offset + 1 is two bytes. Each tile has two bytes.
        let (first, last) = if kind == VvcNaluType::IdrNLp {
            (
                [0x09, 0xe0, 0xab, 0xcd, 0xef, 0x80],
                [0x49, 0xe0, 0xef, 0xab, 0xcd, 0x80],
            )
        } else {
            (
                [0x07, 0x3c, 0xab, 0xcd, 0xef, 0x80],
                [0x47, 0x3c, 0xef, 0xab, 0xcd, 0x80],
            )
        };
        let append = |bytes: &mut Vec<u8>, kind, payload: &[u8]| {
            let nal =
                VvcNalUnit::try_new(VvcNaluHeader::new(kind), Bytes::copy_from_slice(payload))
                    .unwrap();
            bytes.extend_from_slice(&[0, 0, 0, 1]);
            bytes.extend(nal.encode_to_vec().unwrap());
        };
        append(
            &mut bytes,
            VvcNaluType::PpsNut,
            &[0, 0, 0x20, 0x40, 0xc2, 0x07, 0xd2, 0x53, 0x08, 0x01],
        );
        append(&mut bytes, VvcNaluType::PhNut, &ph);
        append(&mut bytes, kind, &first);
        let parse = |bytes: Vec<u8>| {
            Inputs::from_bytes("slice.vvc", bytes.into(), Some(Path::new("slice.vvc"))).unwrap()
        };
        let incomplete = parse(bytes.clone());
        assert!(incomplete.presentation().pictures().is_empty());
        assert!(incomplete.frames.iter().all(|f| f.kind == FrameKind::Unit));
        let uncommitted = view(&incomplete, EntityAnchor::SubUnit(SubUnitId(3)));
        assert!(uncommitted.tree.find_by_path("missing_context").is_some());
        append(&mut bytes, kind, &last);
        let s = parse(bytes);
        let graph = s.presentation();
        assert_eq!(graph.pictures().len(), 1);
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames()[0].coded, 2..5);
        let ph = view(&s, EntityAnchor::SubUnit(SubUnitId(2)));
        assert!(ph.tree.find_by_path("ph_pic_order_cnt_lsb").is_some());
        for id in [3, 4] {
            let slice = view(&s, EntityAnchor::SubUnit(SubUnitId(id)));
            assert!(slice.error_message.is_none(), "{:?}", slice.error_message);
            assert_eq!(
                slice.tree.find_by_path("sh_slice_address").unwrap().value,
                SyntaxValue::UInt(u64::from(id - 3))
            );
            assert!(
                slice
                    .tree
                    .find_by_path("sh_entry_point_offset_minus1")
                    .is_some()
            );
            assert!(slice.tree.find_by_path("ph_pic_order_cnt_lsb").is_none());
        }
        assert!(
            matches!(index.frames()[0].syntax, FrameSyntax::Vvc { access: actual, .. } if actual == access)
        );
        let action = graph.action_for_unit(SubUnitId(2)).unwrap();
        assert_eq!(action.record, FrameId(3));
        assert_eq!(action.units, [SubUnitId(2), SubUnitId(3), SubUnitId(4)]);
        let refs = s.picture_references(action.record).unwrap();
        assert!(
            refs.slices
                .iter()
                .map(|slice| slice.sub_unit_id)
                .eq([SubUnitId(3), SubUnitId(4)])
        );
        assert!(s.picture_references(FrameId(2)).is_none());
        assert!(s.picture_references(FrameId(4)).is_none());
        if access == VvcRandomAccess::Gdr {
            assert_eq!(graph.pictures()[0].output, PictureOutput::Hidden);
            assert!(graph.displays().is_empty());
        } else {
            assert_eq!(graph.pictures()[0].output, PictureOutput::Immediate);
            assert_eq!(graph.displays().len(), 1);
        }
        assert_eq!(s.picture_continuation(FrameId(3)), Some(FrameId(4)));
        assert_eq!(s.presentation_end_record(FrameId(3)), FrameId(4));
        let key = access == VvcRandomAccess::Idr;
        assert_eq!(s.frames[3].kind == FrameKind::VideoKey, key);
        // A cold CRA or GDR can start decoder replay. The GDR itself
        // still has no display output, and only the IDR marks a keyframe.
        assert_eq!(s.nearest_restart_before(FrameId(4)), Some(FrameId(3)));
        assert_eq!(
            index.frames()[0].reconstruction_supported,
            access != VvcRandomAccess::Gdr
        );
    }
}

#[test]
fn vvc_preserves_ignored_and_application_nals_without_attributing_a_false_slice() {
    let raw = [
        &VVC[..187],
        &[0, 0, 0, 1, 0, 0xe1, 0x80],
        &[0, 0, 0, 1, 0x40, 0x41, 0x80],
        &VVC[187..306],
        &[0, 0, 0, 1, 0, 0xf1, 0x80],
        &VVC[306..],
    ]
    .concat();
    let s = Inputs::from_bytes("metadata.vvc", raw.into(), None).unwrap();
    check_video_track(&s, codecs::VVC, 3);
    let first = &assemblies(&s).unwrap().frames()[0];
    assert_eq!(first.group, 0..10);
    assert_eq!(first.coded, 7..8);
    assert_eq!(first.record, FrameId(7));
    assert_eq!(s.frames[7].kind, FrameKind::VideoKey);
    assert_eq!(
        s.picture_references(first.record).unwrap().slices[0].sub_unit_id,
        SubUnitId(7)
    );
    for (id, field) in [
        (5, "unspecified_payload"),
        (6, "discarded_payload"),
        (8, "unspecified_payload"),
    ] {
        let packet = view(&s, EntityAnchor::Packet(PacketId(id)));
        assert!(packet.error_message.is_none());
        let payload = packet.tree.find_by_path(field).unwrap();
        assert_eq!(payload.span.byte_range(), 6..7);
        assert_eq!(packet.raw_bytes[6], 0x80);
        assert!(s.presentation().action_for_unit(SubUnitId(id)).is_none());
    }
}

#[test]
fn vvc_missing_zero_at_a_later_au_keeps_the_previous_picture_and_marks_its_wire_prefix() {
    for extra in [&[][..], &[0, 0, 1, 0, 0xe9, 0x80]] {
        let good = [&VVC[..364], &[0], extra, &VVC[371..]].concat();
        let s = Inputs::from_bytes("valid.vvc", good.into(), None).unwrap();
        check_video_track(&s, codecs::VVC, 3);
        let bad = [&VVC[..364], extra, &VVC[371..], VVC].concat();
        let s = Inputs::from_bytes("damaged.vvc", bad.into(), None).unwrap();
        let index = assemblies(&s).unwrap();
        assert_eq!(index.frames().len(), 4);
        assert_eq!(index.frames()[0].group, 0..7);
        assert_eq!(s.frames[5].kind, FrameKind::VideoKey);
        assert!(s.frames[7].is_corrupted);
        assert!(s.packets[7].summary.contains("zero_byte"));
        let packet = view(&s, EntityAnchor::Packet(PacketId(7)));
        assert!(
            packet
                .error_message
                .as_deref()
                .is_some_and(|e| e.contains("zero_byte"))
        );
        let field = packet
            .tree
            .find_by_path("start_code_prefix_one_3bytes")
            .unwrap();
        assert_eq!(field.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(field.span.byte_range(), 0..3);
        let bare = view(&s, EntityAnchor::SubUnit(SubUnitId(7)));
        assert!(bare.error_message.is_none());
    }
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
fn truncated_pps_cannot_set_the_track_size() {
    // Real VTM PPS cut after the height. Its one remaining zero cannot
    // contain rbsp_stop_one_bit. Change the claimed width from 128 to 136.
    let mut pps = VVC[124..135].to_vec();
    pps[8] = 0x22;
    let input = [pps.as_slice(), VVC].concat();
    let s = Inputs::from_bytes(
        "truncated.vvc",
        input.into(),
        Some(Path::new("truncated.vvc")),
    )
    .unwrap();
    assert!(s.frames[0].is_corrupted);
    assert_eq!(s.sub_units[0].kind, SubUnitKind::RawPayload);
    assert_eq!(s.tracks[0].width.zip(s.tracks[0].height), Some((128, 96)));
    assert!(!s.frames[3].is_corrupted);
}

#[test]
#[ignore = "requires the AVM v1.0.0 avmdec reference decoder on PATH"]
fn av2_display_order_matches_reference_pixels_for_raw_and_ivf() {
    use std::{
        io::{Seek, Write},
        process::Command,
    };

    fn decode(input: &[u8]) -> Vec<u8> {
        // AVM probes a raw OBU stream by seeking back to its start.
        let mut source = tempfile::tempfile().unwrap();
        source.write_all(input).unwrap();
        source.rewind().unwrap();
        let output = Command::new("avmdec")
            .args([
                "--i420",
                "--threads=1",
                "--output-bit-depth=8",
                "-o",
                "-",
                "-",
            ])
            .stdin(source)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    }

    let raw = raw_av2();
    let pixels = decode(IVF);
    assert_eq!(pixels, decode(&raw));
    let session = Inputs::from_bytes("raw.av2", raw, Some(Path::new("raw.av2"))).unwrap();
    let graph = session.presentation();
    let index = assemblies(&session).unwrap();
    const SIZE: usize = 128 * 96 * 3 / 2;
    assert_eq!(pixels.len(), 3 * SIZE);
    assert_eq!(graph.displays().len(), 3);
    for (event, image) in graph.displays().iter().zip(pixels.as_chunks::<SIZE>().0) {
        let picture = graph.picture(event.target.unwrap()).unwrap();
        let unit = graph.action(picture.producer).unwrap().units[0];
        let assembly = index.for_unit(unit).next().unwrap();
        let FrameSyntax::Av2 {
            order_hint: Some(hint),
            ..
        } = assembly.syntax
        else {
            panic!()
        };
        // Independent source pattern at the centre of each top-row luma block.
        for block in 0..8 {
            let y = 16 + 28 * ((hint as usize + block) % 8);
            assert!(image[8 * 128 + block * 16 + 8].abs_diff(y as u8) <= 8);
        }
    }
}

#[test]
fn av2_links_the_same_three_temporal_units_to_raw_obus_and_two_ivf_records() {
    let raw = raw_av2();
    let s = Inputs::from_bytes("raw.obu", raw.clone(), Some(Path::new("raw.obu"))).unwrap();
    let ivf = Inputs::from_bytes("source.ivf", Bytes::from_static(IVF), None).unwrap();
    assert_eq!(s.format, formats::AV2_OBU);
    assert_eq!(ivf.format, formats::IVF);
    check_video_track(&s, codecs::AV2, 3);
    check_video_track(&ivf, codecs::AV2, 2);
    assert_eq!(s.tracks[0].width.zip(s.tracks[0].height), Some((128, 96)));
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
    assert_eq!(ivf.frames[0].kind, FrameKind::VideoKey);
    assert_eq!(ivf.frames[1].kind, FrameKind::VideoDelta);
    assert_eq!(assemblies(&ivf).unwrap().for_record(FrameId(1)).count(), 2);
    assert_eq!(s.presentation().has_display(FrameId(4)), None);
    for (session, records) in [(&s, [2, 4, 6]), (&ivf, [0, 1, 1])] {
        let index = assemblies(session).unwrap();
        let graph = session.presentation();
        assert_eq!(index.frames().len(), 3);
        assert_eq!(graph.pictures().len(), 3);
        assert_eq!(graph.configurations().len(), 1);
        let config = &graph.configurations()[0];
        assert_eq!(config.units, [SubUnitId(1)]);
        assert!(
            session
                .configuration_spans(config.id)
                .map(|s| s.range)
                .eq([session.sub_units[1].byte_range.clone()])
        );
        // Decoding order is 0, 2, 1. Presenting hint 1 also releases hint 2.
        // Two IVF timestamps cannot be reassigned to three TUs.
        let expected = [
            (0..3, 2, Av2Output::Immediate, 0),
            (3..5, 4, Av2Output::Implicit, 2),
            (5..7, 6, Av2Output::Immediate, 1),
        ];
        for (i, (group, coded, output, hint)) in expected.into_iter().enumerate() {
            let frame = &index.frames()[i];
            assert_eq!(frame.record, FrameId(records[i]));
            assert_eq!(frame.group, group);
            assert_eq!(frame.coded, coded..coded + 1);
            assert_eq!(frame.display_size, Some((128, 96)));
            let FrameSyntax::Av2 {
                access,
                output: actual,
                order_hint,
                sequence,
                multi_frame,
                ..
            } = frame.syntax
            else {
                panic!()
            };
            assert_eq!(access == Av2RandomAccess::Closed, i == 0);
            assert_eq!((actual, order_hint), (output, Some(hint)));
            assert_eq!((sequence, multi_frame), (SubUnitId(1), None));
            for unit in session.sub_units.range(group) {
                assert!(index.for_unit(unit.id).eq([frame]));
            }
            let unit = &session.sub_units[coded];
            let action = graph.action_for_unit(unit.id).unwrap();
            assert_eq!(action.record, frame.record);
            assert_eq!(action.configuration, Some(config.id));
            assert_eq!(action.kind, ActionKind::Reconstruct(PictureId(i as u32)));
            assert!(
                session
                    .action_spans(action.id)
                    .map(|s| s.range)
                    .eq([unit.byte_range.clone()])
            );
            assert_eq!(action.display.is_some(), output == Av2Output::Immediate);
            assert_eq!(
                graph.pictures()[i].output,
                if i == 1 {
                    PictureOutput::Implicit
                } else {
                    PictureOutput::Immediate
                }
            );
        }
        assert!(graph.displays().iter().map(|e| e.target).eq([
            Ok(PictureId(0)),
            Ok(PictureId(2)),
            Ok(PictureId(1))
        ]));
        let trigger = graph.pictures()[2].producer;
        assert_eq!(graph.displays()[2].trigger, trigger);
        assert_eq!(
            graph.action(trigger).unwrap().display,
            Some(graph.displays()[1].id)
        );
        assert_eq!(
            graph.first_display_for_picture(PictureId(1)),
            Some(&graph.displays()[2])
        );
        assert!(
            graph
                .displays_for_record(FrameId(records[2]))
                .map(|e| e.id.0)
                .eq([1, 2])
        );
        assert!(
            graph
                .displays()
                .iter()
                .all(|e| session.display_time(e.id).is_none())
        );
    }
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
        let base = if i < 3 { 44 } else { 56 };
        assert_eq!(ivf_unit.byte_range, base + range.start..base + range.end);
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
fn headers_and_unconfigured_pictures_remain_physical_records() {
    let raw = raw_av2();
    for (bytes, name, codec) in [
        (Bytes::from_static(&VVC[..187]), "params.vvc", codecs::VVC),
        (Bytes::from_static(&VVC[364..]), "orphan.vvc", codecs::VVC),
        (raw.slice(..24), "seq.av2", codecs::AV2),
        (raw.slice(242..), "orphan.av2", codecs::AV2),
        (ivf_records(&[(33, &raw[..24])]), "seq.ivf", codecs::AV2),
    ] {
        let session = Inputs::from_bytes(name, bytes, Some(Path::new(name))).unwrap();
        check_video_track(&session, codec, 0);
        assert!(assemblies(&session).unwrap().frames().is_empty());
        assert!(session.presentation().actions().is_empty());
        assert!(session.frames.iter().all(|f| f.kind == FrameKind::Unit));
        assert_eq!(
            (session.tracks[0].width, session.tracks[0].height),
            (None, None)
        );
        if session.format == formats::IVF {
            let header = session.ivf_header().unwrap();
            assert_eq!((header.width, header.height), (128, 96));
            assert_eq!(session.frame_time(FrameId(0)).unwrap().ticks, 33);
        }
    }
}

#[test]
fn av2_binds_the_selected_multi_frame_header_and_keeps_frame_size_overrides_local() {
    let raw = raw_av2();
    let td = &raw[..2];
    // Sequence 0, MFH 1. Two revisions of the same ID signal 64×48 and
    // 60×40. Only the fourth picture overrides the latter with 32×24.
    let mfh = obu(Av2ObuType::MultiFrameHeader, &[0xee, 0xe7, 0xe5, 0xe2]);
    let replacement = obu(Av2ObuType::MultiFrameHeader, &[0xee, 0xe7, 0x64, 0xe2]);
    let key = obu(
        Av2ObuType::ClosedLoopKey,
        &[0xa3, 0x04, 0x0f, 0x80, 0x00, 0x00, 0xb0],
    );
    // The five immediate pictures share an output interval. Keep order_hint
    // increasing from 4 through 8 across the MFH replacement and override.
    let regular = |payload: &'static [u8]| obu(Av2ObuType::RegularTileGroup, payload);
    let next = regular(&[0xa4, 0x16, 0x83, 0xe0, 0x00, 0x00, 0xb0]);
    let updated = regular(&[0xa4, 0x1a, 0x83, 0xe0, 0x00, 0x00, 0xb0]);
    let smaller = regular(&[0xa6, 0x1e, 0x8f, 0x97, 0x0f, 0x80, 0x00, 0x00, 0xb0]);
    let restored = regular(&[0xa4, 0x22, 0x83, 0xe0, 0x00, 0x00, 0xb0]);
    let first = [&raw[..24], &mfh, &key].concat();
    let inherited = [td, &next].concat();
    let changed = [td, &replacement, &updated].concat();
    let resized = [td, &smaller].concat();
    let after_override = [td, &restored].concat();
    let input = ivf_records(&[
        (0, &first),
        (1, &inherited),
        (2, &changed),
        (3, &resized),
        (4, &after_override),
    ]);
    let s = Inputs::from_bytes("sizes.ivf", input, None).unwrap();
    let header = s.ivf_header().unwrap();
    assert_eq!((header.width, header.height), (128, 96));
    assert_eq!(s.tracks[0].width.zip(s.tracks[0].height), Some((64, 48)));
    let index = assemblies(&s).unwrap();
    let graph = s.presentation();
    assert_eq!(index.frames().len(), 5);
    assert_eq!(graph.displays().len(), 5);
    assert_eq!(graph.configurations().len(), 2);
    for (i, size) in [(64, 48), (64, 48), (60, 40), (32, 24), (60, 40)]
        .into_iter()
        .enumerate()
    {
        let frame = &index.frames()[i];
        assert_eq!(frame.display_size, Some(size));
        let config = &graph.configurations()[usize::from(i >= 2)];
        let mfh = SubUnitId(if i < 2 { 2 } else { 7 });
        assert_eq!(config.units, [SubUnitId(1), mfh]);
        let unit = s.sub_units[frame.coded.start].id;
        let syntax = view(&s, EntityAnchor::SubUnit(unit));
        assert_eq!(syntax.error_message, None);
        assert_eq!(
            syntax.tree.find_by_path("order_hint").unwrap().value,
            SyntaxValue::UInt(4 + i as u64)
        );
        assert_eq!(
            syntax.tree.find_by_path("base_q_idx").unwrap().value,
            SyntaxValue::UInt(124)
        );
        assert_eq!(
            syntax.tree.find_by_path("frame_width_minus_1").is_some(),
            i == 3
        );
        let action = graph.action_for_unit(unit).unwrap();
        assert_eq!(action.configuration, Some(config.id));
        assert_eq!(
            graph.action_for_unit(mfh).unwrap().kind,
            ActionKind::Configure(config.id)
        );
    }
}

#[test]
fn av2_new_sequence_releases_before_its_key_only_after_unbroken_history() {
    let raw = raw_av2();
    // Complete the delayed TU by starting another CLK. A stray delimiter
    // between them makes an empty TU and breaks the proof of output order.
    for (gap, expected) in [(&raw[..0], &[0, 1, 2][..]), (&raw[..2], &[0, 2][..])] {
        let input = [&raw[..474], gap, &raw[..242]].concat();
        let session =
            Inputs::from_bytes("restart.av2", input.into(), Some(Path::new("restart.av2")))
                .unwrap();
        let graph = session.presentation();
        assert_eq!(graph.pictures().len(), 3);
        let shown: Vec<_> = graph
            .displays()
            .iter()
            .map(|d| d.target.unwrap().0)
            .collect();
        assert_eq!(shown, expected);
        let key = graph.pictures()[2].producer;
        assert_eq!(
            graph.action(key).unwrap().display,
            Some(graph.displays().last().unwrap().id)
        );
        let earlier = graph.first_display_for_picture(PictureId(1));
        assert_eq!(earlier.map(|d| d.trigger), gap.is_empty().then_some(key));
        assert_eq!(graph.displays_for_action(key).count(), expected.len() - 1);
    }
}

#[test]
fn av2_discards_stale_state_and_recovers_at_a_verified_sequence() {
    let raw = raw_av2();
    // An empty TU invalidates the old sequence. The following two frames
    // still have complete physical OBUs. Only a fresh header restores them.
    let bytes = [&raw[..242], &raw[..2], &raw[242..], &raw[..242]].concat();
    let s = Inputs::from_bytes("reset.av2", bytes.into(), Some(Path::new("reset.av2"))).unwrap();
    check_video_track(&s, codecs::AV2, 2);
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 2);
    assert_eq!(index.frames()[0].group, 0..3);
    assert_eq!(index.frames()[1].group, 8..11);
    assert!(s.frames.range(3..8).all(|f| f.kind == FrameKind::Unit));
    assert_eq!(s.presentation().configurations().len(), 2);
    assert_eq!(s.presentation().configurations()[1].units, [SubUnitId(9)]);
    assert!(index.for_unit(SubUnitId(5)).next().is_none());
    assert!(
        view(&s, EntityAnchor::SubUnit(SubUnitId(5)))
            .error_message
            .is_none()
    );
}

#[test]
fn a_deferred_av2_header_error_points_to_the_coded_obu_and_preserves_the_next_delimiter() {
    let raw = raw_av2();
    // A valid OBU prefix and stop bit, but no mandatory quantizer.
    let short = obu(Av2ObuType::ClosedLoopKey, &[0xe6, 0x01]);
    let bytes = [&raw[..24], &short, &raw[..242]].concat();
    let s = Inputs::from_bytes("short.av2", bytes.into(), Some(Path::new("short.av2"))).unwrap();
    assert!(
        s.sub_units[2].label.contains("av2.frame_header"),
        "{}",
        s.sub_units[2].label
    );
    assert_eq!(s.frames[2].kind, FrameKind::Unit);
    assert!(!s.sub_units[3].label.contains("assembly"));
    let errors: Vec<_> = s
        .diagnostics
        .iter()
        .filter(|d| d.severity == DiagnosticSeverity::Error)
        .collect();
    assert_eq!(errors.len(), 1, "{errors:?}");
    let error = errors[0];
    assert_eq!(error.code, "AV2_ASSEMBLY_INVALID");
    assert_eq!(error.frame_id, Some(FrameId(2)));
    assert_eq!(error.packet_id, Some(PacketId(2)));
    assert_eq!(error.timestamp_ms, None);
    assert!(error.detail.contains("av2.frame_header"));
    let range = &s.sub_units[2].byte_range;
    assert!(
        error
            .detail
            .contains(&format!("{}..{}", range.start, range.end))
    );
    assert_eq!(assemblies(&s).unwrap().frames().len(), 1);
    assert_eq!(assemblies(&s).unwrap().frames()[0].group, 3..6);
    assert_eq!(s.frames[5].kind, FrameKind::VideoKey);
}

#[test]
fn av2_resolves_a_show_existing_slot_to_its_hidden_reconstruction() {
    let raw = raw_av2();
    // SVT sequence 0. A regular intra-only frame, no immediate or implicit
    // output, order hint 4 and refresh slot 2. The SEF selects that slot.
    let hidden = obu(
        Av2ObuType::RegularTileGroup,
        &[0xe0, 0x12, 0x83, 0xe0, 0x00, 0x00, 0xb0],
    );
    let sef = obu(Av2ObuType::RegularSef, &[0xd6]);
    let bytes = [&raw[..242], &raw[..2], &hidden, &sef].concat();
    let s = Inputs::from_bytes("hidden.av2", bytes.into(), Some(Path::new("hidden.av2"))).unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(index.for_unit(SubUnitId(3)).count(), 2);
    assert_eq!(index.frames()[1].group, 3..6);
    assert_eq!(index.frames()[2].group, 3..6);
    assert!(matches!(
        index.frames()[1].syntax,
        FrameSyntax::Av2 {
            output: Av2Output::NotOutput,
            existing_slot: None,
            order_hint: Some(4),
            ..
        }
    ));
    assert!(matches!(
        index.frames()[2].syntax,
        FrameSyntax::Av2 {
            output: Av2Output::ShowExisting,
            existing_slot: Some(2),
            ..
        }
    ));
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 2);
    assert_eq!(graph.pictures()[1].output, PictureOutput::Hidden);
    assert_eq!(graph.displays().len(), 2);
    assert_eq!(graph.has_display(FrameId(4)), Some(false));
    assert_eq!(graph.has_display(FrameId(5)), Some(true));
    // A hidden producer is still independent of the explicit SEF at #5.
    assert_eq!(s.presentation_end_record(FrameId(4)), FrameId(4));
    assert_eq!(s.frames[5].kind, FrameKind::VideoDelta);
    let show = graph.action_for_unit(SubUnitId(5)).unwrap();
    assert_eq!(show.kind, ActionKind::ShowExisting { slot: 2 });
    assert_eq!(
        graph.display(show.display.unwrap()).unwrap().target,
        Ok(PictureId(1))
    );
    assert_eq!(
        index.av2_sources(SubUnitId(5)),
        Some(&codec_av2::frame::Av2FrameSources::ShowExisting(SubUnitId(
            4
        )))
    );
    assert!(s.diagnostics.is_empty(), "{:?}", s.diagnostics);

    // A hidden reconstruction cannot suppress the instruction sharing its
    // IVF timestamp, or a preceding unassembled frame.
    let start = [&raw[..2], &hidden].concat();
    let together = [start.as_slice(), &sef].concat();
    let split = ivf_records(&[(0, &raw[..242]), (9, &start), (11, &sef)]);
    let orphan = [&raw[24..242], &raw[..24], &hidden].concat();
    for (input, expected) in [
        (ivf_records(&[(0, &raw[..242]), (9, &together)]), Some(true)),
        (split, Some(false)),
        (ivf_records(&[(9, &orphan), (11, &sef)]), None),
    ] {
        let ivf = Inputs::from_bytes("hidden.ivf", input, None).unwrap();
        let graph = ivf.presentation();
        let picture = graph.pictures().last().unwrap();
        assert_eq!(picture.output, PictureOutput::Hidden);
        let record = graph.action(picture.producer).unwrap().record;
        assert_eq!(ivf.frame_time(record).unwrap().ticks, 9);
        assert_eq!(graph.has_display(record), expected);
        let show = graph.actions().last().unwrap();
        assert_eq!(show.kind, ActionKind::ShowExisting { slot: 2 });
        assert_eq!(
            graph.display(show.display.unwrap()).unwrap().target,
            Ok(picture.id)
        );
        assert_eq!(graph.has_display(show.record), Some(true));
    }
}

#[test]
fn av2_fragmented_coded_inputs_exclude_ivf_headers_and_intervening_padding() {
    let mut first = raw_av2()[..24].to_vec();
    assert_eq!(first[23], 0xa1);
    first[23] = 0xb1; // two tile columns
    first.extend(obu(
        Av2ObuType::ClosedLoopKey,
        &[0xe6, 0x00, 0x03, 0xe0, 0x00, 0x08, 0xb0], // tile 0
    ));
    let padding = obu(Av2ObuType::Padding, &[]);
    let tail = obu(Av2ObuType::ClosedLoopKey, &[0x38, 0xb0]); // tile 1
    let second = [padding.as_slice(), &tail].concat();
    let input = ivf_records(&[(90, &first), (11, &second)]);
    let s = Inputs::from_bytes("tiles.ivf", input.clone(), None).unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 1);
    assert_eq!(index.frames()[0].group, 0..5);
    assert_eq!(index.frames()[0].coded, 2..5);
    assert!(matches!(
        index.frames()[0].syntax,
        FrameSyntax::Av2 {
            access: Av2RandomAccess::Closed,
            ..
        }
    ));
    let graph = s.presentation();
    assert_eq!(graph.pictures().len(), 1);
    assert_eq!(s.frames[0].kind, FrameKind::VideoKey);
    assert_eq!(s.frames[1].kind, FrameKind::Unit);
    let start = graph.action_for_unit(SubUnitId(2)).unwrap();
    assert_eq!(start.units, [SubUnitId(2), SubUnitId(4)]);
    assert!(graph.action_for_unit(SubUnitId(3)).is_none());
    assert_eq!(graph.action_for_unit(SubUnitId(4)), Some(start));
    assert!(
        s.action_spans(start.id)
            .map(|s| s.range)
            .eq([68..77, 91..95])
    );
    let continuation = view(&s, EntityAnchor::SubUnit(SubUnitId(4)));
    assert_eq!(continuation.error_message, None);
    assert_eq!(continuation.raw_bytes.as_ref(), tail.as_slice());
    let start_tile = continuation
        .tree
        .find_by_path("tile_group_obu.tg_start")
        .unwrap();
    assert_eq!(start_tile.value, SyntaxValue::UInt(1));
    assert_eq!(start_tile.span.start.to_wire_bits(), 19);
    let data = continuation.tree.find_by_path("tiles[1].data").unwrap();
    assert_eq!(data.span.byte_range(), 3..4);
    assert_eq!(continuation.tree.coverage().opaque_ranges, 0);
    assert_eq!(s.action_last_record(start.id), Some(FrameId(1)));
    assert_eq!(s.picture_continuation(FrameId(0)), Some(FrameId(1)));
    assert_eq!(s.presentation_end_record(FrameId(0)), FrameId(1));
    assert_eq!(s.frame_time(FrameId(0)).unwrap().ticks, 90);
    assert_eq!(s.frame_time(FrameId(1)).unwrap().ticks, 11);
    assert_eq!(s.display_time(start.display.unwrap()), None);
}

#[test]
fn an_ivf_record_cannot_restart_at_a_fragment_or_an_interior_closed_tu() {
    let raw = raw_av2();
    // The first TU crosses a record boundary. A second complete CLK follows
    // inside record 1. Only record 2 begins at a closed TU boundary.
    let middle = [&raw[24..242], &raw[..242]].concat();
    let input = ivf_records(&[(90, &raw[..24]), (11, &middle), (76, &raw[..242])]);
    let s = Inputs::from_bytes("aligned.ivf", input, None).unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 3);
    assert_eq!(index.for_record(FrameId(1)).count(), 2);
    assert!(index.frames().iter().all(|f| matches!(
        f.syntax,
        FrameSyntax::Av2 {
            access: Av2RandomAccess::Closed,
            ..
        }
    )));
    assert_eq!(s.frames[0].kind, FrameKind::Unit);
    assert_eq!(s.frames[1].kind, FrameKind::VideoDelta);
    assert_eq!(s.frames[2].kind, FrameKind::VideoKey);
    assert_eq!(s.nearest_restart_before(FrameId(1)), None);
    assert_eq!(s.nearest_restart_before(FrameId(2)), Some(FrameId(2)));
    assert_eq!(s.presentation().displays_for_record(FrameId(1)).count(), 2);
    assert!(
        s.presentation()
            .displays()
            .iter()
            .all(|d| s.display_time(d.id).is_none())
    );
    assert_eq!(s.frame_time(FrameId(1)).unwrap().ticks, 11);
}

#[test]
fn av2_invalid_ivf_timebase_keeps_ticks_and_assembly_without_indexing_fake_time() {
    let mut bytes = IVF.to_vec();
    bytes[16..20].fill(0);
    let s = Inputs::from_bytes("no-clock.ivf", bytes.into(), None).unwrap();
    assert_eq!(s.ivf_record(FrameId(1)).unwrap().timestamp, 1);
    assert_eq!(s.presentation().pictures().len(), 3);
    assert!(s.frames.iter().all(|f| s.frame_time(f.id).is_none()));
    assert!(s.nearest_presentation(TrackId(0), 0).is_none());
    assert!(s.nearest_decode_time(0).is_none());
    assert!(
        s.diagnostics
            .iter()
            .any(|d| d.code == "IVF_INVALID_TIMEBASE")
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
    let x = include_bytes!("../../../codec/av2/tests/data/avm-x-restart.obu");
    let waiting = &x[523..544];
    let header = &x[544..577];
    assert_ne!(detect_format(waiting, None), formats::AV2_OBU);
    assert_ne!(
        detect_format(&[waiting, &header[2..]].concat(), None),
        formats::AV2_OBU
    );
    assert_eq!(
        detect_format(&[waiting, header].concat(), None),
        formats::AV2_OBU
    );
    assert_ne!(detect_format(&VVC[..13], None), formats::VVC_ANNEX_B);
    assert_eq!(
        detect_format(IVF, Some(Path::new("recording.av2"))),
        formats::IVF
    );
    assert_eq!(
        detect_format(b"\x12\0", Some(Path::new("av1.obu"))),
        formats::AV1_OBU
    );
    // A start code and a partial SPS cannot distinguish an unlabelled
    // capture. An explicit extension still selects the intended reader.
    for (prefix, name, complete, format) in [
        (
            b"\0\0\x01\x67\x64",
            "capture.h264",
            &include_bytes!("../../decode/tests/avc_cavlc.h264")[..],
            formats::AVC_ANNEX_B,
        ),
        (
            b"\0\0\x01\x42\x01",
            "capture.h265",
            &include_bytes!("../../decode/tests/pq-hevc.h265")[..],
            formats::HEVC_ANNEX_B,
        ),
    ] {
        assert_eq!(
            detect_format(prefix, None),
            analyzer_inputs::InputFormat::UNKNOWN
        );
        assert_eq!(detect_format(prefix, Some(Path::new(name))), format);
        assert_eq!(detect_format(complete, None), format);
    }
}

#[test]
fn vvc_detection_skips_discarded_units_and_checks_conflicting_avc_sps() {
    let reserved = [0, 0, 0, 1, 0, 0x21, 0x81];
    let vvc = [reserved.as_slice(), VVC].concat();
    assert_eq!(detect_format(&vvc, None), formats::VVC_ANNEX_B);
    assert_ne!(detect_format(&reserved, None), formats::VVC_ANNEX_B);

    // AVC SEI type 121 with a 48-byte payload. Its first bytes also parse
    // as a VVC SPS prefix. The following AVC sequence resolves the tie.
    let mut avc = vec![
        0, 0, 0, 1, 6, 0x79, 0x30, 0x0b, 2, 0x23, 0x80, 0, 0, 0x0f, 2, 0, 0x44, 0x1f, 0x29, 0xe8,
        0xb0,
    ];
    avc.extend([0x55; 34]);
    avc.push(0x80);
    avc.extend_from_slice(include_bytes!("../../decode/tests/avc_cavlc.h264"));
    let s = Inputs::from_bytes("capture.bin", avc.into(), None).unwrap();
    assert_eq!(s.format, formats::AVC_ANNEX_B);
    assert_eq!(s.indexed_samples(TrackId(0)), 3);
    assert!(!s.frames.iter().any(|frame| frame.is_corrupted));
}

#[test]
fn unit_exports_copy_only_selected_bytes_and_report_only_proven_pictures() {
    use analyzer_inputs::{ExportCapability, ExportRange, export_sample_bytes};
    for (input, first, last, bytes, picture) in [
        (Bytes::from_static(VVC), 1, 2, 7..144, None),
        (raw_av2(), 1, 2, 2..242, Some(FrameId(2))),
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
        assert_eq!(plan.first_picture, picture);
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
fn raw_range_exports_keep_physical_unit_boundaries_without_changing_gop_navigation() {
    use analyzer_inputs::{ExportRange, export_sample_bytes};
    for (input, name, key, first, last, range) in [
        (Bytes::from_static(VVC), "tail.vvc", 5, 7, 9, 364..462),
        (raw_av2(), "tail.av2", 2, 3, 4, 242..474),
    ] {
        let session = Inputs::from_bytes(name, input.clone(), Some(Path::new(name))).unwrap();
        assert_eq!(
            session.nearest_keyframe_before(FrameId(last as u32)),
            Some(FrameId(key))
        );
        assert_eq!(
            session.nearest_restart_before(FrameId(last as u32)),
            Some(FrameId(key))
        );
        assert_eq!(session.export_start_frame(first), first);
        for snap_to_gop_idr in [true, false] {
            let selection = ExportRange {
                start_frame: first,
                end_frame: last,
                snap_to_gop_idr,
            };
            let plan = session.export_plan(selection).unwrap();
            assert_eq!(
                (plan.output.start_frame, plan.output.end_frame),
                (first, last)
            );
            assert_eq!((plan.config_count, plan.prefix_units), (0, 0));
            let bytes = export_sample_bytes(&session, selection).unwrap();
            assert_eq!(bytes, input.slice(range.clone()));
            let cut = Inputs::from_bytes(name, bytes, Some(Path::new(name))).unwrap();
            assert_eq!(cut.frames.len(), last - first + 1);
            assert!(cut.presentation().pictures().is_empty());
            assert!(cut.clean_keyframes(TrackId(0)).is_empty());
        }
    }
    // IVF keeps its original container-level GOP selection behavior.
    let ivf = Inputs::from_bytes("source.ivf", Bytes::from_static(IVF), None).unwrap();
    let selection = ExportRange {
        start_frame: 1,
        end_frame: 1,
        snap_to_gop_idr: true,
    };
    assert_eq!(ivf.export_start_frame(1), 0);
    assert_eq!(ivf.export_plan(selection).unwrap().output.start_frame, 0);
    assert_eq!(export_sample_bytes(&ivf, selection).unwrap().as_ref(), IVF);
}

#[test]
fn damaged_obu_in_ivf_preserves_the_next_unit_and_record() {
    let mut bytes = IVF.to_vec();
    // A one-byte sequence header OBU has no body. Keep its valid length
    // prefix intact so the next OBU remains independently inspectable.
    bytes[45] = 4;
    let s = Inputs::from_bytes("damaged.ivf", bytes.into(), None).unwrap();
    assert!(s.frames[0].is_corrupted && !s.frames[1].is_corrupted);
    assert!(assemblies(&s).unwrap().frames().is_empty());
    assert!(s.presentation().pictures().is_empty());
    assert!(s.clean_keyframes(TrackId(0)).is_empty());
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
fn terminated_zero_length_recovers_at_the_next_obu_in_raw_and_ivf() {
    for prefix in [&[0][..], &[0x80, 0]] {
        let raw = raw_av2();
        let bytes = [&raw[..2], prefix, &raw[2..]].concat();
        assert_eq!(
            detect_format(&bytes, Some(Path::new("bad.obu"))),
            formats::AV2_OBU
        );
        assert_ne!(
            detect_format(&bytes[..2 + prefix.len()], None),
            formats::AV2_OBU
        );
        let elementary =
            Inputs::from_bytes("bad.av2", bytes.into(), Some(Path::new("bad.av2"))).unwrap();
        let ivf = Inputs::from_bytes("bad.ivf", ivf_after_delimiter(prefix), None).unwrap();
        assert_eq!(elementary.frames.len(), 8);
        assert!(elementary.frames[1].is_corrupted && !elementary.frames[2].is_corrupted);
        assert_eq!(ivf.frames[0].sub_units.len(), 4);
        assert!(ivf.frames[0].is_corrupted && !ivf.frames[1].is_corrupted);
        for (s, start) in [(&elementary, 2), (&ivf, 46)] {
            let next = start + prefix.len();
            assert_eq!(s.sub_units[1].kind, SubUnitKind::RawPayload);
            assert_eq!(s.sub_units[1].byte_range, start..next);
            assert_eq!(s.sub_units[2].byte_range, next..next + 22);
            let seq = view(s, EntityAnchor::SubUnit(s.sub_units[2].id));
            assert_eq!(
                seq.tree
                    .find_by_path("max_frame_width_minus_1")
                    .unwrap()
                    .value,
                SyntaxValue::UInt(127)
            );
        }
    }
}

#[test]
fn av2_timecode_preserves_physical_clock_sources_across_reordered_records() {
    use codec_av2::metadata::Av2MetadataType;
    // 30000/1001 clock. Only the key declares 01:15:20. The second and
    // third TUs carry just n_frames = 2 and 1, in decoding order.
    let timing = [11, 0x60, 4, 0, 0, 3, 0xe9, 0, 0, 0x75, 0x30, 0xa4];
    let full = [9, 0x20, 0x22, 4, 4, 0, 0x28, 0x78, 0x40, 0x80];
    let first = [&IVF[44..68], &timing, &full, &IVF[68..286]].concat();
    let next = |range: std::ops::Range<usize>, time: [u8; 3]| {
        [&[1, 8, 7, 0x20, 0x22, 4][..], &time, &[0x80], &IVF[range]].concat()
    };
    let second = next(300..530, [0, 1, 0]);
    let third = next(532..551, [0, 0, 0x80]);
    let data = ivf_records(&[(0, &first), (2, &second), (1, &third)]);
    let s = Inputs::from_bytes("time.ivf", data.clone(), None).unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(index.frames().len(), 3, "{:?}", s.diagnostics);
    let mut ticks = Vec::new();
    for (i, frame) in index.frames().iter().enumerate() {
        let metadata = index
            .av2_metadata(SubUnitId(frame.coded.start as u32))
            .unwrap();
        assert_eq!(metadata.updates, metadata.active);
        assert!(metadata.hashes.is_empty());
        let declared = &metadata.updates[0];
        assert_eq!(declared.kind, Av2MetadataType::Timecode);
        assert_eq!(
            s.sub_unit(declared.obu).unwrap().frame_id,
            FrameId(i as u32)
        );
        let (clock, fields) = metadata.timecode.as_ref().unwrap();
        assert_eq!(
            (clock.hours_value, clock.minutes_value, clock.seconds_value),
            (1, 15, 20)
        );
        ticks.push(clock.clock_timestamp.unwrap());
        for source in fields {
            assert_eq!(s.sub_unit(source.obu).unwrap().frame_id, FrameId(0));
            assert!(!source.inherited && !source.external);
            let range = source.payload.clone().unwrap();
            assert_eq!(&data[range], &full[4..9]);
        }
    }
    assert!(ticks[0] < ticks[2] && ticks[2] < ticks[1]);
}

#[test]
fn av2_index_limit_preserves_the_unexamined_tail_without_claiming_damage() {
    let limit = Av2ObuStream::MAX_OBUS as usize;
    // AV2 global padding with no payload. The original record has three OBUs.
    let padding = [0x02, 0xe4, 0x1f].repeat(limit - 2);
    let exact = Inputs::from_bytes("at.ivf", ivf_after_delimiter(&padding[3..]), None).unwrap();
    assert_eq!(exact.frames[0].sub_units.len(), limit);
    assert!(exact.diagnostics.is_empty());

    let s = Inputs::from_bytes("over.ivf", ivf_after_delimiter(&padding), None).unwrap();
    assert!(!s.frames[0].is_corrupted && !s.frames[1].is_corrupted);
    assert_eq!(s.frames[0].sub_units.len(), limit + 1);
    assert_eq!(s.frames[1].sub_units.len(), 4);
    // The omitted tail invalidates the assembly history. Both later TUs
    // reference that lost sequence, without establishing a corrupt record.
    assert_eq!(s.diagnostics.len(), 3);
    for (i, range) in [300..530, 532..551].into_iter().enumerate() {
        let issue = &s.diagnostics[i + 1];
        assert_eq!(issue.code, "AV2_ASSEMBLY_UNRESOLVED");
        assert_eq!(issue.severity, DiagnosticSeverity::Warning);
        assert_eq!(issue.frame_id, Some(FrameId(1)));
        assert_eq!(issue.packet_id, Some(PacketId(1)));
        assert!(issue.detail.contains(&format!(
            "{}..{} (av2.missing_sequence)",
            range.start + padding.len(),
            range.end + padding.len()
        )));
    }
    let issue = &s.diagnostics[0];
    assert_eq!(issue.code, "IVF_UNIT_LIMIT");
    assert_eq!(issue.severity, DiagnosticSeverity::Warning);
    assert_eq!(issue.frame_id, Some(FrameId(0)));
    assert_eq!(issue.packet_id, Some(PacketId(0)));
    let tail = &s.sub_units[limit];
    assert_eq!(tail.kind, units::UNINSPECTED_TAIL);
    assert_eq!(tail.byte_range, 68 + padding.len()..286 + padding.len());
    assert_eq!(tail.inspect_target, InspectTarget::RawBytes);
    assert_eq!(
        view(&s, EntityAnchor::SubUnit(tail.id)).raw_bytes.as_ref(),
        &IVF[68..286]
    );
    let packet = view(&s, EntityAnchor::Packet(PacketId(0)));
    assert!(packet.error_message.is_none(), "{:?}", packet.error_message);
    assert!(packet.tree.coverage().budget_exhausted);
    assert_eq!(packet.raw_bytes.len(), 12 + 242 + padding.len());

    // A real error in the indexed prefix survives alongside the limit.
    let mut damaged = ivf_after_delimiter(&padding).to_vec();
    damaged[45] = 4;
    let mixed = Inputs::from_bytes("mixed.ivf", damaged.into(), None).unwrap();
    assert!(mixed.frames[0].is_corrupted && !mixed.frames[1].is_corrupted);
    for code in ["IVF_UNIT_LIMIT", "CORRUPTED_FRAME"] {
        assert!(
            mixed
                .diagnostics
                .iter()
                .any(|d| d.code == code && d.frame_id == Some(FrameId(0)))
        );
    }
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
