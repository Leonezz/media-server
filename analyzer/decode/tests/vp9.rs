// Generated with FFmpeg testsrc2 at 66x50, 10 fps, libvpx-vp9 -threads 1
// -deadline good -cpu-used 2 -b:v 96k -g 4 -auto-alt-ref 0 -lag-in-frames 0.
// Seven 8-bit frames, four each at 10 and 12 bits (profile 2).
// vp9-refs.ivf uses the first four packets of a 40-frame 128x98@24 two-pass
// encode, -cpu-used 0 -b:v 72k -g 40 -auto-alt-ref 1 -lag-in-frames 25,
// then triggers for slots 2 (hidden ALTREF) and 1 (key). Reference planes:
// ffmpeg -i <file>.ivf -fps_mode passthrough -f rawvideo <file>.yuv
// in native yuv420p / yuv420p10le / yuv420p12le order.
use analyzer_core::{AnalysisSession, FrameId, presentation::PictureId};
use analyzer_decode::{DecodeState, DecodedVideoFrame, VideoDecoder, playback};
use analyzer_inputs::Inputs;
use analyzer_playback::{
    PlaneLayout,
    frame::YuvMatrix,
    reconstruction::{Component, ResidualSource},
    regions::EvidenceError,
};
use tokio_util::bytes::Bytes;

const VIDEO: &[u8] = include_bytes!("vp9.ivf");
const REFS: &[u8] = include_bytes!("vp9-refs.ivf");
const PLANES: &[u8] = include_bytes!("vp9-refs.yuv");

fn open(data: impl Into<Bytes>) -> AnalysisSession {
    Inputs::from_bytes("test.ivf", data.into(), None).unwrap()
}
fn ready(state: DecodeState) -> DecodedVideoFrame {
    let DecodeState::Ready(frame) = state else {
        panic!("Expected an exact display, got {state:?}")
    };
    frame
}
fn check(
    frame: &DecodedVideoFrame,
    index: usize,
    bytes: &[u8],
    width: u32,
    height: u32,
    depth: u8,
) {
    assert_eq!(
        (frame.width(), frame.height(), frame.source_bit_depth()),
        (width, height, depth)
    );
    let n = (width * height) as usize;
    let step = if depth == 8 { 1 } else { 2 };
    let mut expected = bytes[index * n * 3 / 2 * step..][..n * 3 / 2 * step]
        .chunks_exact(step)
        .map(|pair| {
            if step == 1 {
                u16::from(pair[0])
            } else {
                u16::from_le_bytes([pair[0], pair[1]])
            }
        });
    let mut last = [0; 3];
    for (c, size) in Component::ALL.into_iter().zip([n, n / 4, n / 4]) {
        let mut samples = frame.planes.samples(c);
        assert_eq!(samples.len(), size);
        last[c as usize] = samples.next_back().unwrap();
        assert!(
            samples
                .chain([last[c as usize]])
                .eq(expected.by_ref().take(size)),
            "frame {index}, depth {depth}, {c:?}"
        );
    }
    assert_eq!(frame.yuv_at(width - 1, height - 1), Some(last));
}
#[test]
fn webm_separate_alpha_remains_inspectable_but_cannot_be_rendered_as_opaque() {
    fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
        assert!(body.len() < 0x3fff);
        [id, &(0x4000 | body.len() as u16).to_be_bytes(), body].concat()
    }
    let key = &REFS[44..44 + u32::from_le_bytes(REFS[32..36].try_into().unwrap()) as usize];
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\x86\x85V_VP9".to_vec();
    entry.extend(element(
        &[0xe0],
        b"\xb0\x81\x80\xba\x81\x62\x53\xc0\x81\x01",
    ));
    let mut data = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67\xff".to_vec();
    data.extend(element(b"\x16\x54\xae\x6b", &element(&[0xae], &entry)));
    data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
    let mut block = element(&[0xa1], &[b"\x81\0\0\0".as_slice(), key].concat());
    let mut more = vec![0xee, 0x81, 1];
    more.extend(element(&[0xa5], key));
    block.extend(element(&[0x75, 0xa1], &element(&[0xa6], &more)));
    data.extend(element(&[0xa0], &block));
    let s = Inputs::from_bytes("alpha.webm", data.into(), None).unwrap();
    let f = &s.frames[0];
    let caps = s.track_capabilities(f.track_id).unwrap();
    assert!(caps.indexed && caps.syntax_inspectable && caps.demux_supported);
    assert_eq!(s.source.slice(f.payload_range.clone()).unwrap(), key);
    assert!(!caps.preview_compatible);
    let mut cursor = playback().video();
    assert!(!cursor.supports_thumbnail(&s, f.id));
    let DecodeState::Undecodable { missing_prereq, .. } = cursor.decode_frame(&s, f.id) else {
        panic!("a discarded alpha plane must never produce an opaque preview");
    };
    assert_eq!(missing_prereq.stage(), "select");
}

#[test]
fn profile_0_and_2_previews_and_thumbnails_follow_native_planes_after_seeks() {
    let mut cursor = playback().video();
    for (data, bytes, depth) in [
        (VIDEO, include_bytes!("vp9.yuv").as_slice(), 8),
        (
            include_bytes!("vp9-10.ivf").as_slice(),
            include_bytes!("vp9-10.yuv").as_slice(),
            10,
        ),
        (
            include_bytes!("vp9-12.ivf").as_slice(),
            include_bytes!("vp9-12.yuv").as_slice(),
            12,
        ),
    ] {
        let s = open(data);
        let count = s.frames.len();
        assert_eq!(count, if depth == 8 { 7 } else { 4 });
        for i in (0..count).chain([0, count - 1, 2, 1]) {
            let id = FrameId(i as u32);
            let f = ready(cursor.decode_frame(&s, id));
            assert_eq!(f.pts_ms, i as i64 * 100);
            check(&f, i, bytes, 66, 50, depth);
            assert!(f.blocks.is_some());
            assert!(cursor.supports_thumbnail(&s, id));
            let t = ready(cursor.decode_thumbnail(&s, id, || false));
            check(&t, i, bytes, 66, 50, depth);
            assert!(t.blocks.is_none());
        }
    }
}

