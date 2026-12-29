use std::path::Path;

use tokio_util::bytes::Bytes;

use crate::{
    FrameId, FrameKind, Inputs, MatroskaSession, TrackKind, codecs, detect_format, formats, targets,
};

const WEBM: &[u8] = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm";
const SEGMENT: &[u8] = b"\x18\x53\x80\x67\xff";
const CLUSTER: &[u8] = b"\x1f\x43\xb6\x75\xff";

fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 16383);
    let size = if body.len() < 127 {
        vec![0x80 | body.len() as u8]
    } else {
        (0x4000 | body.len() as u16).to_be_bytes().to_vec()
    };
    [id, &size, body].concat()
}

fn entry(number: u8, kind: u8, codec: &[u8], extra: &[u8]) -> Vec<u8> {
    let mut data = vec![
        0xd7, 0x81, number, 0x73, 0xc5, 0x81, number, 0x83, 0x81, kind,
    ];
    data.extend(element(&[0x86], codec));
    data.extend_from_slice(extra);
    element(&[0xae], &data)
}

fn tracks(data: &[u8]) -> Vec<u8> {
    element(b"\x16\x54\xae\x6b", data)
}
fn block(data: &[u8]) -> Vec<u8> {
    element(&[0xa3], data)
}

fn open(data: &[&[u8]]) -> crate::AnalyzerResult<crate::AnalysisSession> {
    Inputs::from_bytes(
        "no extension",
        Bytes::from([WEBM, SEGMENT, &data.concat()].concat()),
        None,
    )
}

