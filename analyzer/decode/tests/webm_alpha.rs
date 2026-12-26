//! The source IVF packets and independent libvpx planes are documented in
//! vp8.rs and vp9.rs. Pair different pictures to catch accidental use of
//! color Y, matching by producer, or reusing a previous alpha surface.
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_decode::{DecodeState, DecodedVideoFrame, VideoDecoder, playback};
use analyzer_inputs::{Inputs, MatroskaSession};
use analyzer_playback::ChannelView;
use tokio_util::bytes::Bytes;

const VP8: &[u8] = include_bytes!("vp8.ivf");
const VP9: &[u8] = include_bytes!("vp9-refs.ivf");
const Y8: &[u8] = include_bytes!("vp8.yuv");
const Y9: &[u8] = include_bytes!("vp9-refs.yuv");

fn packets(ivf: &'static [u8]) -> Vec<&'static [u8]> {
    let s = Inputs::from_bytes("source.ivf", Bytes::from_static(ivf), None).unwrap();
    s.frames
        .iter()
        .map(|f| &ivf[f.payload_range.clone()])
        .collect()
}

fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 0x3fff);
    [id, &(0x4000 | body.len() as u16).to_be_bytes(), body].concat()
}

fn webm(codec: &[u8], [w, h]: [u8; 2], pairs: &[(&[u8], Option<&[u8]>)]) -> AnalysisSession {
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], codec));
    entry.extend(element(
        &[0xe0],
        &[0xb0, 0x81, w, 0xba, 0x81, h, 0x53, 0xc0, 0x81, 1],
    ));
    let mut data = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67\xff".to_vec();
    data.extend(element(b"\x16\x54\xae\x6b", &element(&[0xae], &entry)));
    data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
    for (i, &(color, alpha)) in pairs.iter().enumerate() {
        let [hi, lo] = i16::try_from(i).unwrap().to_be_bytes();
        let mut block = element(&[0xa1], &[&[0x81, hi, lo, 0][..], color].concat());
        // Unknown addition first. Alternate explicit and default codec IDs.
        let mut additions = element(&[0xa6], b"\xee\x81\x02\xa5\x81\xfe");
        if let Some(alpha) = alpha {
            let mut more = if i % 2 == 0 {
                vec![0xee, 0x81, 1]
            } else {
                vec![]
            };
            more.extend(element(&[0xa5], alpha));
            additions.extend(element(&[0xa6], &more));
        }
        block.extend(element(&[0x75, 0xa1], &additions));
        data.extend(element(&[0xa0], &block));
    }
    Inputs::from_bytes("alpha.webm", data.into(), None).unwrap()
}

fn ready(state: DecodeState) -> DecodedVideoFrame {
    let DecodeState::Ready(f) = state else {
        panic!("expected complete alpha, got {state:?}")
    };
    f
}

fn check(frame: &DecodedVideoFrame, color: &[u8], alpha: &[u8]) {
    let n = frame.width() as usize * frame.height() as usize;
    assert_eq!(frame.planes.as_u8().unwrap()[0], &color[..n]);
    let (depth, values) = frame.planes.alpha().unwrap();
    assert_eq!(depth, 8);
    assert!(
        values
            .iter()
            .copied()
            .eq(alpha[..n].iter().copied().map(u16::from))
    );
    let point = frame.probe_pixel(5, 3).unwrap();
    assert_eq!(
        point.alpha.unwrap().to_u8(),
        alpha[3 * frame.width() as usize + 5]
    );
    for bytes in [
        frame.to_rgba(ChannelView::Rgb),
        frame.to_bgra(ChannelView::Rgb),
    ] {
        assert!(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[3])
                .eq(alpha[..n].iter().copied())
        );
    }
}

#[test]
fn vp8_alpha_survives_independent_gops_hidden_updates_and_cold_seeks() {
    let p = packets(VP8);
    let mut hidden = p[1].to_vec();
    hidden[0] &= !0x10;
    let s = webm(
        b"V_VP8",
        [50, 34],
        &[
            (p[0], Some(p[0])),
            (&hidden, Some(&hidden)),
            (p[0], Some(p[2])),
            (p[0], Some(p[3])),
        ],
    );
    let mut c = playback().video();
    assert!(!c.supports_thumbnail(&s, FrameId(1)));
    let frame_len = 50 * 34 * 3 / 2;
    assert_ne!(&Y8[..50 * 34], &Y8[3 * frame_len..][..50 * 34]);
    for index in [3, 0, 2, 3, 2] {
        let id = FrameId(index);
        let expected = &Y8[index as usize * frame_len..];
        check(&ready(c.decode_frame(&s, id)), Y8, expected);
        assert!(c.supports_thumbnail(&s, id));
        let thumb = ready(c.decode_thumbnail(&s, id, || false));
        assert!(thumb.blocks.is_none());
        check(&thumb, Y8, expected);
    }
    let mismatch = webm(
        b"V_VP8",
        [50, 34],
        &[(p[0], Some(p[0])), (p[1], Some(&hidden))],
    );
    rejects(c.decode_frame(&mismatch, FrameId(1)), FrameId(1));
}