// A libvpx lossless 16×16 red key and inter frame. The hidden picture
// uses the same transform bytes, with a §6.2 intra-only header that saves
// all four probability contexts and fills all eight slots. libvpx decodes
// all samples as [81, 90, 240] before display range conversion.
const FULL_KEY: &[u8] = &[
    0x82, 0x49, 0x83, 0x42, 0x30, 0, 0xf0, 0, 0xf6, 0, 0x38, 0x24, 0x1c, 0x18, 0, 0, 0, 0x20, 0, 0,
    0x10, 0xbf, 0xff, 0xff, 0xc8, 0xd7, 0x80, 0x31, 0xff, 0xff, 0xff, 0xec, 0xfc, 0x87, 0x0f, 0xff,
    0xff, 0xff, 0x6c, 0x8c, 0, 0,
];
const HIDDEN: &[u8] = &[
    0x84, 0xe9, 0x30, 0x68, 0x5f, 0xe0, 1, 0xe0, 1, 0xec, 0, 0x70, 0x48, 0x38, 0x30, 0, 0, 0, 0x40,
    0, 0, 0x10, 0xbf, 0xff, 0xff, 0xc8, 0xd7, 0x80, 0x31, 0xff, 0xff, 0xff, 0xec, 0xfc, 0x87, 0x0f,
    0xff, 0xff, 0xff, 0x6c, 0x8c, 0, 0,
];
const PREDICTED: &[u8] = &[
    0x86, 0, 0x40, 0x92, 0x9c, 0, 0x40, 0, 0, 2, 0, 0, 0x42, 0x40,
];

fn controlled(packets: &[&[u8]]) -> AnalysisSession {
    let mut bytes = VIDEO[..32].to_vec();
    bytes[12..16].copy_from_slice(&[16, 0, 16, 0]);
    bytes[24..28].copy_from_slice(&(packets.len() as u32).to_le_bytes());
    for (i, raw) in packets.iter().enumerate() {
        bytes.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&(i as u64 + 7).to_le_bytes());
        bytes.extend_from_slice(raw);
    }
    open(bytes)
}

#[test]
fn a_cold_intra_only_producer_stays_distinct_from_the_display_and_from_keyframes() {
    use analyzer_core::presentation::{ActionKind, Restart};
    let group = [HIDDEN, &[0x88, 0xc1, 43, 1, 0xc1]].concat();
    let mut c = playback().video();
    for (s, id) in [
        (controlled(&[HIDDEN, &[0x88]]), FrameId(1)),
        (controlled(&[&group]), FrameId(0)),
    ] {
        let graph = s.presentation();
        let producer = graph.actions_for_record(FrameId(0)).next().unwrap();
        let display = graph.displays_for_record(id).next().unwrap();
        assert_eq!(producer.display, None);
        assert_eq!(producer.kind, ActionKind::Reconstruct(PictureId(0)));
        assert_eq!(display.target, Ok(PictureId(0)));
        let trigger = graph.action(display.trigger).unwrap();
        assert_eq!(trigger.kind, ActionKind::ShowExisting { slot: 0 });
        assert_eq!(trigger.record, id);
        assert_eq!(s.nearest_keyframe_before(id), None);
        assert_eq!(s.nearest_restart_before(id), Some(FrameId(0)));
        let bytes = s.sub_unit(producer.units[0]).unwrap().byte_range.clone();
        assert_eq!(bytes, 44..87);
        assert_eq!(s.source.slice(bytes).unwrap(), HIDDEN);
        let view = ready(c.decode_frame(&s, id));
        assert_eq!(view.pts_ms, s.frames[id.0 as usize].pts_ms);
        assert_eq!(view.yuv_at(15, 15), Some([81, 90, 240]));
        assert_eq!(
            view.blocks.unwrap().region_at(0, 0).unwrap().unit,
            Some(producer.units[0])
        );
        assert_eq!(graph.restart(FrameId(0)), Restart::Candidate);
        assert!(c.supports_thumbnail(&s, id));
        assert_eq!(
            ready(c.decode_thumbnail(&s, id, || false)).yuv_at(0, 0),
            Some([81, 90, 240])
        );
        let target = s.sub_unit(trigger.units[0]).unwrap();
        let inspect = playback().unit_inspector(&s, target.id).unwrap();
        let report = inspect(&s, target, None, &mut || false).unwrap();
        assert_eq!(report.error_message, None);
        assert_eq!(&report.raw_bytes[..], &[0x88]);
    }
}

#[test]
fn cold_partial_refresh_only_exposes_initialized_slots_and_contexts() {
    let mut partial = HIDDEN.to_vec();
    partial[1] = 0xc9; // reset_frame_context=2 with index zero
    partial[4..6].copy_from_slice(&[0x40, 0x40]); // refresh only slot 1
    let s = controlled(&[&partial, &[0x89], &[0x88]]);
    let mut c = playback().video();
    assert_eq!(s.nearest_restart_before(FrameId(1)), Some(FrameId(0)));
    let f = ready(c.decode_frame(&s, FrameId(1)));
    assert_eq!(f.yuv_at(0, 0), Some([81, 90, 240]));
    assert!(matches!(
        c.decode_frame(&s, FrameId(2)),
        DecodeState::Undecodable { .. }
    ));
    assert!(!c.supports_thumbnail(&s, FrameId(2)));

    for (reset, index) in [(0, 0), (1, 0), (2, 1)] {
        let mut invalid = HIDDEN.to_vec();
        invalid[1] = 0x89 | reset << 5;
        invalid[9] |= index;
        let s = controlled(&[&invalid, &[0x88]]);
        assert_eq!(s.nearest_restart_before(FrameId(1)), None);
        assert!(!c.supports_thumbnail(&s, FrameId(1)));
        assert!(matches!(
            c.decode_frame(&s, FrameId(1)),
            DecodeState::Undecodable { .. }
        ));
        let unit = s.sub_unit(s.frames[0].sub_units[0]).unwrap();
        let inspect = playback().unit_inspector(&s, unit.id).unwrap();
        let report = inspect(&s, unit, None, &mut || false).unwrap();
        assert_eq!(
            report.error_message.as_deref(),
            Some("Uninitialized VP9 probability context")
        );
        let field = report
            .tree
            .find_by_path("uncompressed_header.frame_context_idx")
            .unwrap();
        assert_eq!(field.status, wire_codec::NodeStatus::Invalid);
    }
}

