//! Twelve 16x16 frames per file. FFmpeg at 25 Hz, -bf 2 -g 6
//! -sc_threshold 1000000000 with mpeg2video -q:v 3 or mpeg4 -q:v 2.
//! Both independent decoders reproduce the input values below exactly,
//! including the open-group B pictures.
use analyzer_core::FrameKind;
use analyzer_inputs::{
    Inputs, Movie, codecs, indexed_h262_sample, indexed_video_color, indexed_visual_sample,
};
use analyzer_playback::{DecodeState, PlaneLayout, VideoDecoder, reconstruction::Component};
use tokio_util::bytes::Bytes;

const MP4: &[u8] = include_bytes!("h262-replay.mp4");
const MKV: &[u8] = include_bytes!("h262-replay.mkv");
const VISUAL_MP4: &[u8] = include_bytes!("visual-replay.mp4");
const VISUAL_MKV: &[u8] = include_bytes!("visual-replay.mkv");

#[test]
fn decoding_order_and_random_seeks_match_every_native_sample_and_pts() {
    for (name, bytes, codec) in [
        ("replay.mp4", MP4, codecs::MPEG2_VIDEO),
        ("replay.mkv", MKV, codecs::MPEG2_VIDEO),
        ("visual.mp4", VISUAL_MP4, codecs::MPEG4_VISUAL),
        ("visual.mkv", VISUAL_MKV, codecs::MPEG4_VISUAL),
    ] {
        let visual = codec == codecs::MPEG4_VISUAL;
        let s = Inputs::from_bytes(name, Bytes::from_static(bytes), None).unwrap();
        let track = s.tracks[0].id;
        let playback = analyzer_decode::playback();
        assert_eq!(s.tracks[0].codec, codec);
        let ids = s
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect::<Vec<_>>();
        assert_eq!(
            ids.len(),
            12,
            "{name} {:?}",
            s.frames.iter().map(|f| &f.summary).collect::<Vec<_>>()
        );
        assert_eq!(s.indexed_samples(track), 12);
        assert!(
            playback.can_preview(&s, track),
            "{:?}",
            s.track_capabilities(track)
        );
        assert_eq!(s.presentation().pictures().len(), 12);
        assert_eq!(s.presentation().displays().len(), 12);
        let mut cursor = playback.video();
        let order = [0u16, 3, 1, 2, 6, 4, 5, 9, 7, 8, 11, 10];
        let anchors = [0, 0, 0, 0, 4, 0, 0, 4, 4, 4, 10, 4];
        for i in (0..12).chain([11, 5, 9, 0, 7, 4, 6, 1, 10, 3, 2, 8]) {
            let id = ids[i];
            let display = order[i];
            let frame = s.frame(id).unwrap();
            assert_eq!(frame.kind == FrameKind::VideoKey, matches!(i, 0 | 4 | 10));
            let anchor = if visual {
                indexed_visual_sample(&s, id).unwrap().replay_anchor()
            } else {
                indexed_h262_sample(&s, id).unwrap().replay_anchor()
            };
            assert_eq!(anchor, Some(ids[anchors[i]]));
            let time = 40 * i64::from(display);
            // The MP4 edit starts at DTS -40 ms. The shared normalized
            // timeline shifts both clocks, preserving their difference.
            let pts = if let Some(mp4) = s.mp4_record(id) {
                assert_eq!(mp4.edited_ns.unwrap().1, i128::from(time) * 1_000_000);
                time + 40
            } else {
                time
            };
            assert_eq!(
                s.presentation_at_or_before(track, pts),
                Some(id),
                "{name} at {display}"
            );
            assert!(cursor.supports_thumbnail(&s, id));
            let state = cursor.decode_frame(&s, id);
            let DecodeState::Ready(p) = state else {
                panic!("{name} {i} {state:?}")
            };
            assert_eq!(
                (p.width(), p.height(), p.layout()),
                (16, 16, PlaneLayout::Yuv420)
            );
            assert_eq!(p.pts_ms, pts);
            assert_eq!(Some(p.color.coded()), indexed_video_color(&s, id));
            assert!(p.blocks.is_none());
            if visual {
                let cold = playback.video().decode_frame(&s, id);
                let cold = cold.frame().unwrap();
                for c in Component::ALL {
                    assert!(cold.planes.samples(c).eq(p.planes.samples(c)));
                }
            }
            for component in Component::ALL {
                let samples = p.planes.samples(component);
                assert_eq!(
                    samples.len(),
                    if component == Component::Y { 256 } else { 64 }
                );
                for (at, actual) in samples.enumerate() {
                    let expected = match component {
                        Component::Y if visual => 32 + display * 8,
                        Component::Cb if visual => 88 + display * 4,
                        Component::Cr if visual => 164 - display * 4,
                        Component::Y => {
                            32 + ((display * 10
                                + (at as u16 % 16) / 8 * 64
                                + (at as u16 / 128) * 32)
                                % 177)
                        }
                        Component::Cb => 90 + display * 3,
                        Component::Cr => 168 - display * 5,
                    };
                    assert_eq!(
                        actual, expected,
                        "{name} sample {i} display {display} {component:?} {at}"
                    );
                }
            }
        }
    }
}