#[test]
fn unrepresentable_duration_reports_the_info_record() {
    let duration = element(b"\x44\x89", &1e308f64.to_be_bytes());
    let info = element(b"\x15\x49\xa9\x66", &duration);
    let e = open(&[&info]).err().unwrap();
    assert!(matches!(
        yams_diagnostics::find_source(&e),
        Some(super::Fault::Timestamp)
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&e);
    assert_eq!(report.code(), "matroska.timestamp");
    let context = &report.frames()[0];
    assert!(
        context
            .fields()
            .iter()
            .any(|f| f.key == "offset" && f.value == (WEBM.len() + SEGMENT.len()).into())
    );
    assert!(context.location().file().ends_with("catalog.rs"));
}

#[test]
fn recognises_the_document_without_stealing_explicit_raw_obu_inputs() {
    for path in [
        None,
        Some(Path::new("weird.mp4")),
        Some(Path::new("video.webm")),
    ] {
        assert_eq!(detect_format(WEBM, path), formats::MATROSKA);
    }
    assert_eq!(detect_format(b"\x12\0", None), formats::AV1_OBU);
    assert_eq!(
        detect_format(b"\x1a\x45\xdf\xa3\x87\x42\x82\x84abcd", None),
        crate::InputFormat::UNKNOWN
    );
}

#[test]
fn an_opus_lace_keeps_delay_private_range_and_individual_units() {
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0";
    let mut extra = element(&[0x63, 0xa2], head);
    extra.extend(element(&[0x56, 0xaa], &6_500_000u32.to_be_bytes()));
    extra.extend(element(&[0x56, 0xbb], &80_000_000u32.to_be_bytes()));
    let t = tracks(&entry(2, 2, b"A_OPUS", &extra));
    let b = block(b"\x82\0\0\x84\x01\xf8\xff\xfe\xf8\xff\xfe");
    let s = open(&[&t, CLUSTER, b"\xe7\x81\0", &b]).unwrap();
    let track = &s.tracks[0];
    assert_eq!(
        (&track.codec, track.sample_rate, track.channels),
        (&codecs::OPUS, Some(48000), Some(2))
    );
    assert_eq!(s.indexed_samples(track.id), 2);
    assert_eq!(
        s.matroska_track(track.id).unwrap().seek_pre_roll_ns,
        80_000_000
    );
    assert_eq!(s.frames.len(), 3);
    assert_eq!(s.frames[0].kind, FrameKind::Config);
    assert_eq!(
        s.source.slice(s.frames[0].payload_range.clone()).unwrap(),
        head
    );
    for (id, ns) in [(FrameId(1), -6_500_000), (FrameId(2), 13_500_000)] {
        let f = s.frame(id).unwrap();
        assert_eq!(s.sample_binding(f).configuration, Some(FrameId(0)));
        assert_eq!(s.frame_time(id).unwrap().elapsed_ticks, ns);
        assert_eq!(
            s.source.slice(f.payload_range.clone()).unwrap(),
            b"\xf8\xff\xfe"
        );
        assert_eq!(s.sub_units_of(id)[0].inspect_target, targets::OPUS_PACKET);
        assert!(!f.is_corrupted);
    }
    assert_eq!(
        s.frames[1].payload_range.end,
        s.frames[2].payload_range.start
    );
    let p = s.packets_of(FrameId(1))[0];
    assert_eq!(
        p.all_frame_ids().collect::<Vec<_>>(),
        [FrameId(1), FrameId(2)]
    );
    assert_eq!(s.source.slice(p.byte_range.clone()).unwrap(), b);
    assert_eq!(s.nearest_decode_time(0), None);
}

#[test]
fn private_codec_id_is_stored_on_the_track_without_expanding_every_frame() {
    let id = "X".repeat(4096);
    let metadata = tracks(&entry(1, 17, id.as_bytes(), &[]));
    let data = block(b"\x81\0\0\x80x");
    let s = open(&[&metadata, CLUSTER, b"\xe7\x80", &data, &data]).unwrap();
    assert_eq!(s.matroska_track(s.tracks[0].id).unwrap().codec_id, id);
    assert_eq!(s.frames.len(), 2);
    for frame in s.frames.iter() {
        assert_eq!(frame.codec, s.tracks[0].codec);
        assert_eq!(frame.codec.short_name(), "Unknown");
        assert!(frame.summary.len() < 64);
    }
}

#[test]
fn keeps_unsupported_tracks_and_rejects_ambiguous_block_ownership() {
    let data = entry(1, 17, b"S_TEXT/UTF8", b"\x53\x6e\x84Text");
    let metadata = tracks(&data);
    let subtitle = block(b"\x81\0\0\x80Hello");
    let s = open(&[&metadata, CLUSTER, b"\xe7\x80", &subtitle]).unwrap();
    let track = &s.tracks[0];
    assert_eq!(track.kind, TrackKind::Unknown);
    assert!(track.codec.id().is_none());
    let t = s.matroska_track(track.id).unwrap();
    assert_eq!(
        (t.number, t.codec_id.as_str(), t.name.as_deref()),
        (1, "S_TEXT/UTF8", Some("Text"))
    );
    assert_eq!(
        s.source.slice(s.frames[0].payload_range.clone()).unwrap(),
        b"Hello"
    );
    let repeated = tracks(&[data.clone(), data].concat());
    assert!(open(&[&repeated]).is_err());
    let missing = block(b"\x82\0\0\x80?");
    assert!(open(&[&metadata, CLUSTER, b"\xe7\x80", &missing]).is_err());
}

#[test]
fn opus_lace_uses_packet_samples_before_default_or_block_duration() {
    let head = b"OpusHead\x01\x02\0\0\x80\xbb\0\0\0\0\0";
    let mut extra = element(&[0x63, 0xa2], head);
    extra.extend(element(&[0x23, 0xe3, 0x83], &15_000_000u32.to_be_bytes()));
    let t = tracks(&entry(1, 2, b"A_OPUS", &extra));
    // Xiph lace. One 10 ms packet and one 20 ms packet at 48 kHz.
    let lace = element(&[0xa1], b"\x81\0\0\x02\x01\x03\xf0\xff\xfe\xf8\xff\xfe");
    for duration in [&[][..], &b"\x9b\x81\x1e"[..]] {
        let group = element(&[0xa0], &[lace.as_slice(), duration].concat());
        let s = open(&[&t, CLUSTER, b"\xe7\x80", &group]).unwrap();
        assert_eq!(s.frame_time(FrameId(2)).unwrap().elapsed_ticks, 10_000_000);
        for (id, ns) in [(FrameId(1), 10_000_000), (FrameId(2), 20_000_000)] {
            assert_eq!(s.matroska_sample(id).unwrap().duration_ns, Some(ns));
            assert_eq!(s.audio_duration_us(id), Some(ns / 1000));
        }
    }
}

#[test]
fn signed_scaled_block_time_and_lace_duration_are_not_decode_times() {
    let audio = entry(1, 2, b"A_UNKNOWN", b"\x23\x31\x4f\x84\x3f\0\0\0");
    let b = element(&[0xa0], b"\xa1\x87\x81\xff\xfe\x04\x01xy\x9b\x81\x0c");
    let s = open(&[&tracks(&audio), CLUSTER, &b, b"\xe7\x81\x64"]).unwrap();
    assert_eq!(s.frame_time(FrameId(0)).unwrap().elapsed_ticks, 99_000_000);
    assert_eq!(s.frame_time(FrameId(1)).unwrap().elapsed_ticks, 102_000_000);
    assert_eq!(s.frames[0].duration_ms, Some(3));
    assert_eq!(s.frames[1].duration_ms, Some(3));
    let no_clock = block(b"\x81\0\0\x84\x01xy");
    let s = open(&[&tracks(&audio), CLUSTER, b"\xe7\x80", &no_clock]).unwrap();
    assert!(s.frame_time(FrameId(0)).is_some());
    assert!(s.frame_time(FrameId(1)).is_none());
}

fn avcc(width: u8) -> [u8; 23] {
    [
        1,
        0x42,
        0,
        0x1e,
        0xfc | (width - 1),
        0xe1,
        0,
        8,
        0x67,
        0x42,
        0,
        0x1e,
        0xda,
        5,
        7,
        0xe4,
        1,
        0,
        4,
        0x68,
        0xce,
        0x3c,
        0x80,
    ]
}

fn open_mkv(data: &[&[u8]]) -> crate::AnalysisSession {
    let header = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska";
    Inputs::from_bytes(
        "test.mkv",
        [header.as_slice(), SEGMENT, &data.concat()].concat().into(),
        None,
    )
    .unwrap()
}

const MPEG4_VOL: &[u8] = b"\0\0\x01\x20\x08\xd4\x8d\x08\0\x65\x05\x04\x0c\x14\x18\x3f";
const MPEG4_P: &[u8] = b"\0\0\x01\xb6\x53\xe0\xa4\x29";

#[test]
fn mpeg_video_track_identity_limits_header_inspection_to_plain_video_laces() {
    use crate::{EntityAnchor, inspect_lineage_node};
    let compressed = element(&[0x62, 0x40], b"\x50\x34\x88\x42\x54\x81\x03\x42\x55\x81!");
    let transform = element(&[0x6d, 0x80], &compressed);
    for (id, expected) in [
        ("V_MPEG2", codecs::MPEG2_VIDEO),
        ("V_MPEG4/ISO/SP", codecs::MPEG4_VISUAL),
        ("V_MPEG4/ISO/ASP", codecs::MPEG4_VISUAL),
        ("V_MPEG4/ISO/AP", codecs::MPEG4_VISUAL),
    ] {
        let (init, good, target) = if expected == codecs::MPEG2_VIDEO {
            (
                &b"\0\0\x01\xb3\x0a\0\x60\x12\xff\xff\xe0\x18\0\0\x01\xb5\x14\x8a\0\x01\0\x01"[..],
                &b"\0\0\x01\0\0\x0f\xff\xf8"[..],
                targets::MPEG2_HEADERS,
            )
        } else {
            (MPEG4_VOL, MPEG4_P, targets::MPEG4_HEADERS)
        };
        let private = element(&[0x63, 0xa2], init);
        let tracks = tracks(
            &[
                entry(1, 1, id.as_bytes(), &private),
                entry(2, 2, id.as_bytes(), &[]),
                entry(3, 1, id.as_bytes(), &transform),
                entry(4, 1, b"V_MPEG4/MS/V3", &[]),
                entry(5, 1, b"V_MPEG4/ISO/ASP2", &[]),
                entry(6, 1, b"V_MPEG1", &[]),
            ]
            .concat(),
        );
        let pair = block(&[&b"\x81\0\x21\x84\x01"[..], &init[..8], good].concat());
        let s = open_mkv(&[&tracks, CLUSTER, b"\xe7\x80", &pair]);
        let t = &s.tracks[0];
        assert_eq!(t.codec, expected);
        let metadata = s.matroska_track(t.id).unwrap();
        assert_eq!(metadata.codec_id, id);
        assert!(metadata.codec_private.is_some());
        assert_eq!(t.decoder_config.as_deref(), Some(init));
        assert!(s.tracks[1..].iter().all(|t| t.codec.id().is_none()));
        let caps = s.track_capabilities(t.id).unwrap();
        assert!(caps.discovered && caps.demux_supported && !caps.indexed);
        assert!(caps.syntax_inspectable && !caps.preview_compatible);
        assert_eq!(caps.reason, codecs::mpeg_picture_required(&expected));
        assert_eq!(s.indexed_samples(t.id), 0);
        assert_eq!(s.frames.len(), 3);
        assert_eq!(s.frames[0].kind, FrameKind::Config);
        assert_eq!(
            s.source.slice(s.frames[0].payload_range.clone()).unwrap(),
            init
        );
        assert_eq!(
            s.frames[1].payload_range.end,
            s.frames[2].payload_range.start
        );
        use crate::presentation::{ActionKind, MissingDependency};
        let graph = s.presentation();
        assert_eq!(graph.actions().len(), 2);
        assert!(matches!(graph.actions()[0].kind, ActionKind::Configure(_)));
        assert_eq!(
            graph.actions()[1].kind,
            ActionKind::Unresolved(MissingDependency::DamagedInput)
        );
        assert!(s.presentation().pictures().is_empty());
        assert!(s.presentation().displays().is_empty());
        for (i, raw) in [&init[..8], good].into_iter().enumerate() {
            let f = &s.frames[i + 1];
            assert_eq!(f.kind, FrameKind::Unit);
            assert_eq!(f.codec, expected);
            assert_eq!(f.is_corrupted, i == 0);
            assert_eq!(f.sub_units.len(), 1);
            assert_eq!(s.sub_units_of(f.id)[0].inspect_target, target);
            let sample = s.matroska_sample(f.id).unwrap();
            assert_eq!(sample.lace_index, i as u8);
            assert!(sample.keyframe);
            for anchor in [
                EntityAnchor::Frame(f.id),
                EntityAnchor::SubUnit(f.sub_units[0]),
            ] {
                let stack = s.resolve_lineage(anchor);
                let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
                assert_eq!(view.raw_bytes.as_ref(), raw);
                assert_eq!(
                    view.error_message.is_some(),
                    i == 0,
                    "{} {:?}",
                    id,
                    view.error_message
                );
                if i == 1 && expected == codecs::MPEG4_VISUAL {
                    assert!(
                        view.tree
                            .find_by_path("unit[0].video_object_plane.unparsed_bits")
                            .unwrap()
                            .is_opaque()
                    );
                }
            }
            assert_eq!(s.source.slice(f.payload_range.clone()).unwrap(), raw);
        }
    }
}

const H262_CONFIG: &[u8] =
    b"\0\0\x01\xb3\x01\0\x10\x13\xff\xff\xe0\x18\0\0\x01\xb5\x14\x8a\0\x01\0\0";
const H262_I:&[u8]=b"\0\0\x01\0\0\x0f\xff\xf8\0\0\x01\xb5\x8f\xff\xf3\x41\x80\0\0\x01\x01\x1b\xf8\xfd\xf4\x0b\xcf\xdf\x40\xbe\x66\xfa\x88";
const H262_P:&[u8]=b"\0\0\x01\0\0\xd7\xff\xfb\x80\0\0\x01\xb5\x81\x1f\xf3\x41\x80\0\0\x01\x01\x1a\x98\0\x45\0\x11\x40\x04\x50\x01\x14\x02\x08\x01\xcc";

#[test]
fn h262_configuration_and_reference_lifetimes_follow_the_selected_bytes() {
    use crate::indexed_h262_sample;
    let t = tracks(&entry(
        1,
        1,
        b"V_MPEG2",
        &element(&[0x63, 0xa2], H262_CONFIG),
    ));
    let first = block(&[&[0x81, 0, 0, 0x80][..], H262_I].concat());
    let changed = element(
        &[0xa0],
        &[
            element(&[0xa1], &[&[0x81, 0, 40, 0][..], H262_P].concat()),
            element(&[0xa4], H262_CONFIG),
        ]
        .concat(),
    );
    let s = open_mkv(&[&t, CLUSTER, b"\xe7\x80", &first, &changed]);
    let p = &s.frames[3];
    assert_eq!(p.kind, FrameKind::VideoDelta);
    let input = indexed_h262_sample(&s, p.id).unwrap();
    assert!(input.configuration().is_some());
    assert_eq!(input.replay_anchor(), None);
    let g = s.presentation();
    let active = g.sample_for_record(p.id).unwrap().configuration.unwrap();
    assert_eq!(g.configuration(active).unwrap().record, s.frames[2].id);
}

#[test]
fn h262_sequence_end_retires_the_description_before_the_next_in_band_picture() {
    let t = tracks(&entry(
        1,
        1,
        b"V_MPEG2",
        &element(&[0x63, 0xa2], H262_CONFIG),
    ));
    let end = block(&[&[0x81, 0, 0, 0x80][..], H262_I, b"\0\0\x01\xb7"].concat());
    let restart = block(&[&[0x81, 0, 40, 0x80][..], H262_CONFIG, H262_I].concat());
    let next = block(&[&[0x81, 0, 80, 0][..], H262_P].concat());
    let s = open_mkv(&[&t, CLUSTER, b"\xe7\x80", &end, &restart, &next]);
    let g = s.presentation();
    assert!(
        g.sample_for_record(s.frames[1].id)
            .unwrap()
            .configuration
            .is_some()
    );
    for i in [2, 3] {
        let f = &s.frames[i];
        assert_eq!(
            crate::indexed_h262_sample(&s, f.id)
                .unwrap()
                .replay_anchor(),
            Some(s.frames[2].id)
        );
        assert!(g.sample_for_record(f.id).unwrap().configuration.is_none());
        assert!(
            g.actions_for_record(f.id)
                .all(|a| a.configuration.is_none())
        );
    }
}

#[test]
fn h262_recovery_after_a_gap_does_not_inherit_the_file_configuration() {
    use crate::indexed_h262_sample;
    let t = tracks(&entry(
        1,
        1,
        b"V_MPEG2",
        &element(&[0x63, 0xa2], H262_CONFIG),
    ));
    let first = block(&[&[0x81, 0, 0, 0x80][..], H262_I].concat());
    let missing = block(&[&[0x81, 0, 80, 0][..], H262_P].concat());
    let restart = block(&[&[0x81, 0, 120, 0x80][..], H262_CONFIG, H262_I].concat());
    let next = block(&[&[0x81, 0, 160, 0][..], H262_P].concat());
    for header in [&H262_CONFIG[..7], &H262_I[..8]] {
        let gap = block(&[&[0x81, 0, 40, 0][..], header].concat());
        let s = open_mkv(&[
            &t,
            CLUSTER,
            b"\xe7\x80",
            &first,
            &gap,
            &missing,
            &restart,
            &next,
        ]);
        let g = s.presentation();
        assert!(
            g.sample_for_record(s.frames[1].id)
                .unwrap()
                .configuration
                .is_some()
        );
        assert_eq!(s.frames[3].kind, FrameKind::Unit);
        assert!(
            indexed_h262_sample(&s, s.frames[4].id)
                .unwrap()
                .configuration()
                .is_none()
        );
        for i in 3..=5 {
            let id = s.frames[i].id;
            assert!(
                g.sample_for_record(id).unwrap().configuration.is_none(),
                "sample {i}"
            );
            assert!(
                g.actions_for_record(id).all(|a| a.configuration.is_none()),
                "action {i}"
            );
        }
    }
}

#[test]
fn h262_hidden_references_and_laces_respect_codec_state_and_in_band_recovery() {
    use crate::indexed_h262_sample;
    let t = tracks(&entry(
        1,
        1,
        b"V_MPEG2",
        &element(&[0x63, 0xa2], H262_CONFIG),
    ));
    // The block flags intentionally disagree with the picture headers.
    let hidden = block(&[&[0x81, 0, 0, 0x08][..], H262_I].concat());
    let predicted = block(&[&[0x81, 0, 40, 0x80][..], H262_P].concat());
    let dependent = element(&[0xa1], &[&[0x81, 0, 80, 0][..], H262_P].concat());
    let invalid = element(
        &[0xa0],
        &[dependent, element(&[0xa4], &H262_CONFIG[..8])].concat(),
    );
    let pair = block(
        &[
            &[
                0x81,
                0,
                120,
                0x82,
                1,
                (H262_CONFIG.len() + H262_I.len()) as u8,
            ][..],
            H262_CONFIG,
            H262_I,
            H262_P,
        ]
        .concat(),
    );
    let s = open_mkv(&[
        &t,
        CLUSTER,
        b"\xe7\x80",
        &hidden,
        &predicted,
        &invalid,
        &pair,
    ]);
    let frames = &s.frames;
    assert_eq!(frames.len(), 7);
    assert_eq!(frames[1].kind, FrameKind::VideoKey);
    assert_eq!(s.presentation().has_display(frames[1].id), Some(false));
    assert_eq!(frames[2].kind, FrameKind::VideoDelta);
    assert_eq!(s.presentation().has_display(frames[2].id), Some(true));
    assert!(frames[3].is_corrupted);
    assert_eq!(frames[4].kind, FrameKind::Unit);
    assert!(!frames[4].is_corrupted, "{}", frames[4].summary);
    assert!(indexed_h262_sample(&s, frames[4].id).is_none());
    assert_eq!(frames[5].packet_ids, frames[6].packet_ids);
    for (i, key) in [(1, 1), (2, 1), (5, 5), (6, 5)] {
        let input = indexed_h262_sample(&s, frames[i].id).unwrap();
        assert_eq!(input.replay_anchor(), Some(frames[key].id));
        assert_eq!(input.configuration().is_some(), i != 5);
    }
}

#[test]
fn mpeg_video_context_is_track_local_and_recovers_inside_a_laced_block() {
    use crate::{EntityAnchor, inspect_lineage_node};
    let private = element(&[0x63, 0xa2], MPEG4_VOL);
    let table = tracks(
        &[
            entry(1, 1, b"V_MPEG4/ISO/ASP", &private),
            entry(2, 1, b"V_MPEG4/ISO/ASP", &[]),
        ]
        .concat(),
    );
    let picture = |track: u8, t: u8| block(&[&[0x80 | track, 0, t, 0x80][..], MPEG4_P].concat());
    let first = picture(1, 0);
    let other = picture(2, 0);
    let replace = |state: &[u8], t: u8| {
        let b = element(&[0xa1], &[&[0x81, 0, t, 0][..], MPEG4_P].concat());
        element(&[0xa0], &[b, element(&[0xa4], state)].concat())
    };
    let reset = replace(b"\0\0\x01\xb0\xf1", 40);
    let invalid = replace(&MPEG4_VOL[..8], 80);
    // Xiph lacing, first extent carries a new layer, second depends on it.
    let pair = block(
        &[
            &[0x81, 0, 120, 0x82, 1, MPEG4_VOL.len() as u8][..],
            MPEG4_VOL,
            MPEG4_P,
        ]
        .concat(),
    );
    let repeated = open_mkv(&[CLUSTER, b"\xe7\x80", &first, &pair, &table]);
    let picture = repeated.frames.last().unwrap();
    assert_eq!(picture.kind, FrameKind::VideoDelta);
    assert!(
        crate::indexed_visual_sample(&repeated, picture.id)
            .unwrap()
            .timeline()
            .configuration()
            .is_some()
    );
    let s = open_mkv(&[
        CLUSTER,
        b"\xe7\x80",
        &first,
        &other,
        &reset,
        &invalid,
        &pair,
        &table,
    ]);
    assert_eq!(s.frames.len(), 9);
    assert_eq!(s.frames[5].kind, FrameKind::Config);
    assert!(s.frames[5].is_corrupted);
    assert_eq!(s.frames[7].packet_ids, s.frames[8].packet_ids);
    assert!(!s.frames[7].is_corrupted);
    for (i, has_layer) in [
        (8, true),
        (6, false),
        (4, false),
        (2, false),
        (1, true),
        (6, false),
    ] {
        let f = &s.frames[i];
        assert!(!f.is_corrupted, "{}", f.summary);
        let node = s.resolve_lineage(EntityAnchor::Frame(f.id));
        let view = inspect_lineage_node(&s, node.active_node().unwrap()).unwrap();
        let tick = view
            .tree
            .find_by_path("unit[0].video_object_plane.vop_time_increment");
        assert_eq!(tick.is_some(), has_layer, "{i}");
        if let Some(tick) = tick {
            assert_eq!(tick.span.start, wire_codec::BitPos::new(4, 4));
            assert_eq!(tick.value, wire_codec::SyntaxValue::UInt(3));
        }
        assert_eq!(view.raw_bytes.as_ref(), MPEG4_P);
        assert_eq!(
            f.kind,
            if has_layer {
                FrameKind::VideoDelta
            } else {
                FrameKind::Unit
            }
        );
        assert_eq!(
            s.presentation().displays_for_record(f.id).count(),
            usize::from(has_layer)
        );
        if has_layer {
            assert!(
                crate::indexed_visual_sample(&s, f.id)
                    .unwrap()
                    .replay_anchor()
                    .is_none()
            );
        }
    }
    assert_eq!(s.presentation().pictures().len(), 2);
}

#[test]
fn vvc_identity_does_not_turn_opaque_laces_into_elementary_nals() {
    use crate::TrackCapabilityReason;

    let private = element(&[0x63, 0xa2], b"\xff");
    let tracks = tracks(
        &[
            entry(1, 1, b"V_MPEGI/ISO/VVC", &private),
            entry(2, 1, b"V_MPEGI/ISO/VVC", &[]),
            entry(3, 2, b"V_MPEGI/ISO/VVC", &[]),
        ]
        .concat(),
    );
    // Fixed lacing with two plausible VVC NAL headers and a sync flag.
    let laces = block(b"\x81\0\x21\x84\x01\x00\xa1\x80\x00\xa1\x80");
    let no_private = block(b"\x82\0\x43\x80\x00\xa1\x80");
    let s = open_mkv(&[&tracks, CLUSTER, b"\xe7\x80", &laces, &no_private]);
    assert_eq!(s.frames.len(), 3);
    assert!(s.sub_units.is_empty());
    for track in &s.tracks[..2] {
        assert_eq!(track.codec, codecs::VVC);
        let caps = s.track_capabilities(track.id).unwrap();
        assert!(caps.discovered && caps.demux_supported && caps.indexed);
        assert!(!caps.syntax_inspectable && !caps.preview_compatible);
        assert!(matches!(
            caps.reason,
            Some(TrackCapabilityReason::PreviewLimit(_))
        ));
        assert_eq!(s.indexed_samples(track.id), 0);
    }
    assert!(s.tracks[2].codec.id().is_none());
    assert!(
        s.matroska_track(s.tracks[0].id)
            .unwrap()
            .codec_private
            .is_some()
    );
    assert_eq!(s.frame_time(FrameId(0)).unwrap().elapsed_ticks, 33_000_000);
    assert_eq!(s.frame_time(FrameId(2)).unwrap().elapsed_ticks, 67_000_000);
    for f in &s.frames {
        assert_eq!(f.kind, FrameKind::Unit);
        assert!(!f.is_corrupted);
        assert_eq!(
            s.source.slice(f.payload_range.clone()).unwrap(),
            b"\x00\xa1\x80"
        );
    }
}

#[test]
fn hevc_preview_ignores_the_description_of_an_enhancement_only_block() {
    use crate::DecoderParameters;
    use codec_hevc::hvcc::HevcDecoderConfigurationRecord;
    use wire_codec::{WireDecode, WireEncode};

    let source = Inputs::from_bytes(
        "base.mp4",
        include_bytes!("../../../../decode/tests/nclx-hevc.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap();
    let private = source
        .source
        .slice_bytes(source.frames[0].payload_range.clone())
        .unwrap();
    let data = source
        .source
        .slice(source.frames[1].payload_range.clone())
        .unwrap();
    let mut cfg = HevcDecoderConfigurationRecord::decode_exact(private.clone()).unwrap();
    let mut vps = cfg.arrays[0].nalus[0].to_vec();
    vps[2] &= !8;
    cfg.arrays[0].nalus[0] = vps.into();
    let external = cfg.encode_to_bytes().unwrap();
    let tracks_for = |cfg: &[u8]| {
        tracks(&entry(
            1,
            1,
            b"V_MPEGH/ISO/HEVC",
            &element(&[0x63, 0xa2], cfg),
        ))
    };
    let upper = block(b"\x81\0\0\x80\0\0\0\x03\x26\x09\x80");
    let only = open_mkv(&[&tracks_for(&private), CLUSTER, b"\xe7\x80", &upper]);
    let caps = only.track_capabilities(only.tracks[0].id).unwrap();
    assert!(!caps.preview_compatible);
    assert_eq!(caps.reason, Some(codecs::hevc_base_layer()));
    assert_eq!(only.frame(FrameId(1)).unwrap().kind, FrameKind::Unit);

    // A later invalid configuration must remain visible after resolving
    // the first picture, even when the initial configuration is usable.
    let first = block(&[b"\x81\0\0\x80".as_slice(), data].concat());
    let broken = element(&[0xa0], b"\xa4\x81?\xa1\x85\x81\0\x28\0?");
    let bad = open_mkv(&[&tracks_for(&private), CLUSTER, b"\xe7\x80", &first, &broken]);
    let caps = bad.track_capabilities(bad.tracks[0].id).unwrap();
    assert!(!caps.preview_compatible);
    assert!(matches!(
        caps.reason,
        Some(crate::TrackCapabilityReason::InvalidDecoderConfig { .. })
    ));

    for (before, after, expected) in [(&external, &private, true), (&private, &external, false)] {
        let sample = element(&[0xa1], &[b"\x81\0\x28\0".as_slice(), data].concat());
        let group = element(&[0xa0], &[element(&[0xa4], after), sample].concat());
        let s = open_mkv(&[&tracks_for(before), CLUSTER, b"\xe7\x80", &upper, &group]);
        assert_eq!(
            s.hevc_decoder_parameters(FrameId(3))
                .unwrap()
                .base_layer
                .present(),
            expected
        );
        let caps = s.track_capabilities(s.tracks[0].id).unwrap();
        assert!(caps.indexed && caps.syntax_inspectable);
        assert_eq!(caps.preview_compatible, expected, "{caps:?}");
        assert_eq!(caps.reason.is_none(), expected);

        // Both descriptions now carry a real base picture. The later
        // configuration must not erase an earlier external dependency.
        let used = open_mkv(&[&tracks_for(before), CLUSTER, b"\xe7\x80", &first, &group]);
        let caps = used.track_capabilities(used.tracks[0].id).unwrap();
        assert!(!caps.preview_compatible);
        assert_eq!(caps.reason, Some(codecs::hevc_base_layer()));
        for (id, available) in [(FrameId(1), !expected), (FrameId(3), expected)] {
            assert_eq!(
                used.hevc_decoder_parameters(id)
                    .unwrap()
                    .base_layer
                    .present(),
                available
            );
        }
    }
}

#[test]
fn layered_hevc_uses_base_vcl_even_when_a_block_declares_sync() {
    use codec_hevc::{hvcc::HevcDecoderConfigurationRecord, params::HevcSps};
    use std::num::NonZeroU32;
    use wire_codec::WireEncode;

    let dim = NonZeroU32::new(64).unwrap();
    let sps = HevcSps::minimal_main(dim, dim, Default::default());
    let cfg = HevcDecoderConfigurationRecord::try_from_parameter_sets(
        vec![],
        vec![sps.to_nalu().encode_to_bytes().unwrap()],
        vec![],
        &sps,
    )
    .unwrap();
    let private = element(&[0x63, 0xa2], &cfg.encode_to_bytes().unwrap());
    let t = tracks(&entry(1, 1, b"V_MPEGH/ISO/HEVC", &private));
    let upper = b"\0\0\0\x03\x26\x09\x80";
    let delta = b"\0\0\0\x03\x02\x01\x80";
    let key = b"\0\0\0\x03\x26\x01\x80";
    let first = block(&[b"\x81\0\0\x80".as_slice(), upper].concat());
    let mixed = block(&[b"\x81\0\x28\x80".as_slice(), upper, delta].concat());
    let restart = block(&[b"\x81\0\x50\x00".as_slice(), upper, key].concat());
    let s = open_mkv(&[&t, CLUSTER, b"\xe7\x80", &first, &mixed, &restart]);
    assert_eq!(s.frames.len(), 4);
    let foreign = s.frame(FrameId(1)).unwrap();
    assert_eq!(foreign.kind, FrameKind::Unit);
    assert!(s.matroska_sample(FrameId(1)).unwrap().keyframe);
    assert!(s.matroska_sample(FrameId(2)).unwrap().keyframe);
    assert!(!s.matroska_sample(FrameId(3)).unwrap().keyframe);
    assert_eq!(s.frame(FrameId(2)).unwrap().gop_index, 0);
    assert_eq!(s.frame(FrameId(3)).unwrap().gop_index, 1);
    assert_eq!(foreign.sub_units.len(), 1);
    assert!(
        s.sub_unit(foreign.sub_units[0])
            .unwrap()
            .label
            .contains("layer 1")
    );
    assert_eq!(s.frame(FrameId(2)).unwrap().kind, FrameKind::VideoDelta);
    assert_eq!(s.frame(FrameId(3)).unwrap().kind, FrameKind::VideoKey);
}

#[test]
fn repeated_and_invalid_codec_state_keep_lace_users_separate() {
    use crate::{SampleFraming, StateDecision};
    let private = element(&[0x63, 0xa2], &avcc(1));
    let track = tracks(&entry(1, 1, b"V_MPEG4/ISO/AVC", &private));
    let group = |state: &[u8], time: u8| {
        let coded = element(&[0xa1], &[0x81, 0, time, 0, 4, 0x65, 0xb8, 0x4a, 0x80]);
        element(&[0xa0], &[coded, element(&[0xa4], state)].concat())
    };
    // Two fixed laces. Each has a complete length field and a short NAL.
    let lace = block(&[0x81, 0, 0, 0x84, 1, 5, 0x65, 0xb8, 5, 0x65, 0xb8]);
    let repeated = group(&avcc(1), 40);
    let rejected = group(&avcc(2)[..5], 80);
    let restored = group(&avcc(1), 120);
    let s = open_mkv(&[
        &track,
        CLUSTER,
        b"\xe7\x80",
        &lace,
        &repeated,
        &rejected,
        &restored,
    ]);
    let index = s.framing().unwrap();
    let users = |id| {
        index
            .widths
            .users(FrameId(id))
            .unwrap()
            .iter()
            .map(|v| v.0)
            .collect::<Vec<_>>()
    };
    assert_eq!(users(0), [1, 2]);
    for id in [FrameId(1), FrameId(2)] {
        assert_eq!(s.truncated_nalu_size(id), Some((5, 2)));
        assert_eq!(
            s.length_shortfall(id).unwrap().0.start,
            s.frame(id).unwrap().payload_range.start
        );
    }
    assert_eq!(
        index.widths.change(FrameId(3)).unwrap().decision,
        StateDecision::Repeated
    );
    assert_eq!(users(3), [4]);
    let failed = index.widths.change(FrameId(5)).unwrap();
    assert!(failed.after.is_none() && users(5).is_empty());
    assert_eq!(failed.decision, StateDecision::Rejected);
    assert!(index.widths.binding(FrameId(6)).is_none());
    assert_eq!(s.sample_nalu_length_size(FrameId(6)), None);
    assert_eq!(users(7), [8]);
}

#[test]
fn late_tracks_and_codec_state_keep_the_original_config_for_each_picture() {
    use crate::{EntityAnchor, SampleFraming, inspect_lineage_node};

    let private = element(&[0x63, 0xa2], &avcc(1));
    let t = tracks(&entry(1, 1, b"V_MPEG4/ISO/AVC", &private));
    let first = block(b"\x81\0\0\x80\x04\x65\xb8\x4a\x80");
    let coded = element(&[0xa1], b"\x81\0\x28\0\0\x04\x65\xb8\x4a\x80");
    let next = element(&[0xa0], &[coded, element(&[0xa4], &avcc(2))].concat());
    let s = open_mkv(&[CLUSTER, b"\xe7\x80", &first, &next, &t]);
    assert_eq!(s.frames.len(), 4);
    let track = s.tracks[0].id;
    let caps = s.track_capabilities(track).unwrap();
    assert!(
        caps.discovered
            && caps.demux_supported
            && caps.indexed
            && caps.syntax_inspectable
            && caps.preview_compatible
    );
    for (id, width) in [(FrameId(1), 1), (FrameId(3), 2)] {
        let frame = s.frame(id).unwrap();
        let config = FrameId(id.0 - 1);
        assert_eq!(s.sample_binding(frame).configuration, Some(config));
        let history = &s.framing().unwrap().widths;
        let resolved = history.resolve(id).unwrap();
        assert_eq!(resolved.binding.state.value, width);
        assert_eq!(resolved.declaration.unwrap().record, config);
        let uses = history.users(config).unwrap();
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0], id);
        assert_eq!(s.sample_nalu_length_size(id), Some(width));
        assert_eq!(s.sample_nalu_length_size(config), None);
        assert_eq!(
            s.source
                .slice(s.frame(config).unwrap().payload_range.clone())
                .unwrap(),
            avcc(width)
        );
        assert_eq!(s.frame(config).unwrap().kind, FrameKind::Config);
        assert!(!frame.is_corrupted);
        let unit = s.sub_units_of(id)[0];
        assert_eq!(
            unit.byte_range.start,
            frame.payload_range.start + usize::from(width)
        );
        assert_eq!(
            s.source.slice(unit.byte_range.clone()).unwrap(),
            b"\x65\xb8\x4a\x80"
        );
    }
    let packet = s.matroska_track_packet(track).unwrap();
    assert_eq!(s.packets_of(FrameId(0))[0].id, packet);
    for packet in [
        packet,
        s.packets_of(FrameId(1))[0].id,
        s.packets_of(FrameId(3))[0].id,
    ] {
        let stack = s.resolve_lineage(EntityAnchor::Packet(packet));
        let view = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert_eq!(
            view.raw_bytes.as_ref(),
            s.source
                .slice(s.packet(packet).unwrap().byte_range.clone())
                .unwrap()
        );
        assert!(view.error_message.is_none(), "{:?}", view.error_message);
    }
}

#[test]
fn preroll_and_invisible_blocks_stay_decodable_but_are_skipped_on_the_presentation_clock() {
    let extra = element(&[0x63, 0xa2], &avcc(1));
    let t = tracks(&entry(1, 1, b"V_MPEG4/ISO/AVC", &extra));
    let first = block(b"\x81\xff\xff\x80\x04\x65\xb8\x4a\x80");
    let hidden = block(b"\x81\0\0\x88\x04\x65\xb8\x4a\x80");
    let shown = block(b"\x81\0\x28\x80\x04\x65\xb8\x4a\x80");
    let s = open_mkv(&[&t, CLUSTER, b"\xe7\x80", &first, &hidden, &shown]);
    let track = s.tracks[0].id;
    assert_eq!(s.indexed_samples(track), 3);
    assert_eq!(s.presentation_time_us(FrameId(1)), Some(-1000));
    assert!(s.matroska_sample(FrameId(2)).unwrap().invisible);
    for id in [FrameId(1), FrameId(2)] {
        assert!(!s.frame(id).unwrap().is_corrupted);
        assert_eq!(s.presentation().has_display(id), Some(false));
    }
    assert_eq!(s.presentation_at_or_before(track, 0), None);
    assert_eq!(s.presentation_at_or_after(track, -10), Some(FrameId(3)));
}

#[test]
fn colour_declarations_preserve_the_difference_between_explicit_and_matrix_defined_range() {
    for (value, expected) in [(0, None), (1, Some(false)), (2, Some(true)), (3, None)] {
        let mut video = b"\xb0\x81\x40\xba\x81\x40".to_vec();
        let mut color = b"\x55\xb1\x81\x09\x55\xba\x81\x12\x55\xbb\x81\x09\x55\xb9\x81".to_vec();
        color.push(value);
        video.extend(element(&[0x55, 0xb0], &color));
        let t = tracks(&entry(1, 1, b"V_VP9", &element(&[0xe0], &video)));
        let session = open(&[&t, CLUSTER, b"\xe7\x80", &block(b"\x81\0\0\x80raw")]).unwrap();
        let signal = crate::ingest::video_color(&session, FrameId(0)).unwrap();
        assert_eq!(signal.full_range, expected);
        assert_eq!(
            (signal.primaries, signal.transfer, signal.matrix),
            (Some(9), Some(18), Some(9))
        );
    }
}

#[test]
fn unsupported_transforms_and_bad_private_bytes_do_not_hide_other_tracks() {
    use crate::TrackCapabilityReason;
    let compressed = element(&[0x62, 0x40], b"\x50\x34\x88\x42\x54\x81\x03\x42\x55\x81!");
    let extra = element(&[0x6d, 0x80], &compressed);
    let t = tracks(
        &[
            entry(1, 1, b"V_VP9", &extra),
            entry(2, 2, b"A_AAC", b"\x63\xa2\x81\xff"),
            entry(3, 1, b"V_MPEG4/ISO/AVC", &[]),
            entry(4, 2, b"A_AAC", b"\x63\xa2\x82\x11\x90"),
        ]
        .concat(),
    );
    let s = open_mkv(&[
        &t,
        CLUSTER,
        b"\xe7\x80",
        &block(b"\x81\0\0\x80raw"),
        &block(b"\x82\0\0\x80?"),
        &block(b"\x83\0\0\x80?"),
        &block(b"\x84\0\0\x80?"),
    ]);
    assert_eq!(s.tracks.len(), 4);
    let caps = |i: usize| s.track_capabilities(s.tracks[i].id).unwrap();
    assert!(caps(0).indexed && !caps(0).demux_supported && !caps(0).syntax_inspectable);
    assert!(matches!(
        caps(0).reason,
        Some(TrackCapabilityReason::PreviewLimit(_))
    ));
    for i in [1, 2] {
        assert!(caps(i).indexed && caps(i).syntax_inspectable && !caps(i).preview_compatible);
        assert!(matches!(
            caps(i).reason,
            Some(TrackCapabilityReason::InvalidDecoderConfig { .. })
        ));
    }
    assert!(caps(3).preview_compatible);
}

#[test]
fn prores_private_fourcc_controls_access_and_body_spans_use_stored_bytes() {
    use crate::{EntityAnchor, inspect_lineage_node};
    let body: &[u8] = &[
        0, 20, 0, 0, b't', b'e', b's', b't', 0, 16, 0, 16, 0x80, 0x13, 1, 1, 1, 0, 0, 0, 0x40, 0,
        0, 0, 22, 0, 1, 0x30, 0, 12, 0x30, 5, 0, 2, 0, 2, 0x82, 0x30, 0x82, 0, 0x82, 0,
    ];
    let frame = [&b"\0\0\0\x32icpf"[..], body].concat();
    let private = |code: &[u8]| tracks(&entry(1, 1, b"V_PRORES", &element(&[0x63, 0xa2], code)));
    let a = block(&[&b"\x81\0\0\x80"[..], body].concat());
    let b = block(&[&b"\x81\0\x28\x80"[..], &frame].concat());
    let s = open_mkv(&[&private(b"apch"), CLUSTER, b"\xe7\x80", &a, &b]);
    assert_eq!(s.tracks[0].codec.short_name(), "ProRes");
    assert_eq!(s.frames.len(), 2);
    for (i, raw, offset) in [(0, body, 8), (1, &frame[..], 16)] {
        let f = &s.frames[i];
        assert_eq!(f.kind, FrameKind::VideoKey);
        assert!(!f.is_corrupted);
        let unit = s.sub_units_of(f.id)[0];
        assert_eq!(s.source.slice(unit.byte_range.clone()).unwrap(), raw);
        let stack = s.resolve_lineage(EntityAnchor::SubUnit(unit.id));
        let v = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert!(v.error_message.is_none(), "{:?}", v.error_message);
        assert_eq!(
            v.tree
                .find_by_path("body.header.horizontal_size")
                .unwrap()
                .span
                .byte_range(),
            offset..offset + 2
        );
        assert_eq!(s.presentation().displays_for_record(f.id).count(), 1);
    }
    let updated = element(
        &[0xa0],
        &[
            element(&[0xa1], &[&b"\x81\0\x50\0"[..], body].concat()),
            element(&[0xa4], b"apcn"),
        ]
        .concat(),
    );
    let next = block(&[&b"\x81\0\x78\x80"[..], body].concat());
    let s = open_mkv(&[
        &private(b"apch"),
        CLUSTER,
        b"\xe7\x80",
        &a,
        &b,
        &updated,
        &next,
    ]);
    assert_eq!(s.frames.len(), 4);
    for (i, code) in [b"apch", b"apch", b"apcn", b"apcn"].iter().enumerate() {
        let id = s.frames[i].id;
        assert_eq!(s.matroska_sample(id).unwrap().prores_format(), Some(**code));
        let (framing, header) = crate::indexed_prores_header(&s, id).unwrap();
        assert_eq!(framing == codec_prores::Framing::Frame, i == 1);
        assert_eq!(header.horizontal_size, 16);
    }

    for code in [&b"aprh"[..], b"aprn", b"apcx", b"apc"] {
        let s = open_mkv(&[&private(code), CLUSTER, b"\xe7\x80", &a]);
        assert_eq!(s.frames[0].kind, FrameKind::Unit);
        assert!(
            !s.track_capabilities(s.tracks[0].id)
                .unwrap()
                .preview_compatible
        );
    }
}

#[test]
fn enhanced_ac3_blocks_supply_the_primary_clock_and_isolate_a_bad_crc() {
    let bytes = include_bytes!("../../../../decode/tests/audio.mp4").as_slice();
    let mp4 = Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
    let f = mp4
        .frames
        .iter()
        .find(|f| f.track_id == mp4.tracks[2].id && f.kind == FrameKind::Audio)
        .unwrap();
    let raw = mp4.sample_bytes(f, 4096).unwrap();
    let mut damaged = raw.to_vec();
    *damaged.last_mut().unwrap() ^= 1;
    let packet = |ms: u8, b: &[u8]| block(&[&[0x81, 0, ms, 0x80][..], b].concat());
    let s = open_mkv(&[
        &tracks(&entry(1, 2, b"A_EAC3", &[])),
        CLUSTER,
        b"\xe7\x80",
        &packet(0, &raw),
        &packet(32, &damaged),
        &packet(64, &raw),
    ]);
    let t = &s.tracks[0];
    assert_eq!(t.codec, codecs::EAC3);
    assert_eq!((t.sample_rate, t.channels), (Some(48000), Some(1)));
    assert_eq!(s.frames.len(), 3);
    for (i, f) in s.frames.iter().enumerate() {
        assert_eq!(f.is_corrupted, i == 1);
        if i == 1 {
            assert!(f.summary.contains("ac3.crc part="), "{}", f.summary);
            assert!(f.summary.contains("residue="));
        }
        if i != 1 {
            assert_eq!(f.kind, FrameKind::Audio);
            let unit = s.sub_units_of(f.id)[0];
            assert_eq!(s.source.slice(unit.byte_range.clone()).unwrap(), raw);
        }
    }
}

#[test]
fn multitrack_presentation_duration_spans_all_tracks() {
    // Track 1 (video) spans 100..=2100ms while Track 2 (audio) ends earlier at 500ms.
    // Global duration must span the full PTS extent across all tracks, not TrackId endpoints.
    let head = b"OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0";
    let video = entry(1, 1, b"V_MPEG4/ISO/AVC", &element(&[0x63, 0xa2], &avcc(2)));
    let audio = entry(2, 2, b"A_OPUS", &element(&[0x63, 0xa2], head));
    let metadata = tracks(&[video, audio].concat());
    let key = block(b"\x81\0\0\x80\0\x04\x65\xb8\x4a\x80");
    let aud = block(b"\x82\x01\x90\x80\xf8\xff\xfe");
    let end = block(b"\x81\x07\xd0\x80\0\x04\x65\xb8\x4a\x80");
    let s = open_mkv(&[&metadata, CLUSTER, b"\xe7\x81\x64", &key, &aud, &end]);
    assert_eq!(s.summary.duration_ms, 2000);
}

#[test]
fn mjpeg_laces_do_not_share_end_markers_or_require_private_tables() {
    use crate::{EntityAnchor, inspect_lineage_node};
    let raw = include_bytes!("../../../../../codec/jpeg/tests/data/progressive_420.jpg").as_slice();
    let compressed = element(&[0x62, 0x40], b"\x50\x34\x88\x42\x54\x81\x03\x42\x55\x81!");
    let transformed = element(&[0x6d, 0x80], &compressed);
    let tracks = tracks(
        &[
            entry(1, 1, b"V_MJPEG", &[]),
            entry(2, 1, b"V_MJPEG", &transformed),
            entry(3, 1, b"V_JPEG2000", &[]),
            entry(4, 2, b"V_MJPEG", &[]),
        ]
        .concat(),
    );
    let mut damaged = raw.to_vec();
    damaged.truncate(damaged.len() - 2);
    damaged.extend([0, 0]);
    // Two equal laces. The first image has no EOI. There is no sync hint.
    let pair = block(&[&b"\x81\0\0\x04\x01"[..], &damaged, raw].concat());
    let s = open_mkv(&[&tracks, CLUSTER, b"\xe7\x80", &pair]);
    assert_eq!(s.tracks[0].codec, codecs::MJPEG);
    assert!(s.tracks[0].decoder_config.is_none());
    let caps = s.track_capabilities(s.tracks[0].id).unwrap();
    assert!(caps.indexed && caps.demux_supported && caps.syntax_inspectable);
    assert!(caps.preview_compatible && caps.reason.is_none(), "{caps:?}");
    for t in &s.tracks[1..] {
        assert!(t.codec.id().is_none());
        assert!(!s.track_capabilities(t.id).unwrap().syntax_inspectable);
    }
    assert_eq!(s.frames.len(), 2);
    assert_eq!(s.frames[0].packet_ids, s.frames[1].packet_ids);
    assert_eq!(
        s.frames[0].payload_range.end,
        s.frames[1].payload_range.start
    );
    for (i, bytes) in [damaged.as_slice(), raw].into_iter().enumerate() {
        let f = &s.frames[i];
        assert_eq!(f.is_corrupted, i == 0);
        let units = s.sub_units_of(f.id);
        assert_eq!(units.len(), 1);
        let u = units[0];
        assert_eq!(u.inspect_target, targets::JPEG_IMAGE);
        assert_eq!(s.source.slice(u.byte_range.clone()).unwrap(), bytes);
        let stack = s.resolve_lineage(EntityAnchor::SubUnit(u.id));
        let inspect = inspect_lineage_node(&s, stack.active_node().unwrap()).unwrap();
        assert_eq!(inspect.error_message.is_some(), i == 0);
        assert_eq!(
            inspect
                .tree
                .find_by_path("segment[2].body.table[0].element[0].values")
                .unwrap()
                .span
                .byte_range(),
            25..26
        );
        assert_eq!(s.presentation().displays_for_record(f.id).count(), i);
    }
    assert_eq!(s.frames[1].kind, FrameKind::VideoKey);
    assert!(!s.frames[1].is_error_propagated);
    assert!(
        !s.diagnostics
            .iter()
            .any(|d| d.code == "MISSING_DECODER_CONFIG")
    );
}