#[test]
fn an_independent_intra_after_damage_can_restart_without_becoming_a_keyframe() {
    let damaged = &[0xff];
    let s = controlled(&[FULL_KEY, damaged, HIDDEN, &[0x8f]]);
    let id = FrameId(3);
    assert!(s.frames[1].is_corrupted);
    assert_eq!(s.nearest_keyframe_before(id), Some(FrameId(0)));
    assert_eq!(s.nearest_restart_before(id), Some(FrameId(2)));
    let mut c = playback().video();
    let f = ready(c.decode_frame(&s, id));
    assert_eq!(f.yuv_at(0, 0), Some([81, 90, 240]));
    assert_eq!(
        f.blocks.unwrap().region_at(0, 0).unwrap().unit,
        Some(s.frames[2].sub_units[0])
    );
    assert_eq!(
        ready(c.decode_frame(&s, FrameId(0))).yuv_at(15, 15),
        Some([81, 90, 240])
    );
    assert_eq!(ready(c.decode_frame(&s, id)).pts_ms, s.frames[3].pts_ms);
}

#[test]
fn invalid_reference_profile_and_scale_keep_the_vp9_diagnostic() {
    let oversized = [0x86, 0x00, 0x40, 0x90, 0x00, 0xff, 0x80, 0xff, 0x80];
    for packet in [&[0x98][..], &oversized] {
        let session = controlled(&[FULL_KEY, packet]);
        let id = FrameId(1);
        let DecodeState::Undecodable { missing_prereq, .. } =
            playback().video().decode_frame(&session, id)
        else {
            panic!("reference must not be used");
        };
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
            "vp9.reference"
        );
        assert!(!missing_prereq.to_string().contains("cannot be shown again"));
        assert!(analyzer_inputs::indexed_video_color(&session, id).is_none());
    }
}

#[test]
fn reference_compatibility_excludes_range_and_redisplay_uses_each_picture_metadata() {
    use analyzer_playback::frame::YuvMatrix::{Bt601, Bt601Full};
    // Slot 1 now belongs to the profile-0 intra-only picture. The inter
    // frame selects [0, 1, 2] and updates slot 0. Its actual predictor is 0.
    let mut partial = HIDDEN.to_vec();
    partial[4..6].copy_from_slice(&[0x40, 0x40]);
    let s = controlled(&[FULL_KEY, &partial, PREDICTED, &[0x89], &[0x8a]]);
    assert_eq!(s.nearest_restart_before(FrameId(4)), Some(FrameId(0)));
    let mut c = playback().video();
    for (id, color) in [
        (2, Bt601),
        (4, Bt601Full),
        (3, Bt601),
        (0, Bt601Full),
        (2, Bt601),
    ] {
        let frame = ready(c.decode_frame(&s, FrameId(id)));
        assert_eq!(frame.matrix(), color);
        assert_eq!(
            analyzer_inputs::indexed_video_color(&s, FrameId(id)),
            Some(frame.color.coded())
        );
        assert_eq!(frame.yuv_at(0, 0), Some([81, 90, 240]));
        assert_eq!(frame.pts_ms, s.frames[id as usize].pts_ms);
    }
    let inter = s.frames[2].sub_units[0];
    let report = playback().unit_inspector(&s, inter).unwrap()(
        &s,
        s.sub_unit(inter).unwrap(),
        None,
        &mut || false,
    )
    .unwrap();
    assert_eq!(report.error_message, None);
    assert!(report.tree.find_by_path("tile[0]").is_some());

    let mut other = FULL_KEY.to_vec();
    other[4] = 0x50; // BT.709 does not match the intra-only BT.601.
    let bad = controlled(&[&other, &partial, PREDICTED]);
    let DecodeState::Undecodable { missing_prereq, .. } = c.decode_frame(&bad, FrameId(2)) else {
        panic!("incompatible reference color space");
    };
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
        "vp9.reference"
    );
}