#[test]
fn a_cancelled_replay_does_not_publish_partial_references() {
    use yams_diagnostics::Diagnostic;
    for (data, y) in [(MKV, 72), (VISUAL_MKV, 64)] {
        let s = Inputs::from_bytes("cancel.mkv", Bytes::from_static(data), None).unwrap();
        let mut cursor = analyzer_decode::playback().video();
        let target = s
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::VideoDelta)
            .nth(3)
            .unwrap()
            .id;
        let mut polls = 0;
        let (state, blocked) = cursor.decode_for_scan(&s, target, || {
            polls += 1;
            polls == 5
        });
        let DecodeState::Undecodable { missing_prereq, .. } = state else {
            panic!("{state:?}")
        };
        assert_eq!(
            missing_prereq.diagnostic().unwrap().code(),
            "video.cancelled"
        );
        assert_eq!(blocked, None);
        let DecodeState::Ready(picture) = cursor.decode_frame(&s, target) else {
            panic!()
        };
        assert_eq!(picture.planes.samples(Component::Y).next(), Some(y));
    }
}

#[test]
fn a_broken_reference_retains_the_cause_and_does_not_poison_the_next_restart() {
    for data in [MP4, VISUAL_MP4] {
        let mut damaged = data.to_vec();
        let original = Inputs::from_bytes("known.mp4", Bytes::from_static(data), None).unwrap();
        let pictures = original
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .collect::<Vec<_>>();
        let broken = pictures[1];
        let bytes = &mut damaged[broken.payload_range.clone()];
        if broken.codec == codecs::MPEG4_VISUAL {
            // Retain the VOP header. Overwrite only the final texture bits.
            let end = bytes.len();
            bytes[end - 4..].fill(0xff);
        } else {
            let start = bytes.windows(4).position(|w| w == b"\0\0\x01\x01").unwrap();
            // Keep all start codes and container sizes intact. Only the lazy
            // slice reader should see the forbidden zero quantiser scale.
            bytes[start + 4] = 0;
        }
        let s = Inputs::from_bytes("damaged.mp4", damaged.into(), None).unwrap();
        assert!(!s.frame(broken.id).unwrap().is_corrupted);
        let mut cursor = analyzer_decode::playback().video();
        let (state, blocked) = cursor.decode_for_scan(&s, pictures[2].id, || false);
        let DecodeState::Undecodable { missing_prereq, .. } = state else {
            panic!("{state:?}")
        };
        assert_eq!(blocked, Some(broken.id));
        assert_eq!(missing_prereq.frame_id(), broken.id);
        assert!(
            yams_diagnostics::find_source::<codec_mpeg_video::VideoError>(&missing_prereq)
                .is_some()
        );
        // The first B after this open group still needs the earlier P.
        assert!(cursor.decode_frame(&s, pictures[5].id).frame().is_none());
        for i in [4, 7, 11] {
            assert!(
                matches!(
                    cursor.decode_frame(&s, pictures[i].id),
                    DecodeState::Ready(_)
                ),
                "picture {i}"
            );
        }
    }
}

#[test]
fn explicit_actions_must_belong_to_the_selected_record() {
    let s = Inputs::from_bytes("selection.mp4", Bytes::from_static(MP4), None).unwrap();
    let mut cursor = analyzer_decode::playback().video();
    let graph = s.presentation();
    let first = &graph.displays()[0];
    let second = &graph.displays()[1];
    let record = graph.action(first.trigger).unwrap().record;
    assert!(
        cursor
            .decode_selection(&s, record, Some(second.trigger), || false)
            .frame()
            .is_none()
    );
    let state = cursor.decode_selection(&s, record, Some(first.trigger), || false);
    assert!(matches!(state, DecodeState::Ready(_)));
}

fn h262_matroska(sample: &[u8]) -> analyzer_core::AnalysisSession {
    mpeg_matroska(b"V_MPEG2", &[sample])
}

fn mpeg_matroska(codec: &[u8], samples: &[&[u8]]) -> analyzer_core::AnalysisSession {
    mpeg_blocks(codec, samples, [0, 0, 0x80])
}

