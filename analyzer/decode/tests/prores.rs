//! A hand-coded 16×16 grey frame. Exercise both physical record shapes
//! and two interleaved fields through the public input and playback APIs.
use analyzer_core::{AnalysisSession, FrameId, FrameKind, VideoColor};
use analyzer_inputs::{Inputs, indexed_video_color};
use analyzer_playback::{ChannelView, PlaneLayout, VideoDecoder};
use tokio_util::bytes::Bytes;

const FLAT: &[u8] = &[
    0, 0, 0, 50, b'i', b'c', b'p', b'f', 0, 20, 0, 0, b't', b'e', b's', b't', 0, 16, 0, 16, 0x80,
    0x13, 1, 1, 1, 0, 0, 0, 0x40, 0, 0, 0, 22, 0, 1, 0x30, 0, 12, 0x30, 5, 0, 2, 0, 2, 0x82, 0x30,
    0x82, 0, 0x82, 0,
];

fn open(samples: &[&[u8]]) -> AnalysisSession {
    let mut file = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff\
        \x16\x54\xae\x6b\x9d\xae\x9b\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\
        \x86\x88V_PRORES\x63\xa2\x84apch\x1f\x43\xb6\x75\xff\xe7\x80"
        .to_vec();
    for (i, raw) in samples.iter().enumerate() {
        assert!(raw.len() < 123);
        file.extend([0xa3, 0x84 + raw.len() as u8, 0x81, 0, 40 * i as u8, 0x80]);
        file.extend_from_slice(raw);
    }
    Inputs::from_bytes("prores.mkv", Bytes::from(file), None).unwrap()
}

#[test]
fn independent_records_keep_exact_native_samples_and_signal() {
    let mut broken = FLAT.to_vec();
    broken[44..46].fill(0);
    let mut unknown = FLAT.to_vec();
    unknown[22..25].copy_from_slice(&[0, 2, 0]);
    let session = open(&[&FLAT[8..], &broken, FLAT, &unknown]);
    let mut cursor = analyzer_decode::playback().video();
    assert_eq!(session.frames[0].kind, FrameKind::VideoKey);
    for index in [2, 0] {
        let id = FrameId(index);
        assert!(cursor.supports_thumbnail(&session, id));
        let result = cursor.decode_frame(&session, id);
        let p = result.frame().unwrap();
        assert_eq!(
            (p.width(), p.height(), p.layout()),
            (16, 16, PlaneLayout::Yuv422)
        );
        assert_eq!(p.source_bit_depth(), 10);
        assert_eq!(p.pts_ms, i64::from(index) * 40);
        assert_eq!(p.yuv_at(15, 15), Some([512; 3]));
        assert_eq!(
            p.color.coded(),
            VideoColor {
                primaries: Some(1),
                transfer: Some(1),
                matrix: Some(1),
                full_range: None
            }
        );
        assert_eq!(indexed_video_color(&session, id), Some(p.color.coded()));
        assert!(
            cursor
                .decode_thumbnail(&session, id, || true)
                .frame()
                .is_none()
        );
        let thumb = cursor.decode_thumbnail(&session, id, || false);
        assert!(thumb.frame().unwrap().blocks.is_none());
        assert_eq!(
            thumb.frame().unwrap().to_rgba(ChannelView::Rgb),
            p.to_rgba(ChannelView::Rgb)
        );
        let error = cursor.decode_frame(&session, FrameId(1));
        assert!(error.frame().is_none());
    }
    let state = cursor.decode_frame(&session, FrameId(3));
    let last = state.frame().unwrap();
    assert_eq!(last.color.coded(), VideoColor::default());
    assert_ne!(last.matrix(), analyzer_playback::YuvMatrix::Identity);
}

#[test]
fn field_pairs_produce_one_picture_and_preserve_odd_bottom_edge() {
    for (mode, top, bottom) in [(0x84, 520, 504), (0x88, 504, 520)] {
        let mut raw = FLAT.to_vec();
        raw.extend_from_slice(&FLAT[28..]);
        raw[3] = 72;
        raw[19] = 17;
        raw[20] = mode;
        for (offset, dc) in [(0, 0xa2), (22, 0x9e)] {
            raw[39 + offset] = 16;
            raw[44 + offset] = dc;
        }
        let s = open(&[&raw]);
        let mut cursor = analyzer_decode::playback().video();
        let id = FrameId(0);
        assert_eq!(s.presentation().displays_for_record(id).count(), 1);
        let state = cursor.decode_frame(&s, id);
        let f = state.frame().unwrap();
        for y in 0..17 {
            assert_eq!(
                f.probe_pixel(15, y).unwrap().luma_y,
                if y % 2 == 0 { top } else { bottom }
            );
        }
    }
}