#[test]
fn superframe_hidden_update_and_display_triggers_preserve_offsets_and_timing() {
    let s = open(REFS);
    let mut cursor = playback().video();
    assert_eq!(s.frames.len(), 6);
    let graph = s.presentation();
    let actions: Vec<_> = graph.actions_for_record(FrameId(1)).collect();
    assert_eq!(actions.len(), 2);
    assert_eq!(actions[0].display, None);
    assert!(actions[1].display.is_some());
    for i in [0, 1, 2, 3, 4, 5, 1, 4, 2, 0] {
        let id = FrameId(i);
        let f = ready(cursor.decode_frame(&s, id));
        check(&f, i as usize, PLANES, 128, 98, 8);
        assert_eq!(f.pts_ms, s.frame(id).unwrap().pts_ms);
        let expected = match i {
            4 => actions[0].units[0],
            5 => s.frames[0].sub_units[0],
            1 => actions[1].units[0],
            _ => s.frames[i as usize].sub_units[0],
        };
        assert_eq!(
            f.blocks.unwrap().region_at(0, 0).unwrap().unit,
            Some(expected)
        );
        assert!(cursor.supports_thumbnail(&s, id));
        check(
            &ready(cursor.decode_thumbnail(&s, id, || false)),
            i as usize,
            PLANES,
            128,
            98,
            8,
        );
    }
    let id = FrameId(1);
    for bad in [
        actions[0].id,
        graph.actions_for_record(FrameId(0)).next().unwrap().id,
    ] {
        assert!(matches!(
            cursor.decode_selection(&s, id, Some(bad), || false),
            DecodeState::Undecodable { .. }
        ));
    }
    let display = ready(cursor.decode_selection(&s, id, Some(actions[1].id), || false));
    check(&display, 1, PLANES, 128, 98, 8);
    let uses = cursor.scan_pictures(&s, id, || false).unwrap().unwrap();
    assert_eq!(uses.len(), 2);
    assert_eq!(uses[0].picture, PictureId(1));
    assert_eq!(uses[0].references, [PictureId(0)]);
    assert_eq!(uses[1].picture, PictureId(2));
    assert_eq!(uses[1].references, [PictureId(0), PictureId(1)]);
    assert!(
        cursor
            .scan_pictures(&s, FrameId(4), || false)
            .unwrap()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn both_superframe_members_expand_in_their_original_ivf_coordinates() {
    use analyzer_core::{EntityAnchor, PacketId};
    use analyzer_inputs::inspect_lineage_node;
    use wire_codec::{BitCoding, BitHit, BitPos, InspectFocus, SyntaxValue};

    let session = open(REFS);
    let lineage = session.resolve_lineage(EntityAnchor::Packet(PacketId(1)));
    let mut view = inspect_lineage_node(&session, lineage.active_node().unwrap()).unwrap();
    let original = view.raw_bytes.clone();
    let index = view.tree.find_by_path("superframe_index").unwrap().span;
    let units = &session.frames[1].sub_units;
    assert_eq!(units.len(), 3);
    assert!(playback().unit_inspector(&session, units[2]).is_none());
    for (member, start, level) in [(0, 12, 4), (1, 1649, 12)] {
        let root = format!("frames[{member}].vp9_frame");
        let path = format!("{root}.coded_frame");
        let branch = view.tree.find_by_path(&path).unwrap();
        let region = view.unit_region(&session, branch.id).unwrap();
        assert_eq!(region.unit, units[member]);
        assert_eq!(region.start, start);
        let inspect = playback().unit_inspector(&session, region.unit).unwrap();
        let unit = session.sub_unit(region.unit).unwrap();
        assert!(inspect(&session, unit, None, &mut || true).is_err());
        let byte = unit.byte_range.len() - 16;
        let page = inspect(&session, unit, Some(InspectFocus::Byte(byte)), &mut || {
            false
        })
        .unwrap();
        assert!(page.error_message.is_none(), "{:?}", page.error_message);
        assert_eq!(
            &page.raw_bytes[..],
            session.source.slice(unit.byte_range.clone()).unwrap()
        );
        view = view.with_unit_page(&session, region, page).unwrap();
        assert!(view.unit_loaded(region.unit));
        assert_eq!(view.raw_bytes, original);
        assert_eq!(
            view.tree.find_by_path("superframe_index").unwrap().span,
            index
        );
        let show = view
            .tree
            .find_by_path(&format!("{root}.header_bits.show_frame"))
            .unwrap();
        assert_eq!(show.value, SyntaxValue::Bool(member == 1));
        let filter = view
            .tree
            .find_by_path(&format!(
                "{path}.uncompressed_header.loop_filter_params.loop_filter_level"
            ))
            .unwrap();
        assert_eq!(filter.value, SyntaxValue::UInt(level));
        let pos = BitPos::new(start + byte as u32, 5);
        let BitHit::Node(id) = view.tree.node_at_bit(pos) else {
            panic!("unmapped arithmetic position {pos:?}")
        };
        let n = view.tree.get(id).unwrap();
        assert_eq!(n.coding, BitCoding::Arithmetic);
        assert!(n.span.contains_bit(pos));
        let name = view.tree.node_path(id);
        assert!(
            name.contains(&format!("{path}.tile[0].symbols.superblock[")),
            "{name}"
        );
    }
    for &unit in &units[..2] {
        assert!(view.unit_loaded(unit));
        assert_eq!(view.unit_error(unit), None);
    }
    assert!(view.tree.has_omitted_ranges());
}

#[test]
fn damaged_tile_retains_the_header_but_cannot_seed_another_inspection() {
    use wire_codec::{NodeStatus, SyntaxValue};
    let mut bytes = VIDEO.to_vec();
    let start = open(VIDEO).frames[1].payload_range.start;
    // The second picture has a ten-byte header and four bytes of compressed header.
    bytes[start + 14] |= 0x80;
    let s = open(bytes);
    let inspect = |index: usize| {
        let id = s.frames[index].sub_units[0];
        playback().unit_inspector(&s, id).unwrap()(&s, s.sub_unit(id).unwrap(), None, &mut || false)
    };
    let bad = inspect(1).unwrap();
    assert!(bad.error_message.is_some());
    let size = bad
        .tree
        .find_by_path("uncompressed_header.header_size_in_bytes")
        .unwrap();
    assert_eq!(size.value, SyntaxValue::UInt(4));
    let marker = bad.tree.find_by_path("tile[0].symbols.marker").unwrap();
    assert_eq!(marker.status, NodeStatus::Invalid);
    assert_eq!(marker.span.byte_range(), 14..15);
    assert_eq!(bad.tree.diagnostics[0].span, marker.span);
    let Err(error) = inspect(2) else {
        panic!("a malformed prerequisite must stop contextual inspection")
    };
    assert_eq!(error.frame_id(), FrameId(1));
    assert_eq!(error.stage(), "picture.decode");
    assert!(matches!(
        yams_diagnostics::find_source::<codec_vp9::decode::DecodeError>(&error),
        Some(codec_vp9::decode::DecodeError::Marker)
    ));
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&error).code(),
        "vp9.decoder"
    );
    assert!(inspect(4).unwrap().error_message.is_none());
}

#[test]
fn two_displays_in_a_record_can_be_selected_independently() {
    let original = open(REFS);
    let mut bytes = REFS[..original.frames[4].payload_range.start - 12].to_vec();
    let group = [0x8a, 0x89, 0xc1, 1, 1, 0xc1];
    bytes.extend_from_slice(&6u32.to_le_bytes());
    bytes.extend_from_slice(&4u64.to_le_bytes());
    bytes.extend_from_slice(&group);
    bytes.extend_from_slice(&REFS[original.frames[5].payload_range.start - 12..]);
    let s = open(bytes);
    let id = FrameId(4);
    let actions: Vec<_> = s.presentation().actions_for_record(id).collect();
    assert_eq!(actions.len(), 2);
    let mut c = playback().video();
    for (selected, idx) in [
        (Some(actions[0].id), 4),
        (Some(actions[1].id), 5),
        (None, 5),
        (Some(actions[0].id), 4),
    ] {
        let f = ready(c.decode_selection(&s, id, selected, || false));
        check(&f, idx, PLANES, 128, 98, 8);
        assert_eq!(f.pts_ms, s.frames[4].pts_ms);
        let map = f.blocks.as_ref().unwrap().regions().unwrap();
        let point = (80, 64);
        let sample =
            map.sample_replay().unwrap()(&s, id, &f, point, Component::Y, &mut || false).unwrap();
        assert_eq!(sample, map.sample(point, Component::Y).unwrap());
    }
    check(
        &ready(c.decode_frame(&s, FrameId(5))),
        5,
        PLANES,
        128,
        98,
        8,
    );
}

#[test]
fn cancellation_and_damage_discard_advanced_state_and_recover_at_a_key() {
    let s = open(VIDEO);
    let mut c = playback().video();
    let mut polls = 0;
    assert!(matches!(
        c.decode_cancellable(&s, FrameId(3), || {
            polls += 1;
            polls >= 9
        }),
        DecodeState::Undecodable { .. }
    ));
    check(
        &ready(c.decode_frame(&s, FrameId(3))),
        3,
        include_bytes!("vp9.yuv"),
        66,
        50,
        8,
    );
    let mut bytes = VIDEO.to_vec();
    bytes[s.frames[1].payload_range.clone()].fill(0);
    let damaged = open(bytes);
    for id in [1, 2, 3] {
        assert!(matches!(
            c.decode_frame(&damaged, FrameId(id)),
            DecodeState::Undecodable { .. }
        ));
    }
    check(
        &ready(c.decode_frame(&damaged, FrameId(5))),
        5,
        include_bytes!("vp9.yuv"),
        66,
        50,
        8,
    );
}