fn mpeg_blocks(codec: &[u8], samples: &[&[u8]], first: [u8; 3]) -> analyzer_core::AnalysisSession {
    let len = u8::try_from(codec.len()).unwrap();
    let mut file = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff\
        \x16\x54\xae\x6b"
        .to_vec();
    file.extend([0x8e + len, 0xae, 0x8c + len]);
    file.extend_from_slice(b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\x86");
    file.push(0x80 + len);
    file.extend_from_slice(codec);
    file.extend_from_slice(b"\x1f\x43\xb6\x75\xff\xe7\x80");
    for (i, sample) in samples.iter().enumerate() {
        let len = sample.len() + 4;
        file.push(0xa3);
        if len < 127 {
            file.push(0x80 | len as u8);
        } else {
            // A four-octet EBML size for the inspection-budget fixture.
            assert!(len < 0x0fff_ffff);
            file.extend((0x1000_0000 | len as u32).to_be_bytes());
        }
        // Even the orphan P and the metadata record carry the key flag.
        file.push(0x81);
        file.extend(if i == 0 { first } else { [0, i as u8, 0x80] });
        file.extend_from_slice(sample);
    }
    Inputs::from_bytes("one.mkv", file.into(), None).unwrap()
}

#[test]
fn visual_replay_requires_an_intra_after_a_gap_and_an_active_vol_after_end() {
    use yams_diagnostics::Diagnostic;
    let src = Inputs::from_bytes("sample.mp4", Bytes::from_static(VISUAL_MP4), None).unwrap();
    let raw = |i: usize| {
        src.source
            .slice(src.frames[i].payload_range.clone())
            .unwrap()
    };
    let (cfg, i, p, b) = (raw(0), raw(1), raw(2), raw(3));
    let orphan = [cfg, p].concat();
    let end = [p, b"\0\0\x01\xb1"].concat();
    let packed = [p, b].concat();
    let first = [cfg, i].concat();
    let s = mpeg_matroska(
        b"V_MPEG4/ISO/ASP",
        &[&orphan, i, &end, p, &first, &packed, p, &first, p],
    );
    let id = |n: usize| s.frames[n].id;
    let mut player = analyzer_decode::playback().video();
    assert_eq!(s.frames[0].kind, FrameKind::VideoDelta);
    assert!(!player.supports_thumbnail(&s, id(0)));
    let DecodeState::Undecodable { missing_prereq, .. } = player.decode_frame(&s, id(0)) else {
        panic!()
    };
    assert_eq!(
        missing_prereq.diagnostic().unwrap().code(),
        "mpeg_video.missing"
    );
    for n in [3, 5, 6] {
        let frame = &s.frames[n];
        assert_eq!(frame.kind, FrameKind::Unit, "{}", frame.summary);
        assert!(!frame.is_corrupted);
        assert_eq!(s.presentation().displays_for_record(frame.id).count(), 0);
        assert!(!player.supports_thumbnail(&s, frame.id));
        assert!(indexed_visual_sample(&s, frame.id).is_none());
    }
    assert!(s.frames[5].summary.contains("mpeg_video.unsupported"));
    for (n, start) in [(1, 1), (2, 1), (4, 4), (7, 7), (8, 7)] {
        assert_eq!(
            indexed_visual_sample(&s, id(n)).unwrap().replay_anchor(),
            Some(id(start))
        );
        let decoded = player.decode_frame(&s, id(n));
        assert!(decoded.frame().is_some(), "{n} {decoded:?}");
    }
}

#[test]
fn visual_restarts_with_an_inherited_object_but_requires_an_explicit_layer() {
    let src = Inputs::from_bytes("sample.mp4", Bytes::from_static(VISUAL_MP4), None).unwrap();
    let raw = |i: usize| {
        src.source
            .slice(src.frames[i].payload_range.clone())
            .unwrap()
    };
    let (cfg, i, p, b) = (raw(0), raw(1), raw(2), raw(3));
    let bare = &cfg[cfg.windows(4).position(|u| u == b"\0\0\x01\x20").unwrap()..];
    let first = [cfg, i].concat();
    let restart = [bare, i].concat();
    let packed = [p, b].concat();
    let excerpt = [bare, &i[..7]].concat(); // VOL + GOV
    let end = [bare, b"\0\0\x01\xb1"].concat();
    let s = mpeg_matroska(
        b"V_MPEG4/ISO/ASP",
        &[
            &first, bare, i, &packed, p, &restart, p, &excerpt, i, bare, i, &end, i,
        ],
    );
    let id = |n: usize| s.frames[n].id;
    let mut player = analyzer_decode::playback().video();
    for n in [1, 3, 4, 7, 8, 9, 11, 12] {
        let frame = &s.frames[n];
        assert_eq!(frame.kind, FrameKind::Unit, "{n} {}", frame.summary);
        assert!(!frame.is_corrupted, "{n} {}", frame.summary);
        assert!(!player.supports_thumbnail(&s, id(n)));
    }
    for (n, start) in [(0, 0), (2, 2), (5, 5), (6, 5), (10, 10)] {
        let input = indexed_visual_sample(&s, id(n)).unwrap();
        assert_eq!(input.replay_anchor(), Some(id(start)));
        assert_eq!(
            input.timeline().configuration().is_some(),
            matches!(n, 2 | 6 | 10)
        );
        if n > 0 {
            assert_eq!(
                input.timeline().context().profile().map(u8::from),
                Some(0xf1)
            );
        }
        assert!(player.decode_frame(&s, id(n)).frame().is_some());
    }
}

#[test]
fn hidden_mpeg_references_produce_pixels_only_for_the_next_visible_picture() {
    for (codec, bytes) in [
        (b"V_MPEG4/ISO/ASP".as_slice(), VISUAL_MP4),
        (b"V_MPEG2", MP4),
    ] {
        let src = Inputs::from_bytes("sample.mp4", Bytes::from_static(bytes), None).unwrap();
        let mut pictures = src
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
        let first = pictures.next().unwrap();
        let init = src
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Config)
            .map(|f| src.source.slice(f.payload_range.clone()).unwrap())
            .unwrap_or_default();
        let intra = [init, src.source.slice(first.payload_range.clone()).unwrap()].concat();
        let p = src
            .source
            .slice(pictures.next().unwrap().payload_range.clone())
            .unwrap();
        for header in [[0, 0, 0x88], [0xff, 0xff, 0x80]] {
            let mut s = mpeg_blocks(codec, &[&intra, p], header);
            let (hidden, visible) = (s.frames[0].id, s.frames[1].id);
            let mut player = analyzer_decode::playback().video();
            assert_eq!(s.presentation().has_display(hidden), Some(false));
            assert!(!player.supports_thumbnail(&s, hidden));
            assert!(player.supports_thumbnail(&s, visible));
            assert!(player.decode_frame(&s, visible).frame().is_some());
            s.frames[1].is_error_propagated = true;
            assert!(!player.supports_thumbnail(&s, visible));
        }
    }
}