#[test]
fn vp9_redisplays_follow_alpha_slots_and_visible_ordinals_not_color_producers() {
    let p = packets(VP9);
    // Packet one contains a hidden ALTREF and one display. The last color
    // packet triggers ALTREF then key, while alpha shows key then ALTREF.
    let color = [0x8a, 0x89, 0xc1, 1, 1, 0xc1];
    let alpha = [0x89, 0x8a, 0xc1, 1, 1, 0xc1];
    let s = webm(
        b"V_VP9",
        [128, 98],
        &[
            (p[0], Some(p[0])),
            (p[1], Some(p[1])),
            (p[2], Some(p[2])),
            (p[3], Some(p[3])),
            (&color, Some(&alpha)),
        ],
    );
    let f = &s.frames[4];
    let caps = s.track_capabilities(f.track_id).unwrap();
    assert!(
        caps.preview_compatible && caps.indexed && caps.syntax_inspectable && caps.demux_supported
    );
    assert_eq!(s.source.slice(f.payload_range.clone()).unwrap(), color);
    let range = s
        .matroska_sample(f.id)
        .unwrap()
        .vpx_alpha()
        .unwrap()
        .unwrap();
    assert!(range.start > f.payload_range.end);
    assert_eq!(s.source.slice(range).unwrap(), alpha);
    let actions: Vec<_> = s.presentation().actions_for_record(f.id).collect();
    let mut c = playback().video();
    let plane = |i: usize| &Y9[i * 128 * 98 * 3 / 2..];
    for (selected, a, b) in [
        (Some(actions[0].id), 4, 5),
        (Some(actions[1].id), 5, 4),
        (None, 5, 4),
        (Some(actions[0].id), 4, 5),
    ] {
        let frame = ready(c.decode_selection(&s, f.id, selected, || false));
        check(&frame, plane(a), plane(b));
    }
    check(
        &ready(c.decode_thumbnail(&s, f.id, || false)),
        plane(5),
        plane(4),
    );
}

fn rejects(state: DecodeState, id: FrameId) {
    let DecodeState::Undecodable { missing_prereq, .. } = state else {
        panic!("untrustworthy alpha produced a picture")
    };
    assert_eq!(missing_prereq.frame_id(), id);
    assert_eq!(missing_prereq.stage(), "webm.alpha");
}

#[test]
fn alpha_errors_are_local_to_the_block_and_cannot_publish_a_checkpoint() {
    let p = packets(VP9);
    let other = packets(include_bytes!("vp9.ivf"));
    let high = packets(include_bytes!("vp9-10.ivf"));
    for bad in [
        None,
        Some(&[][..]),
        Some(&[0xff][..]),
        Some(other[0]),
        Some(high[0]),
        Some(&[0x88, 0x88, 0xc1, 1, 1, 0xc1][..]),
    ] {
        let s = webm(
            b"V_VP9",
            [128, 98],
            &[
                (p[0], Some(p[0])),
                (p[1], bad),
                (p[2], Some(p[2])),
                (p[0], Some(p[0])),
            ],
        );
        let mut c = playback().video();
        check(&ready(c.decode_frame(&s, FrameId(0))), Y9, Y9);
        rejects(c.decode_frame(&s, FrameId(1)), FrameId(1));
        rejects(c.decode_frame(&s, FrameId(2)), FrameId(1));
        check(&ready(c.decode_frame(&s, FrameId(3))), Y9, Y9);
    }
}

#[test]
fn preview_and_thumbnail_can_cross_a_long_alpha_interval_but_analysis_is_bounded() {
    use analyzer_playback::MAX_ANALYSIS_RECORDS;
    let p = packets(VP9);
    let repeat = &[0x88][..]; // Redisplay reference slot 0.
    let mut pairs = vec![(repeat, Some(repeat)); MAX_ANALYSIS_RECORDS + 1];
    pairs[0] = (p[0], Some(p[0]));
    for i in (64..pairs.len()).step_by(64) {
        pairs[i].0 = p[0];
    }
    let s = webm(b"V_VP9", [128, 98], &pairs);
    let last = FrameId(MAX_ANALYSIS_RECORDS as u32);
    assert_eq!(s.nearest_restart_before(last), Some(last));
    let mut c = playback().video();
    let before = FrameId(last.0 - 1);
    check(&ready(c.decode_frame(&s, before)), Y9, Y9);
    check(&ready(c.decode_frame(&s, last)), Y9, Y9);
    let (state, blocked) = c.decode_for_scan(&s, last, || false);
    let DecodeState::Undecodable { missing_prereq, .. } = state else {
        panic!("analysis must remain bounded")
    };
    assert!(missing_prereq.summary().contains("limit"));
    assert_eq!(blocked, None);
    let mut cold = playback().video();
    check(&ready(cold.decode_thumbnail(&s, last, || false)), Y9, Y9);
}