fn native_planes(data: &'static [u8], bytes: &[u8], depth: u8, indices: &[u32]) {
    let s = open(data);
    let mut c = playback().video();
    let mut counts = [0usize; 7];
    for &i in indices {
        let frame = ready(c.decode_frame(&s, FrameId(i)));
        let map = frame.blocks.as_ref().unwrap();
        let probe = map.regions().unwrap();
        assert!(probe.layout((frame.width(), 0)).is_none());
        let n = (frame.width() * frame.height()) as usize;
        let stride = if depth == 8 { 1 } else { 2 };
        let raw = &bytes[i as usize * n * 3 / 2 * stride..];
        for component in Component::ALL {
            let (w, h) = if component == Component::Y {
                (frame.width(), frame.height())
            } else {
                (frame.width() / 2, frame.height() / 2)
            };
            let offset = match component {
                Component::Y => 0,
                Component::Cb => n,
                Component::Cr => n + n / 4,
            };
            for y in 0..h {
                for x in 0..w {
                    let point = if component == Component::Y {
                        (x, y)
                    } else {
                        (x * 2, y * 2)
                    };
                    let trace = probe.sample(point, component).unwrap_or_else(|e| {
                        panic!(
                            "depth {depth} frame {i} {component:?} {point:?}: {e:?} {:?}",
                            probe.details(point)
                        )
                    });
                    let b = &trace.block;
                    let at = trace.selected;
                    assert_eq!(b.rect.x + at as u32 % b.rect.width, x);
                    assert_eq!(b.rect.y + at as u32 / b.rect.width, y);
                    let before = b.pre_filter[at];
                    assert_eq!(
                        (i32::from(b.predictor[at]) + b.residual[at]).clamp(0, (1 << depth) - 1),
                        i32::from(before)
                    );
                    let final_value = trace.stages.last().map_or(before, |stage| stage.values[at]);
                    let j = stride * (offset + (y * w + x) as usize);
                    let expected = if depth == 8 {
                        u16::from(raw[j])
                    } else {
                        u16::from_le_bytes([raw[j], raw[j + 1]])
                    };
                    assert_eq!(final_value, expected, "{i} {component:?} ({x},{y})");
                    counts[0] += usize::from(matches!(b.source, ResidualSource::Coded(_)));
                    counts[1] += usize::from(b.residual[at] < 0);
                    counts[2] += usize::from(final_value != before);
                    counts[3] += usize::from(trace.inputs.len() == 2);
                    counts[4] += usize::from(
                        trace
                            .inputs
                            .iter()
                            .any(|input| input.reads.iter().any(|r| r.extended_from.is_some())),
                    );
                    counts[5] += usize::from(
                        trace
                            .inputs
                            .iter()
                            .any(|input| input.picture.is_some() && input.reads.len() > 1),
                    );
                    counts[6] +=
                        usize::from(trace.inputs.iter().any(|input| !input.defaults.is_empty()));
                }
            }
        }
    }
    assert!(counts[..3].iter().all(|&x| x > 0));
    assert!(counts[4] > 0 && counts[6] > 0);
    if data == REFS {
        assert!(counts[3] > 0 && counts[5] > 0);
    }
}
#[test]
fn native_samples_include_clipping_rounding_and_filtering() {
    native_planes(VIDEO, include_bytes!("vp9.yuv"), 8, &[0, 1, 2, 3, 4, 5, 6]);
    native_planes(
        include_bytes!("vp9-10.ivf"),
        include_bytes!("vp9-10.yuv"),
        10,
        &[0, 1, 2, 3],
    );
    native_planes(
        include_bytes!("vp9-12.ivf"),
        include_bytes!("vp9-12.yuv"),
        12,
        &[0, 1, 2, 3],
    );
    native_planes(REFS, PLANES, 8, &[0, 1, 2, 3, 4, 5]);
    native_planes(
        include_bytes!("vp9-segments.ivf"),
        include_bytes!("vp9-segments.yuv"),
        8,
        &[0, 1, 2],
    );
}

#[test]
fn known_intra_and_compound_points_retain_each_source_before_rounding() {
    use analyzer_playback::reconstruction::TransformKind;
    let mut c = playback().video();
    let key = ready(c.decode_frame(&open(VIDEO), FrameId(0)));
    let map = key.blocks.as_ref().unwrap().regions().unwrap();
    let a = map.sample((32, 12), Component::Y).unwrap();
    assert_eq!(map.details((32, 12)).unwrap().mode, "D135_PRED");
    assert_eq!(
        (
            a.block.predictor[0],
            a.block.residual[0],
            a.block.pre_filter[0]
        ),
        (125, -57, 68)
    );
    assert_eq!(
        a.inputs[0].reads.iter().map(|r| r.at).collect::<Vec<_>>(),
        [(31, 12), (31, 11), (32, 11)]
    );
    let ResidualSource::Coded(tx) = a.block.source else {
        panic!("expected coefficients")
    };
    assert_eq!(tx.kind, TransformKind::Named("ADST_ADST"));
    assert_eq!((tx.levels[0], tx.dequantized.unwrap()[0]), (-11, -385));

    let s = open(REFS);
    let f = ready(c.decode_frame(&s, FrameId(1)));
    let map = f.blocks.as_ref().unwrap().regions().unwrap();
    let point = (80, 64);
    let layout = map.layout(point).unwrap();
    assert_eq!(
        (
            layout.prediction.width,
            layout.prediction.height,
            layout.transform.width
        ),
        (8, 8, 4)
    );
    let info = map.details(point).unwrap();
    assert_eq!(info.picture, PictureId(2));
    assert_eq!(info.mode, "NEARESTMV");
    assert_eq!(info.slots.len(), 8);
    assert_eq!(info.slots[0].before, Some(PictureId(0)));
    assert_eq!(info.slots[0].after, Some(PictureId(2)));
    assert!(info.slots[1].motion.is_none());
    assert_eq!(info.slots[2].before, Some(PictureId(1)));
    assert_eq!(info.slots[2].after, Some(PictureId(1)));
    let mut vectors = vec![];
    map.visit_motion(point, &mut |m| vectors.push((m.delta, m.denominator.get())));
    assert_eq!(vectors, [([0, -16], 8), ([0, 16], 8)]);
    let trace = map.sample(point, Component::Y).unwrap();
    assert_eq!(trace.inputs.len(), 2);
    for (src, pic, y, v) in [
        (&trace.inputs[0], 0, 62, 122),
        (&trace.inputs[1], 1, 66, 106),
    ] {
        assert_eq!(src.picture, Some(PictureId(pic)));
        assert_eq!(src.prediction, Some(v));
        assert_eq!(src.reads.len(), 1);
        assert_eq!((src.reads[0].at, src.reads[0].value), ((80, y), v));
        assert_eq!(src.source_patch.as_ref().unwrap()[0], v);
    }
    assert_eq!(
        (
            trace.block.predictor[0],
            trace.block.residual[0],
            trace.block.pre_filter[0]
        ),
        (114, -26, 88)
    );
    assert_eq!(trace.stages.last().unwrap().values[0], 88);
    let cb = map.sample(point, Component::Cb).unwrap();
    assert_eq!(
        (
            cb.inputs[0].prediction,
            cb.inputs[1].prediction,
            cb.block.predictor[0]
        ),
        (Some(183), Some(180), 182)
    );

    let fractional = ready(c.decode_frame(&s, FrameId(2)));
    let sample = fractional
        .blocks
        .unwrap()
        .regions()
        .unwrap()
        .sample(point, Component::Cb)
        .unwrap();
    assert_eq!(
        (
            sample.inputs.len(),
            sample.inputs[0].reads.len(),
            sample.block.predictor[0]
        ),
        (1, 64, 184)
    );
    let repeat = ready(c.decode_frame(&s, FrameId(4)));
    let info = repeat
        .blocks
        .unwrap()
        .regions()
        .unwrap()
        .details(point)
        .unwrap();
    assert_eq!(info.picture, PictureId(1));
    assert_eq!(
        info.fields[0],
        ("show_existing_frame", "slot 2 → P1".into())
    );
    assert_eq!(info.slots[2].before, Some(PictureId(0)));
    assert_eq!(info.slots[2].after, Some(PictureId(1)));
}