#[test]
fn missing_mp4_sample_does_not_lend_old_references_to_a_leading_b_vop() {
    let mut bytes = VISUAL_MP4.to_vec();
    // Split the original mdat at sample 3 so only that sample crosses
    // the new box header. The next group reuses the track description.
    assert_eq!(&bytes[40..44], b"mdat");
    bytes[36..40].copy_from_slice(&(105u32 - 36).to_be_bytes());
    bytes[105..109].copy_from_slice(&(297u32 - 105).to_be_bytes());
    bytes[109..113].copy_from_slice(b"mdat");
    let s = Inputs::from_bytes("gap.mp4", bytes.into(), None).unwrap();
    let id = |pos| {
        s.frames
            .iter()
            .find(|f| f.payload_range.start == pos)
            .unwrap()
            .id
    };
    let (previous, intra, leading, delta) = (id(78), id(132), id(151), id(205));
    assert_ne!(
        s.mp4_record(previous).unwrap().config,
        s.mp4_record(intra).unwrap().config
    );
    assert_eq!(
        indexed_visual_sample(&s, intra).unwrap().replay_anchor(),
        Some(intra)
    );
    let input = indexed_visual_sample(&s, leading).unwrap();
    assert_eq!(input.replay_anchor(), Some(intra));
    assert_eq!(input.future_reference(), Some(intra));
    for warm in [false, true] {
        let mut player = analyzer_decode::playback().video();
        if warm {
            assert!(player.decode_frame(&s, previous).frame().is_some());
            assert!(player.decode_frame(&s, intra).frame().is_some());
        }
        // The header permits an attempt from the I. This particular
        // direct macroblock requires the missing previous group.
        for state in [
            player.decode_frame(&s, leading),
            player.decode_thumbnail(&s, leading, || false),
        ] {
            let DecodeState::Undecodable { missing_prereq, .. } = state else {
                panic!("unexpected leading picture {state:?}")
            };
            assert_eq!(
                yams_diagnostics::Diagnostic::diagnostic(&missing_prereq)
                    .unwrap()
                    .code(),
                "mpeg_video.missing_reference"
            );
        }
        assert!(player.decode_frame(&s, delta).frame().is_some());
    }
    // A direct macroblock needs both images for reconstruction but only
    // the colocated I/P syntax to establish its own bit boundaries.
    let id = s.frame(leading).unwrap().sub_units[0];
    let inspect = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
    let page = inspect(&s, s.sub_unit(id).unwrap(), None, &mut || false).unwrap();
    assert_eq!(page.error_message, None);
    assert!(page.tree.find_by_path("macroblock[0].modb").is_some());
}

#[test]
fn a_closed_visual_group_can_start_at_its_only_reference() {
    // A black I precedes a closed group with a different I at tick 2.
    // Both macroblocks of the B at tick 1 select that future image.
    let first = b"\0\0\x01\x20\x08\x86\x84\0\x22\x80\x82\x01\x0a\x31\
        \0\0\x01\xb6\x11\x81\xc6\x08\xf6\xdf\xc6\xdb\x7e";
    let next = b"\0\0\x01\xb3\x00\x10\x27\0\0\x01\xb6\x15\x81\xc6\xc1\x3e\xdf\xc6\xdb\x7e";
    let leading = b"\0\0\x01\xb6\x93\x81\x92\x9d\x3b";
    let s = mpeg_matroska(b"V_MPEG4/ISO/ASP", &[first, next, leading]);
    let (previous, intra, target) = (s.frames[0].id, s.frames[1].id, s.frames[2].id);
    let sample = indexed_visual_sample(&s, target).unwrap();
    assert_eq!(sample.replay_anchor(), Some(intra));
    assert_eq!(sample.future_reference(), Some(intra));
    for history in [&[][..], &[previous][..], &[previous, intra][..]] {
        let mut player = analyzer_decode::playback().video();
        for &id in history {
            let state = player.decode_frame(&s, id);
            let image = state.frame().unwrap();
            if id == previous {
                assert!(image.planes.samples(Component::Y).all(|p| p == 16));
            }
        }
        assert!(player.supports_thumbnail(&s, target));
        for state in [
            player.decode_frame(&s, target),
            player.decode_thumbnail(&s, target, || false),
        ] {
            let DecodeState::Ready(picture) = state else {
                panic!("unexpected outcome {state:?}")
            };
            assert_eq!(picture.pts_ms, s.frames[2].pts_ms);
            for (i, y) in picture.planes.samples(Component::Y).enumerate() {
                assert_eq!(y, if i % 32 < 8 { 128 } else { 32 });
            }
            for c in [Component::Cb, Component::Cr] {
                assert!(picture.planes.samples(c).all(|p| p == 128));
            }
        }
    }
}