#[test]
fn analysis_rechecks_a_stale_checkpoint_after_a_joint_restart() {
    use analyzer_playback::MAX_ANALYSIS_RECORDS;
    let p = packets(VP9);
    let repeat = &[0x88][..];
    let n = MAX_ANALYSIS_RECORDS;
    let mut pairs = vec![(repeat, Some(repeat)); n + 1];
    pairs[0] = (p[0], Some(p[0]));
    pairs[n - 2] = (p[0], Some(p[0]));
    pairs[n - 1] = (p[0], Some(repeat));
    pairs[n] = (p[1], Some(p[1]));
    let s = webm(b"V_VP9", [128, 98], &pairs);
    let last = FrameId(n as u32);
    assert_eq!(s.nearest_restart_before(last), Some(FrameId(last.0 - 1)));
    let expected = ready(playback().video().decode_for_scan(&s, last, || false).0);
    let mut c = playback().video();
    for i in [n - 3, n - 1] {
        check(
            &ready(c.decode_for_scan(&s, FrameId(i as u32), || false).0),
            Y9,
            Y9,
        );
    }
    let (state, blocked) = c.decode_for_scan(&s, last, || false);
    assert_eq!(blocked, None);
    let frame = ready(state);
    assert_eq!(frame.planes.as_u8(), expected.planes.as_u8());
    assert_eq!(frame.planes.alpha(), expected.planes.alpha());
}

#[test]
fn analysis_budget_precedes_reading_a_damaged_first_alpha_key() {
    use analyzer_playback::MAX_ANALYSIS_RECORDS;
    let p = packets(VP9);
    let repeat = &[0x88][..];
    let mut pairs = vec![(repeat, Some(repeat)); MAX_ANALYSIS_RECORDS + 1];
    pairs[0] = (p[0], None);
    let s = webm(b"V_VP9", [128, 98], &pairs);
    let last = FrameId(MAX_ANALYSIS_RECORDS as u32);
    let mut c = playback().video();
    let (state, blocked) = c.decode_for_scan(&s, last, || false);
    let DecodeState::Undecodable { missing_prereq, .. } = state else {
        panic!("analysis must remain bounded")
    };
    assert!(
        missing_prereq.summary().contains("limit"),
        "{missing_prereq:?}"
    );
    assert_eq!(blocked, None);
    let (state, blocked) = c.decode_for_scan(&s, FrameId(last.0 - 1), || false);
    rejects(state, FrameId(0));
    assert_eq!(blocked, Some(FrameId(0)));
}

#[test]
fn scan_marks_only_a_failing_alpha_prerequisite_as_blocked() {
    for (codec, size, packets) in [
        (b"V_VP8", [50, 34], packets(VP8)),
        (b"V_VP9", [128, 98], packets(VP9)),
    ] {
        for bad in [None, Some(&[0xff][..])] {
            let s = webm(
                codec,
                size,
                &[(packets[0], bad), (packets[1], Some(packets[1]))],
            );
            let mut c = playback().video();
            let (state, blocked) = c.decode_for_scan(&s, FrameId(1), || false);
            rejects(state, FrameId(0));
            assert_eq!(blocked, Some(FrameId(0)));
            let (state, blocked) = c.decode_for_scan(&s, FrameId(0), || false);
            rejects(state, FrameId(0));
            assert_eq!(blocked, None);
            assert_eq!(c.decode_for_scan(&s, FrameId(1), || true).1, None);
        }
    }
}

#[test]
fn vp9_rgb_green_is_not_an_alpha_luma_plane() {
    let gbr = packets(include_bytes!("../../../codec/vp9/tests/data/gbr-8.ivf"));
    let s = webm(b"V_VP9", [35, 29], &[(gbr[0], Some(gbr[0]))]);
    rejects(playback().video().decode_frame(&s, FrameId(0)), FrameId(0));
}

#[test]
fn hidden_vp9_pictures_on_only_one_side_do_not_consume_display_slots() {
    let p = packets(VP9);
    let next = &Y9[128 * 98 * 3 / 2..];
    for (color, alpha, y, a) in [(p[1], &[0x88][..], next, Y9), (&[0x88][..], p[1], Y9, next)] {
        let s = webm(
            b"V_VP9",
            [128, 98],
            &[(p[0], Some(p[0])), (color, Some(alpha))],
        );
        check(
            &ready(playback().video().decode_frame(&s, FrameId(1))),
            y,
            a,
        );
    }
}

#[test]
fn vp9_color_key_with_inter_alpha_replays_from_a_common_restart_after_cancellation() {
    let p = packets(VP9);
    let s = webm(
        b"V_VP9",
        [128, 98],
        &[(p[0], Some(p[0])), (p[0], Some(p[1])), (p[0], Some(p[2]))],
    );
    let mut c = playback().video();
    let id = FrameId(2);
    assert_eq!(s.nearest_restart_before(id), Some(id));
    let mut polls = 0;
    assert!(matches!(
        c.decode_cancellable(&s, id, || {
            polls += 1;
            polls >= 12
        }),
        DecodeState::Undecodable { .. }
    ));
    check(&ready(c.decode_frame(&s, id)), Y9, &Y9[128 * 98 * 3..]);
}