#[test]
fn segmentation_changes_the_quantizer_per_block() {
    // As vp9.ivf, using -aq-mode 1 -b:v 36k.
    let s = open(include_bytes!("vp9-segments.ivf").as_slice());
    let f = ready(playback().video().decode_frame(&s, FrameId(0)));
    let probe = f.blocks.as_ref().unwrap().regions().unwrap();
    let mut pairs = std::collections::BTreeSet::new();
    for y in (0..f.height()).step_by(4) {
        for x in (0..f.width()).step_by(4) {
            let d = probe.details((x, y)).unwrap();
            let field = |key| {
                d.fields
                    .iter()
                    .find(|(k, _)| *k == key)
                    .unwrap()
                    .1
                    .parse::<u8>()
                    .unwrap()
            };
            pairs.insert((field("segment_id"), field("Q index")));
        }
    }
    assert!(pairs.into_iter().eq([(0, 9), (3, 33), (4, 47)]));
}

#[test]
fn profile_one_keeps_its_samples_and_syntax_while_empty_slots_stay_unavailable() {
    use analyzer_core::EntityAnchor;
    use analyzer_inputs::inspect_lineage_node;
    let mut c = playback().video();
    // Single 34x26 testsrc2 frame, libvpx-vp9 profile 1, yuv444p.
    let s = open(include_bytes!("vp9-p1.ivf").as_slice());
    let id = FrameId(0);
    assert!(c.supports_thumbnail(&s, id));
    let frame = ready(c.decode_frame(&s, id));
    assert_eq!(frame.layout(), PlaneLayout::Yuv444);
    assert_eq!(
        (
            frame.planes.samples(Component::Cb).len(),
            frame.planes.samples(Component::Cr).len()
        ),
        (34 * 26, 34 * 26)
    );
    assert_eq!(frame.yuv_at(33, 25), Some([54, 137, 100]));
    let thumbnail = ready(c.decode_thumbnail(&s, id, || false));
    assert_eq!(thumbnail.yuv_at(28, 9), Some([145, 63, 193]));
    let unit = s.frames[0].sub_units[0];
    let lineage = s.resolve_lineage(EntityAnchor::SubUnit(unit));
    let v = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
    assert!(v.error_message.is_none());
    assert!(!v.tree.nodes.is_empty());
    assert_eq!(
        s.source
            .slice(s.sub_unit(unit).unwrap().byte_range.clone())
            .unwrap(),
        &include_bytes!("vp9-p1.ivf")[44..]
    );
    let mut bytes = REFS[..32].to_vec();
    bytes[24..28].copy_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&1u32.to_le_bytes());
    bytes.extend_from_slice(&0u64.to_le_bytes());
    bytes.push(0x8a);
    let s = open(bytes);
    let DecodeState::Undecodable { missing_prereq, .. } = c.decode_frame(&s, id) else {
        panic!("empty slot")
    };
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
        "video.missing_dependency"
    );
    assert!(!c.supports_thumbnail(&s, id));
}