fn two_rows(height: u8) -> Vec<u8> {
    let mut raw = b"\0\0\x01\xb3\x01\0\x02\x13\xff\xff\xe0\x18\0\0\x01\xb5\x14\x82\0\x01\0\0\
        \0\0\x01\0\0\x0f\xff\xf8\0\0\x01\xb5\x8f\xff\xf3\x40\0"
        .to_vec();
    raw[6] = height;
    for position in [1, 2] {
        raw.extend([0, 0, 1, position]);
        raw.extend_from_slice(b"\x1b\xf8\xfd\xf4\x0b\xcf\xdf\x40\xbe\x66\xfa\x88");
    }
    raw
}

#[test]
fn a_single_visible_chroma_row_agrees_with_preview_capabilities() {
    for h in [1, 2, 3, 4, 6, 32] {
        let s = h262_matroska(&two_rows(h));
        let frame = &s.frames[0];
        let playback = analyzer_decode::playback();
        assert!(
            playback.can_preview(&s, frame.track_id),
            "{h} {}",
            frame.summary
        );
        let mut decoder = playback.video();
        assert!(decoder.supports_thumbnail(&s, frame.id));
        let state = decoder.decode_frame(&s, frame.id);
        let DecodeState::Ready(p) = state else {
            panic!("height {h}: {state:?}")
        };
        assert_eq!(p.height(), u32::from(h));
        assert_eq!(
            p.planes.samples(Component::Cb).len(),
            usize::from(h.div_ceil(2)) * 8
        );
        assert!(p.probe_pixel(0, p.height() - 1).is_some());
    }
}

#[test]
fn a_skipped_mp4_sample_retires_warm_references_without_a_configuration_record() {
    use yams_diagnostics::Diagnostic;
    let mut bytes = MP4.to_vec();
    // The fixture has no decoder-specific information. Split mdat over
    // sample 3. Its original offset now points into the second box header,
    // so ingest drops just this sample without publishing a damaged frame.
    assert_eq!(&bytes[40..44], b"mdat");
    bytes[36..40].copy_from_slice(&(176u32 - 36).to_be_bytes());
    bytes[176..180].copy_from_slice(&(524u32 - 176).to_be_bytes());
    bytes[180..184].copy_from_slice(b"mdat");
    let s = Inputs::from_bytes("gap.mp4", bytes.into(), None).unwrap();
    assert_eq!(s.frames.len(), 11);
    let previous = s.frames[2].id;
    let intra = s.frames[3].id;
    let leading = s.frames[4].id;
    assert_eq!(s.frames[3].payload_range.start, 208);
    assert_eq!(s.frames[4].payload_range.start, 270);
    assert!(
        indexed_h262_sample(&s, intra)
            .unwrap()
            .configuration()
            .is_none()
    );
    assert_eq!(
        indexed_h262_sample(&s, leading).unwrap().replay_anchor(),
        Some(intra)
    );
    for (warm, visit_intra) in [(false, false), (true, false), (true, true)] {
        let mut cursor = analyzer_decode::playback().video();
        if warm {
            assert!(cursor.decode_frame(&s, previous).frame().is_some());
        }
        if visit_intra {
            assert!(cursor.decode_frame(&s, intra).frame().is_some());
        }
        let state = cursor.decode_frame(&s, leading);
        let DecodeState::Undecodable { missing_prereq, .. } = state else {
            panic!("unexpected output after a gap (warm={warm}, visit_intra={visit_intra})")
        };
        assert_eq!(
            missing_prereq.diagnostic().unwrap().code(),
            "mpeg_video.missing_reference"
        );
        assert!(
            yams_diagnostics::find_source::<codec_mpeg_video::VideoError>(&missing_prereq)
                .is_some()
        );
        assert!(cursor.decode_frame(&s, intra).frame().is_some());
    }
}

#[test]
fn damaged_headers_keep_the_original_diagnostic_without_a_slice_page() {
    use analyzer_core::{EntityAnchor, inspect_lineage_node};
    let raw = two_rows(32);
    let s = h262_matroska(&raw[..8]);
    let frame = &s.frames[0];
    let id = frame.sub_units[0];
    assert_eq!(frame.kind, FrameKind::Unit);
    assert!(frame.is_corrupted);
    let lineage = s.resolve_lineage(EntityAnchor::SubUnit(id));
    let view = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
    assert!(view.error_message.is_some());
    assert!(!view.tree.diagnostics.is_empty());
    assert!(
        view.tree
            .find_by_path("unit[0].sequence_header.horizontal_size_value")
            .is_some()
    );
    assert!(analyzer_decode::playback().unit_inspector(&s, id).is_none());
}

#[test]
fn a_damaged_picture_can_expand_its_retained_slices_but_cannot_seed_replay() {
    use wire_codec::InspectFocus;
    let raw = two_rows(32);
    let mut s = h262_matroska(&raw[..raw.len() - 9]);
    // Model a container reporting a partial sample after a valid picture header.
    let frame = &mut s.frames[0];
    frame.is_corrupted = true;
    frame.kind = FrameKind::VideoDelta;
    let id = frame.sub_units[0];
    let unit = s.sub_unit(id).unwrap();
    assert!(indexed_h262_sample(&s, unit.frame_id).is_none());
    let reader = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
    let first = reader(&s, unit, None, &mut || false).unwrap();
    assert_eq!(first.error_message, None);
    assert!(
        first
            .tree
            .find_by_path("data.quantiser_scale_code")
            .is_some()
    );
    let last = Some(InspectFocus::Byte(unit.byte_range.len() - 1));
    let tail = reader(&s, unit, last, &mut || false).unwrap();
    assert!(tail.error_message.is_some());
    assert!(!tail.tree.diagnostics.is_empty());
}