// Same three-frame 35×29 libvpx streams as the codec's per-plane
// regressions. Values below are the bottom-right native samples from
// libvpx, before the preview's 8-bit conversion.
#[test]
fn asymmetric_chroma_and_gbr_use_native_probe_coordinates_after_a_seek() {
    for (data, layout, depth, matrix, expected) in [
        (
            include_bytes!("../../../codec/vp9/tests/data/422-8.ivf").as_slice(),
            PlaneLayout::Yuv422,
            8,
            YuvMatrix::Bt709,
            [[99, 84, 187], [99, 121, 173], [155, 87, 59]],
        ),
        (
            include_bytes!("../../../codec/vp9/tests/data/440-10.ivf").as_slice(),
            PlaneLayout::Yuv440,
            10,
            YuvMatrix::Bt709,
            [[340, 613, 784], [533, 423, 195], [569, 644, 197]],
        ),
        (
            include_bytes!("../../../codec/vp9/tests/data/444-12.ivf").as_slice(),
            PlaneLayout::Yuv444,
            12,
            YuvMatrix::Bt709,
            [[1802, 2251, 1053], [1946, 3093, 996], [1826, 2870, 1755]],
        ),
        (
            include_bytes!("../../../codec/vp9/tests/data/gbr-12.ivf").as_slice(),
            PlaneLayout::Yuv444,
            12,
            YuvMatrix::Identity,
            [[1625, 2386, 1036], [1741, 3280, 751], [1895, 2867, 1731]],
        ),
    ] {
        let s = open(data);
        let mut cursor = playback().video();
        for i in [2, 0, 1] {
            let id = FrameId(i);
            assert!(cursor.supports_thumbnail(&s, id));
            let f = ready(cursor.decode_frame(&s, id));
            assert_eq!(
                (f.layout(), f.source_bit_depth(), f.matrix()),
                (layout, depth, matrix)
            );
            assert_eq!((f.width(), f.height()), (35, 29));
            let map = f.blocks.as_ref().unwrap().regions().unwrap();
            assert_eq!(map.plane_layout(), layout);
            let expected = expected[i as usize];

            assert_eq!(f.yuv_at(34, 28), Some(expected));
            if matrix == YuvMatrix::Identity {
                let pixel = f.probe_pixel(34, 28).unwrap();
                let preview = expected
                    .map(|v| (f64::from(v) * 255. / f64::from((1 << depth) - 1)).round() as u8);
                assert_eq!(
                    [pixel.r, pixel.g, pixel.b],
                    [preview[2], preview[0], preview[1]]
                );
            }
            for component in Component::ALL {
                let (w, h) = layout.dimensions(component, (35, 29)).unwrap();
                let plane = f.planes.samples(component);
                assert_eq!(plane.len(), (w * h) as usize);
                for point in [(0, 0), (7, 11), (20, 15), (33, 27), (34, 28)] {
                    let trace = map.sample(point, component).unwrap();
                    let rect = trace.block.rect;
                    let at = trace.selected;
                    let native = (
                        rect.x + at as u32 % rect.width,
                        rect.y + at as u32 / rect.width,
                    );
                    assert_eq!(Some(native), layout.point(component, point));
                    let value = trace
                        .stages
                        .last()
                        .map_or(trace.block.pre_filter[at], |stage| stage.values[at]);
                    if point == (34, 28) {
                        assert_eq!(value, expected[component as usize]);
                    }
                    assert_eq!(Some(value), f.component_at(component, point.0, point.1));
                    assert!(!trace.inputs.is_empty());
                }
            }
            let thumb = ready(cursor.decode_thumbnail(&s, id, || false));
            assert_eq!(thumb.layout(), layout);
            assert_eq!(thumb.yuv_at(34, 28), Some(expected));
            let u = s.sub_unit(s.frames[i as usize].sub_units[0]).unwrap();
            let view =
                playback().unit_inspector(&s, u.id).unwrap()(&s, u, None, &mut || false).unwrap();
            assert!(view.error_message.is_none());
            assert!(view.tree.find_by_path("tile[0].symbols.marker").is_some());
            assert_eq!(&view.raw_bytes[..], &data[u.byte_range.clone()]);
        }
    }
}

#[test]
fn invalid_sampling_marks_the_original_field_without_losing_source_bytes() {
    let mut bad = include_bytes!("vp9-p1.ivf").to_vec();
    bad[48] |= 0x0c; // profile 1 with both subsampling flags set
    let s = open(bad.clone());
    let u = s.sub_unit(s.frames[0].sub_units[0]).unwrap();
    let inspect = playback().unit_inspector(&s, u.id).unwrap();
    let view = inspect(&s, u, None, &mut || false).unwrap();
    assert_eq!(
        view.error_message.as_deref(),
        Some("Unsupported VP9 profile or color configuration")
    );
    assert_eq!(&view.raw_bytes[..], &bad[44..]);
    let node = view
        .tree
        .find_by_path("uncompressed_header.color_config.subsampling_y")
        .unwrap();
    assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
    assert_eq!(node.span.byte_range(), 4..5);
    let mut cursor = playback().video();
    assert!(!cursor.supports_thumbnail(&s, FrameId(0)));
    assert!(matches!(
        cursor.decode_frame(&s, FrameId(0)),
        DecodeState::Undecodable { .. }
    ));
}

#[test]
fn native_capture_budget_is_distinct_from_a_scan_and_from_a_decode_limit() {
    let id = FrameId(0);
    let mut cursor = playback().video();
    let s = open(include_bytes!("vp9-p1.ivf").as_slice());
    let scan = ready(cursor.decode_for_scan(&s, id, || false).0);
    let map = scan.blocks.as_ref().unwrap().regions().unwrap();
    assert_eq!(map.origin((0, 0).into()).unwrap().bits, 171..2826);
    assert!(matches!(
        map.sample((0, 0), Component::Cb),
        Err(EvidenceError::NotCaptured)
    ));

    // libvpx-vp9 3072×1537 yuv444p, constant Y=127, U=V=128.
    // All three padded planes fit decoding but exceed sample recording.
    let large = open(include_bytes!("vp9-budget.ivf").as_slice());
    let f = ready(cursor.decode_frame(&large, id));
    assert_eq!(f.yuv_at(3071, 1536), Some([127, 128, 128]));
    let map = f.blocks.as_ref().unwrap().regions().unwrap();
    assert!(map.details((3071, 1536)).is_some());
    assert_eq!(map.origin((0, 0).into()).unwrap().bits, 249..254);
    assert!(matches!(
        map.sample((3071, 1536), Component::Cb),
        Err(EvidenceError::Budget)
    ));

    let at = (3071, 1536);
    let replay = map
        .sample_replay()
        .expect("point replay after exceeding the full-frame budget");
    let sample = replay(&large, id, &f, at, Component::Cb, &mut || false).unwrap();
    assert_eq!(sample.block.pre_filter[sample.selected], 128);
    assert!(sample.input_error.is_none());
    assert_eq!(map.sample(at, Component::Cb), Err(EvidenceError::Budget));

    let mut huge = include_bytes!("vp9-budget.ivf").to_vec();
    // Profile 1 starts frame_width_minus_1 at bit 39. Both dimensions
    // are 65536, well beyond the decoded surface budget.
    huge[48] |= 1;
    huge[49..52].fill(255);
    huge[52] |= 0xfe;
    let huge = open(huge);
    let DecodeState::Undecodable { missing_prereq, .. } = cursor.decode_frame(&huge, id) else {
        panic!("oversized VP9 surface")
    };
    assert_eq!(
        yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
        "vp9.size"
    );
}

#[test]
fn mp4_accepts_profile_one_but_rejects_a_disagreeing_chroma_declaration() {
    // ffmpeg -i 422-8.ivf -c:v copy -tag:v vp09 vp9-422.mp4
    let mut data = include_bytes!("vp9-422.mp4").to_vec();
    let open_mp4 = |data: Vec<u8>| Inputs::from_bytes("video.mp4", data.into(), None).unwrap();
    let s = open_mp4(data.clone());
    assert!(playback().can_preview(&s, s.tracks[0].id));
    let id = s.frames.last().unwrap().id;
    let mut cursor = playback().video();
    assert!(cursor.supports_thumbnail(&s, id));
    let f = ready(cursor.decode_frame(&s, id));
    assert_eq!(f.layout(), PlaneLayout::Yuv422);
    assert_eq!(f.yuv_at(34, 28), Some([155, 87, 59]));

    let v = data.windows(4).position(|w| w == b"vpcC").unwrap();
    assert_eq!(data[v + 10], 0x84);
    data[v + 10] = 0x86; // still a valid profile 1 entry, now declaring 4:4:4
    let invalid = open_mp4(data);
    assert!(!cursor.supports_thumbnail(&invalid, id));
    let DecodeState::Undecodable { missing_prereq, .. } = cursor.decode_frame(&invalid, id) else {
        panic!("disagreeing VP9 sampling")
    };
    assert!(missing_prereq.to_string().contains("vpcC"));
}

#[test]
fn high_depth_redisplay_uses_the_hidden_superframe_members_probes() {
    // First three packets of a two-pass libvpx-vp9 130×97 10-bit
    // 4:4:0 stream (-auto-alt-ref 1 -lag-in-frames 15), followed by
    // profile 3 show_existing_frame(2). libvpx and FFmpeg's native VP9
    // decoder agree on all three planes of the four displayed frames.
    let data = include_bytes!("vp9-440-refs.ivf");
    let s = open(data.as_slice());
    let graph = s.presentation();
    let producer = graph.actions_for_record(FrameId(1)).next().unwrap();
    assert!(producer.display.is_none());
    let trigger = graph.displays_for_record(FrameId(3)).next().unwrap();
    assert_eq!(trigger.target, Ok(PictureId(1)));
    let mut c = playback().video();
    for index in [3, 1, 2, 3] {
        let id = FrameId(index);
        let frame = ready(c.decode_frame(&s, id));
        assert_eq!(frame.layout(), PlaneLayout::Yuv440);
        assert_eq!(frame.source_bit_depth(), 10);
        assert_eq!(frame.pts_ms, 100 * i64::from(index));
        let values = [
            [600, 625, 654],
            [544, 515, 548],
            [438, 710, 731],
            [474, 757, 801],
        ][index as usize];
        assert_eq!(frame.yuv_at(129, 96), Some(values));
        let map = frame.blocks.as_ref().unwrap();
        if index == 3 {
            assert_eq!(map.region_at(0, 0).unwrap().unit, Some(producer.units[0]));
        }
        let probe = map.regions().unwrap();
        for component in Component::ALL {
            let trace = probe.sample((129, 96), component).unwrap();
            let final_value = trace
                .stages
                .last()
                .map_or(trace.block.pre_filter[trace.selected], |s| {
                    s.values[trace.selected]
                });
            assert_eq!(final_value, values[component as usize]);
        }
    }
    let uses = c.scan_pictures(&s, FrameId(2), || false).unwrap().unwrap();
    assert_eq!(uses.len(), 1);
    assert!(uses[0].references.contains(&PictureId(1)));
    let hidden = s.sub_unit(producer.units[0]).unwrap();
    let display = s
        .sub_unit(graph.action(trigger.trigger).unwrap().units[0])
        .unwrap();
    for u in [hidden, display] {
        let inspect = playback().unit_inspector(&s, u.id).unwrap();
        let report = inspect(&s, u, None, &mut || false).unwrap();
        assert_eq!(report.error_message, None);
        assert_eq!(&report.raw_bytes[..], &data[u.byte_range.clone()]);
    }
}

#[test]
fn locked_points_resolve_to_the_producers_exact_wire_block_even_on_redisplay() {
    use wire_codec::{BitHit, BitPos, InspectFocus};
    let foreign = open(include_bytes!("vp9-10.ivf").as_slice());
    for (data, display, producer, point, index, expected) in [
        (VIDEO, 0, 0, (0, 0), 0, 641..992),
        (VIDEO, 0, 0, (65, 49), 44, 9945..9951),
        (REFS, 4, 1, (0, 0), 0, 537..720),
        (
            include_bytes!("vp9-440-refs.ivf").as_slice(),
            3,
            1,
            (129, 96),
            220,
            22184..22224,
        ),
    ] {
        let s = open(data);
        let mut cursor = playback().video();
        let frame = ready(cursor.decode_frame(&s, FrameId(display)));
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        let origin = probe.origin(point.into()).unwrap();
        assert_eq!(origin.bits, expected);
        assert!(probe.origin((frame.width(), 0).into()).is_none());
        assert!(origin.resolve(&foreign).is_none());
        let mut newer = origin.clone();
        newer.revision = s.revision + 1;
        assert!(newer.resolve(&s).is_none());
        let unit = origin.resolve(&s).unwrap();
        assert_eq!(unit.id, s.frames[producer].sub_units[0]);
        let focus = InspectFocus::Byte((origin.bits.start / 8) as usize);
        let inspect = playback().unit_inspector(&s, unit.id).unwrap();
        let view = inspect(&s, unit, Some(focus), &mut || false).unwrap();
        assert_eq!(view.error_message, None);
        assert_eq!(&view.raw_bytes[..], &data[unit.byte_range.clone()]);
        let block = view.tree.find_by_path(&format!("block[{index}]")).unwrap();
        assert_eq!(
            block.span.start.to_wire_bits()..block.span.end.to_wire_bits(),
            origin.bits
        );
        let BitHit::Node(mut id) = view
            .tree
            .node_at_bit(BitPos::from_total_bits(0, origin.bits.start as usize))
        else {
            panic!("the block's first bit should resolve inside its wire scope");
        };
        while id != block.id {
            id = view.tree.nodes[id.index()].parent.unwrap();
        }
    }
}

#[test]
fn unshifted_arithmetic_decisions_never_borrow_the_next_blocks_bits() {
    let s = open(VIDEO);
    let mut cursor = playback().video();
    let frame = ready(cursor.decode_frame(&s, FrameId(1)));
    let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
    let point = (32, 16);
    assert!(probe.details(point).is_some());
    assert!(probe.sample(point, Component::Y).is_ok());
    assert!(probe.origin(point.into()).is_none());
    let unit = s.sub_unit(s.frames[1].sub_units[0]).unwrap();
    let inspect = playback().unit_inspector(&s, unit.id).unwrap();
    let view = inspect(&s, unit, None, &mut || false).unwrap();
    let node = view.tree.find_by_path("block[22]").unwrap();
    assert_eq!(node.span.start, node.span.end);
}