#[test]
fn slice_pages_preserve_frame_coordinates_and_never_read_the_next_slice() {
    use analyzer_core::{EntityAnchor, inspect_lineage_node};
    use wire_codec::{BitHit, BitPos, InspectFocus, NodeStatus, SyntaxValue};
    let mut raw = two_rows(32);
    let second = raw.len() - 16;
    let first = second - 16;
    for damaged in [false, true] {
        if damaged {
            raw[first + 4] = 0;
        }
        let s = h262_matroska(&raw);
        let id = s.frames[0].sub_units[0];
        let unit = s.sub_unit(id).unwrap();
        let reader = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
        for anchor in [
            EntityAnchor::Frame(unit.frame_id),
            EntityAnchor::SubUnit(id),
        ] {
            let lineage = s.resolve_lineage(anchor);
            let initial = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
            let region = initial.region_for_unit(&s, id).unwrap();
            assert!(!initial.unit_loaded(id));
            let page = reader(&s, unit, None, &mut || false).unwrap();
            let first_page = initial.with_unit_page(&s, region, page).unwrap();
            assert_eq!(initial.raw_bytes, first_page.raw_bytes);
            assert_eq!(first_page.unit_error(id).is_some(), damaged);
            let scale = first_page
                .tree
                .find_by_path("data.quantiser_scale_code")
                .unwrap();
            assert_eq!(
                scale.status,
                if damaged {
                    NodeStatus::Invalid
                } else {
                    NodeStatus::Ok
                }
            );
            assert_eq!(
                scale.span.start,
                BitPos::new(region.start + (first + 4) as u32, 0)
            );
            assert_eq!(scale.span.wire_bits(), 5);
            if damaged {
                assert!(
                    first_page
                        .tree
                        .diagnostics
                        .iter()
                        .any(|d| d.span == scale.span)
                );
            }
            let focus = Some(InspectFocus::Byte(second + 6));
            let detail = reader(&s, unit, focus, &mut || false).unwrap();
            let branch = first_page.region_for_unit(&s, id).unwrap();
            let second_page = first_page.with_unit_page(&s, branch, detail).unwrap();
            assert!(second_page.unit_error(id).is_none());
            assert_eq!(initial.raw_bytes, second_page.raw_bytes);
            let tree = &second_page.tree;
            let scale = tree.find_by_path("data.quantiser_scale_code").unwrap();
            assert_eq!(scale.value, SyntaxValue::UInt(3));
            assert_eq!(
                scale.span.start,
                BitPos::new(branch.start + (second + 4) as u32, 0)
            );
            let dc = tree
                .find_by_path("data.macroblock[0].block[0].dc.dct_dc_size")
                .unwrap();
            assert_eq!(
                dc.span.start,
                BitPos::new(branch.start + (second + 5) as u32, 0)
            );
            assert!(matches!(tree.node_at_bit(dc.span.start),BitHit::Node(n) if n==dc.id));
            assert!(
                tree.find_by_path("unit[0].sequence_header.horizontal_size_value")
                    .is_some()
            );
            assert!(
                tree.find_by_path("data.macroblock[0].macroblock_type")
                    .is_some()
            );
            assert_eq!(
                tree.nodes
                    .iter()
                    .filter(|n| n.name() == "slice_vertical_position")
                    .count(),
                1
            );
        }
        assert!(reader(&s, unit, Some(InspectFocus::Byte(raw.len())), &mut || false).is_err());
        assert!(reader(&s, unit, None, &mut || true).is_err());
        let mut wrong = unit.clone();
        wrong.byte_range.start += 1;
        assert!(reader(&s, &wrong, None, &mut || false).is_err());
    }
}

#[test]
fn the_second_field_selects_its_own_slice_even_at_the_start_code() {
    use wire_codec::{BitPos, InspectFocus};
    let original = two_rows(32);
    let mut pair = original[..22].to_vec();
    for picture_structure in [0xf1, 0xf2] {
        pair.extend_from_slice(&original[22..36]);
        pair.extend([picture_structure, 0, 0]);
        pair.extend_from_slice(&original[39..55]);
    }
    let s = h262_matroska(&pair);
    let id = s.frames[0].sub_units[0];
    let unit = s.sub_unit(id).unwrap();
    let read = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
    for offset in [39, 72] {
        let page = read(&s, unit, Some(InspectFocus::Byte(offset)), &mut || false).unwrap();
        assert_eq!(page.error_message, None);
        let scale = page.tree.find_by_path("data.quantiser_scale_code").unwrap();
        assert_eq!(scale.span.start, BitPos::new(offset as u32 + 4, 0));
        assert_eq!(
            page.tree
                .nodes
                .iter()
                .filter(|n| n.name() == "picture_structure")
                .count(),
            2
        );
    }
}

#[test]
fn coded_syntax_needs_parameters_but_not_reference_pixels() {
    let mut damaged = MP4.to_vec();
    let known = Inputs::from_bytes("known.mp4", Bytes::from_static(MP4), None).unwrap();
    let slice = &mut damaged[known.frames[0].payload_range.clone()];
    let at = slice.windows(4).position(|w| w == b"\0\0\x01\x01").unwrap();
    slice[at + 4] = 0;
    let s = Inputs::from_bytes("damaged.mp4", damaged.into(), None).unwrap();
    let playback = analyzer_decode::playback();
    let mut cursor = playback.video();
    for frame in s.frames.iter().skip(1).take(2) {
        assert!(cursor.decode_frame(&s, frame.id).frame().is_none());
        let id = frame.sub_units[0];
        let read = playback.unit_inspector(&s, id).unwrap();
        let page = read(&s, s.sub_unit(id).unwrap(), None, &mut || false).unwrap();
        assert_eq!(page.error_message, None);
        assert!(
            page.tree
                .find_by_path("data.quantiser_scale_code")
                .is_some()
        );
        assert_eq!(page.tree.coverage().opaque_ranges, 0);
    }
}

#[test]
fn visual_pages_keep_physical_bits_across_open_groups_and_container_layers() {
    use analyzer_core::{EntityAnchor, inspect_lineage_node};
    use wire_codec::{BitHit, BitPos, InspectFocus};
    for (name, bytes) in [("v.mp4", VISUAL_MP4), ("v.mkv", VISUAL_MKV)] {
        let s = Inputs::from_bytes(name, Bytes::from_static(bytes), None).unwrap();
        let frames = s
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .collect::<Vec<_>>();
        for (i, future, field, bit) in [
            (0, None, "mcbpc", 7 * 8 + 51),
            (1, None, "not_coded", 55),
            (2, Some(1), "modb", 57),
            (3, Some(1), "modb", 57),
            (4, None, "mcbpc", 7 * 8 + 51),
            (5, Some(4), "modb", 57),
            (6, Some(4), "modb", 57),
        ] {
            let frame = frames[i];
            let input = indexed_visual_sample(&s, frame.id).unwrap();
            assert_eq!(
                input.future_reference(),
                future.map(|j: usize| frames[j].id)
            );
            let id = frame.sub_units[0];
            let unit = s.sub_unit(id).unwrap();
            let reader = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
            for owner in [EntityAnchor::Frame(frame.id), EntityAnchor::SubUnit(id)] {
                let lineage = s.resolve_lineage(owner);
                let initial = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
                let region = initial.region_for_unit(&s, id).unwrap();
                assert!(!initial.unit_loaded(id));
                let page =
                    reader(&s, unit, Some(InspectFocus::Byte(bit / 8)), &mut || false).unwrap();
                assert_eq!(page.error_message, None);
                let view = initial.with_unit_page(&s, region, page).unwrap();
                assert_eq!(view.raw_bytes, initial.raw_bytes);
                assert!(view.unit_loaded(id));
                let path =
                    format!("video_object_plane.coded.video_packet[0].macroblock[0].{field}");
                let node = view
                    .tree
                    .find_by_path(&path)
                    .unwrap_or_else(|| panic!("{name} {i} {path}"));
                assert_eq!(node.span.start, BitPos::from_total_bits(region.start, bit));
                assert!(
                    matches!(view.tree.node_at_bit(node.span.start),BitHit::Node(hit) if hit==node.id)
                );
                assert_eq!(
                    view.tree
                        .nodes
                        .iter()
                        .filter(|n| n.name() == "vop_coding_type")
                        .count(),
                    1
                );
            }
        }
    }
}

#[test]
fn visual_syntax_can_use_an_orphan_p_but_never_a_missing_or_damaged_reference() {
    use wire_codec::{InspectFocus, NodeStatus};
    let src = Inputs::from_bytes("sample.mp4", Bytes::from_static(VISUAL_MP4), None).unwrap();
    let raw = |i: usize| {
        src.source
            .slice(src.frames[i].payload_range.clone())
            .unwrap()
    };
    let (cfg, p, b) = (raw(0), raw(2), raw(3));
    let mut orphan = [cfg, p].concat();
    let s = mpeg_matroska(b"V_MPEG4/ISO/ASP", &[&orphan, b]);
    let read = |s: &analyzer_core::AnalysisSession, n: usize| {
        let id = s.frames[n].sub_units[0];
        let unit = s.sub_unit(id).unwrap();
        let reader = analyzer_decode::playback().unit_inspector(s, id).unwrap();
        reader(s, unit, None, &mut || false).unwrap()
    };
    for (n, field) in [(0, "not_coded"), (1, "modb")] {
        let input = indexed_visual_sample(&s, s.frames[n].id).unwrap();
        assert!(input.replay_anchor().is_none());
        let page = read(&s, n);
        assert_eq!(page.error_message, None);
        assert!(
            page.tree
                .find_by_path(&format!("macroblock[0].{field}"))
                .is_some()
        );
    }
    let standalone = mpeg_matroska(b"V_MPEG4/ISO/ASP", &[&[cfg, b].concat()]);
    let page = read(&standalone, 0);
    assert!(page.error_message.unwrap().contains("future I/P"));
    assert!(
        page.tree
            .find_by_path("video_object_plane.coded.macroblocks")
            .is_some()
    );

    let tail = orphan.len() - 4;
    orphan[tail..].fill(0xff);
    let bad = mpeg_matroska(b"V_MPEG4/ISO/ASP", &[&orphan, b]);
    let damaged = read(&bad, 0);
    assert!(damaged.error_message.is_some());
    assert!(!damaged.tree.diagnostics.is_empty());
    let plane = damaged.tree.find_by_path("video_object_plane").unwrap();
    let coded = damaged
        .tree
        .find_by_path("video_object_plane.coded")
        .unwrap();
    assert_ne!(plane.status, NodeStatus::Ok);
    assert_eq!(plane.status, coded.status);
    let dependent = read(&bad, 1);
    assert!(
        dependent
            .error_message
            .unwrap()
            .contains(&format!("Frame #{} · mpeg4.future_vop", bad.frames[0].id.0))
    );
    assert!(
        dependent
            .tree
            .find_by_path("video_object_plane.coded.macroblocks")
            .is_some()
    );
    let id = s.frames[1].sub_units[0];
    let unit = s.sub_unit(id).unwrap();
    let reader = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
    assert!(reader(&s, unit, Some(InspectFocus::Byte(b.len())), &mut || false).is_err());
    let mut calls = 0;
    let error = reader(&s, unit, None, &mut || {
        calls += 1;
        calls == 3
    })
    .unwrap_err();
    assert_eq!(error.frame_id(), unit.frame_id);
    assert!(error.summary().to_lowercase().contains("cancel"));
    let mut wrong = unit.clone();
    wrong.byte_range.start += 1;
    assert!(reader(&s, &wrong, None, &mut || false).is_err());
}

#[test]
fn visual_selection_replaces_only_the_selected_plane_body() {
    use analyzer_core::{EntityAnchor, inspect_lineage_node};
    use wire_codec::{BitHit, InspectFocus, SyntaxValue};
    // 32x16 at 8 Hz with two consecutive intra macroblocks.
    let raw = b"\0\0\x01\x20\x08\xd4\x8d\x08\x00\x45\x01\x04\x02\x14\x38\x3f\
        \0\0\x01\xb2zz\0\0\x01\xb6\x11\x81\xc6\xc1\x3e\xdf\xc6\xdb\x7e\0\0\x01\xb1";
    let s = mpeg_matroska(b"V_MPEG4/ISO/ASP", &[raw]);
    let id = s.frames[0].sub_units[0];
    let unit = s.sub_unit(id).unwrap();
    let reader = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
    let lineage = s.resolve_lineage(EntityAnchor::Frame(unit.frame_id));
    let initial = inspect_lineage_node(&s, lineage.active_node().unwrap()).unwrap();
    let replace = |view: &analyzer_core::InspectView, focus| {
        let page = reader(&s, unit, focus, &mut || false).unwrap();
        assert_eq!(page.error_message, None);
        view.with_unit_page(&s, view.region_for_unit(&s, id).unwrap(), page)
            .unwrap()
    };
    let header = replace(&initial, Some(InspectFocus::Byte(21)));
    assert!(header.tree.find_by_path("coded.macroblocks").is_some());
    let first = replace(&initial, None);
    assert!(first.tree.find_by_path("macroblock[0].mcbpc").is_some());
    assert!(
        first
            .tree
            .nodes
            .iter()
            .any(|n| matches!(n.value, SyntaxValue::OmittedRange { .. }))
    );
    let last = replace(&first, Some(InspectFocus::Byte(34)));
    assert!(last.tree.find_by_path("macroblock[0].mcbpc").is_none());
    let second = last
        .tree
        .find_by_path("unit[2].video_object_plane.coded.video_packet[0].macroblock[1].mcbpc")
        .unwrap();
    assert!(matches!(last.tree.node_at_bit(second.span.start),BitHit::Node(n) if n==second.id));
    for path in [
        "unit[1].user_data",
        "unit[2].start_code",
        "unit[3].start_code",
    ] {
        assert_eq!(
            initial.tree.find_by_path(path).unwrap().span,
            last.tree.find_by_path(path).unwrap().span
        );
    }
}

#[test]
fn a_visual_header_budget_cut_does_not_probe_an_unreachable_reference() {
    let src = Inputs::from_bytes("sample.mp4", Bytes::from_static(VISUAL_MP4), None).unwrap();
    let raw = |i: usize| {
        src.source
            .slice(src.frames[i].payload_range.clone())
            .unwrap()
    };
    let mut sample = raw(0).to_vec();
    sample.extend(b"\0\0\x01\xb2x".repeat(32_768));
    sample.extend_from_slice(raw(3));
    let s = mpeg_matroska(b"V_MPEG4/ISO/ASP", &[&sample]);
    let id = s.frames[0].sub_units[0];
    let unit = s.sub_unit(id).unwrap();
    let reader = analyzer_decode::playback().unit_inspector(&s, id).unwrap();
    let page = reader(&s, unit, None, &mut || false).unwrap();
    assert!(page.tree.output_budget_exhausted);
    assert!(page.tree.find_by_path("video_object_plane").is_none());
    // This standalone B-VOP has no reference. A missing-reference error
    // would misleadingly describe a branch the header tree could not retain.
    assert_eq!(page.error_message, None);
}
