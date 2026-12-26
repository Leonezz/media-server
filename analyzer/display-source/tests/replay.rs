use analyzer_core::{FrameId, FrameKind};
use analyzer_display_source::{Description, Request, RequiredOutput};
use analyzer_inputs::Inputs;

mod support;
use support::{element, matroska_hevc, matroska_hevc_with_tail, prores_samples};

#[test]
fn chunked_replay_shares_local_ranges_and_joins_only_split_samples() {
    use analyzer_core::ByteSource;
    use analyzer_inputs::MovieInventory;

    let raw = include_bytes!("support/contradict.mp4").as_slice();
    let mut session = Inputs::from_bytes("clip.mp4", raw.into(), None).unwrap();
    let id = FrameId(1);
    let entry = session.mp4_description(id).unwrap().range.clone();
    let config = session.frames[0].payload_range.clone();
    let sample = session.frames[1].payload_range.clone();
    // One extra chunk makes a contiguous view require copying the whole capture.
    session.source = ByteSource::from_chunks("clip", vec![raw.into(), vec![0; 4096].into()]);
    let request = Request::new(&session, id).unwrap();
    let Description::Iso(header) = request.description() else {
        panic!()
    };
    assert_eq!(header.as_ptr(), raw[entry.clone()].as_ptr());
    assert_eq!(
        request.h26x_420().unwrap().initialization.as_ptr(),
        raw[config.clone()].as_ptr()
    );
    let planned = request.plan(None, &mut || false).unwrap();
    assert_eq!(
        planned.samples[0].bytes.as_ptr(),
        raw[sample.clone()].as_ptr()
    );

    for split in [config.start + 1, sample.start + 1] {
        session.source =
            ByteSource::from_chunks("clip", vec![raw[..split].into(), raw[split..].into()]);
        let request = Request::new(&session, id).unwrap();
        let Description::Iso(header) = request.description() else {
            panic!()
        };
        assert_eq!(&header[..], &raw[entry.clone()]);
        assert_eq!(
            request.h26x_420().unwrap().initialization,
            &raw[config.clone()]
        );
        let planned = request.plan(None, &mut || false).unwrap();
        assert_eq!(planned.samples[0].bytes, &raw[sample.clone()]);
    }
}

#[test]
fn replay_is_bound_to_the_source_revision_and_validated_before_submission() {
    let bytes = include_bytes!("../../decode/tests/vp9-422.mp4");
    let open = || Inputs::from_bytes("movie.mp4", bytes.as_slice().into(), None).unwrap();
    let mut s = open();
    let plan = |s: &analyzer_core::AnalysisSession, id, current| {
        let r = Request::new(s, FrameId(id))
            .unwrap()
            .plan(current, &mut || false)?;
        Some((
            r.position,
            r.resume,
            r.samples.iter().map(|x| x.id.0).collect::<Vec<_>>(),
        ))
    };
    let (first, warm, ids) = plan(&s, 1, None).unwrap();
    assert!(!warm);
    assert_eq!(ids, [1]);
    let (last, warm, ids) = plan(&s, 3, Some(first)).unwrap();
    assert!(warm);
    assert_eq!(ids, [2, 3]);
    assert!(!plan(&s, 2, Some(last)).unwrap().1);
    assert!(!plan(&open(), 3, Some(first)).unwrap().1);
    s.revision += 1;
    let (_, warm, ids) = plan(&s, 3, Some(first)).unwrap();
    assert!(!warm);
    assert_eq!(ids, [1, 2, 3]);
    let mut calls = 0;
    assert!(
        Request::new(&s, FrameId(3))
            .unwrap()
            .plan(None, &mut || {
                calls += 1;
                calls > 1
            })
            .is_none()
    );
    assert_eq!(calls, 2);
    s.frames[2].is_corrupted = true;
    assert!(plan(&s, 3, None).is_none());
    s.frames[2].is_corrupted = false;
    s.frames[2].payload_range = 0..usize::MAX;
    assert!(plan(&s, 3, None).is_none());
}

#[test]
fn only_intact_indexed_samples_are_eligible() {
    let bytes = include_bytes!("../../decode/tests/vp9-422.mp4");
    let mut session = Inputs::from_bytes("movie.mp4", bytes.as_slice().into(), None).unwrap();
    let key = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap()
        .id;
    let request = Request::new(&session, key).unwrap();
    assert_eq!(request.anchor(), key);
    let Description::Iso(entry) = request.description() else {
        panic!()
    };
    assert_eq!(&entry[4..8], b"vp09");
    assert!(Request::new(&session, FrameId(0)).is_none());
    session.frames[key.0 as usize].is_error_propagated = true;
    assert!(Request::new(&session, key).is_none());
    let ivf = include_bytes!("../../decode/tests/vp8.ivf");
    let session = Inputs::from_bytes("movie.ivf", ivf.as_slice().into(), None).unwrap();
    assert!(Request::new(&session, FrameId(0)).is_none());
}

// Same source codes as the native preview suite. The MP4 sample
// description says PQ but the active SPS identifies HLG.
#[test]
fn display_uses_the_indexed_signal_even_when_the_container_disagrees() {
    let session = Inputs::from_bytes(
        "movie.mp4",
        include_bytes!("support/contradict.mp4").as_slice().into(),
        None,
    )
    .unwrap();
    let request = Request::new(&session, FrameId(1)).unwrap();
    let color = request.color();
    assert_eq!(
        color.mapping(),
        analyzer_playback::DisplayMapping::Bt2020Hlg
    );
    assert_eq!(color.container().unwrap().transfer, Some(16));
    assert!(color.conflicting());
}

#[test]
fn a_foreign_layer_in_the_submitted_sample_requires_native_replay() {
    use analyzer_inputs::DecoderParameters;

    let session = matroska_hevc_with_tail(&[0, 0, 0, 3, 0x26, 9, 0x80]);
    let first = FrameId(1);
    let params = session.hevc_decoder_parameters(first).unwrap();
    assert!(params.single_layer_configuration);
    assert!(!session.hevc_single_layer_sample(first));
    let request = Request::new(&session, first).unwrap();
    assert!(request.plan(None, &mut || false).is_none());
    let after = FrameId(3);
    assert!(session.hevc_single_layer_sample(after));
    assert!(
        Request::new(&session, after)
            .unwrap()
            .plan(None, &mut || false)
            .is_some()
    );
}

#[test]
fn matroska_keeps_container_color_and_restarts_at_a_codec_state_record() {
    let session = matroska_hevc();
    assert_eq!(session.decode_time_us(FrameId(1)), None);
    assert_eq!(session.presentation_time_us(FrameId(1)), Some(5_000));
    let color = analyzer_inputs::ingest::video_color(&session, FrameId(1)).unwrap();
    assert_eq!(color, analyzer_core::VideoColor::new(9, 16, 9, false));
    let request = Request::new(&session, FrameId(1)).unwrap();
    assert!(request.color().conflicting());
    assert_eq!(
        request.color().mapping(),
        analyzer_playback::DisplayMapping::Bt2020Hlg
    );
    let first = request.plan(None, &mut || false).unwrap();
    assert_eq!(first.samples[0].pts, 5_000_000);
    assert_eq!(first.samples[0].dts, None);
    let after = Request::new(&session, FrameId(3))
        .unwrap()
        .plan(Some(first.position), &mut || false)
        .unwrap();
    assert!(!after.resume);
    assert_eq!(after.samples.len(), 1);
    assert_eq!(after.samples[0].pts, 45_000_000);
}

#[test]
fn webm_uses_the_vp9_restart_header_instead_of_reading_private_features_as_vpcc() {
    for (ivf, profile, depth) in [
        (
            include_bytes!("../../decode/tests/vp9.ivf").as_slice(),
            0,
            8,
        ),
        (
            include_bytes!("../../decode/tests/vp9-10.ivf").as_slice(),
            2,
            10,
        ),
    ] {
        let len = u32::from_le_bytes(ivf[32..36].try_into().unwrap()) as usize;
        let key = &ivf[44..44 + len];
        let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
        entry.extend(element(&[0x86], b"V_VP9"));
        entry.extend(element(&[0x63, 0xa2], &[1, 1, profile, 3, 1, depth]));
        entry.extend(element(&[0xe0], b"\xb0\x81\x42\xba\x81\x32"));
        let mut data = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67\xff".to_vec();
        data.extend(element(
            &[0x16, 0x54, 0xae, 0x6b],
            &element(&[0xae], &entry),
        ));
        data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
        for time in [0, 40] {
            data.extend(element(
                &[0xa3],
                &[&[0x81, 0, time, 0x80][..], key].concat(),
            ));
        }
        let s = Inputs::from_bytes("clip.webm", data.into(), None).unwrap();
        let keys: Vec<_> = s
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::VideoKey)
            .map(|f| f.id)
            .collect();
        assert_eq!(keys.len(), 2);
        let request = Request::new(&s, keys[0]).expect("VP9 restart");
        assert_eq!(&request.format(), b"vp09");
        let Description::Private {
            atom,
            data,
            width,
            height,
            ..
        } = request.description()
        else {
            panic!("expected vp09 configuration");
        };
        assert_eq!((*atom, *width, *height), ("vpcC", 66, 50));
        assert_eq!(data.len(), 12);
        assert_eq!(&data[..5], &[1, 0, 0, 0, profile]);
        assert_eq!(data[6] >> 4, depth);
        let first = request.plan(None, &mut || false).unwrap();
        let next = Request::new(&s, keys[1])
            .unwrap()
            .plan(Some(first.position), &mut || false)
            .unwrap();
        assert!(!next.resume);
        assert_eq!(next.samples[0].bytes, key);
    }
}

#[test]
fn an_unsupported_matrix_is_a_per_picture_limit_not_a_device_failure() {
    let s = support::prores_with_matrix(b"ap4h", 160, 10);
    assert_eq!(
        analyzer_inputs::indexed_video_color(&s, FrameId(0))
            .unwrap()
            .matrix,
        Some(10)
    );
    assert!(Request::new(&s, FrameId(0)).is_none());
    assert!(Request::new(&s, FrameId(1)).is_some());
}

#[test]
fn prores_replay_preserves_stored_bytes_and_reopens_for_alpha() {
    let s = prores_samples(b"ap4h", 160);
    let request = |id| Request::new(&s, FrameId(id)).unwrap();
    assert_eq!(
        request(0).required_output(),
        RequiredOutput::Yuv444([160, 160])
    );
    assert_eq!(
        request(2).required_output(),
        RequiredOutput::Yuva444([160, 160])
    );
    let first = request(0).plan(None, &mut || false).unwrap();
    let next = request(1)
        .plan(Some(first.position), &mut || false)
        .unwrap();
    assert!(next.resume);
    let alpha = request(2).plan(Some(next.position), &mut || false).unwrap();
    assert!(!alpha.resume);
    assert_eq!(alpha.samples.len(), 1);
    let body = &first.samples[0];
    assert_eq!(body.bytes, &next.samples[0].bytes[8..]);
    assert_eq!(body.prefix.unwrap(), next.samples[0].bytes[..8]);
    assert_eq!(next.samples[0].prefix, None);
    assert_eq!(
        body.bytes,
        s.source.slice(s.frames[0].payload_range.clone()).unwrap()
    );
    assert!(Request::new(&prores_samples(b"apcn", 160), FrameId(0)).is_none());
    assert!(Request::new(&prores_samples(b"ap4h", 161), FrameId(0)).is_none());
}

#[test]
fn the_portable_420_description_uses_the_bound_parameter_bytes() {
    let mp4 = Inputs::from_bytes(
        "clip.mp4",
        include_bytes!("support/contradict.mp4").as_slice().into(),
        None,
    )
    .unwrap();
    let mkv = matroska_hevc();
    let a = Request::new(&mp4, FrameId(1)).unwrap().h26x_420().unwrap();
    let b = Request::new(&mkv, FrameId(1)).unwrap().h26x_420().unwrap();
    assert_eq!(a, b);
    assert_eq!(a.depth, 10);
    assert_eq!(
        a.initialization,
        mp4.source
            .slice(mp4.frames[0].payload_range.clone())
            .unwrap()
    );
    assert_eq!(
        a.initialization,
        mkv.source
            .slice(mkv.frames[0].payload_range.clone())
            .unwrap()
    );
    let vp9 = Inputs::from_bytes(
        "clip.mp4",
        include_bytes!("../../decode/tests/vp9-422.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap();
    assert!(Request::new(&vp9, FrameId(1)).unwrap().h26x_420().is_none());
}

#[test]
fn an_avc_sample_marked_as_a_key_still_needs_its_earlier_references() {
    use analyzer_core::presentation::Restart;
    use analyzer_inputs::MatroskaSession;

    // Store the IDR, P and B pictures in decode order. Intentionally mark
    // the P picture as a second random access point in its SimpleBlock.
    let raw = include_bytes!("../../decode/tests/avc_cabac.h264");
    let avcc = [
        &[1, 0x4d, 0x40, 10, 0xff, 0xe1, 0, 21][..],
        &raw[4..25],
        &[1, 0, 5],
        &raw[29..34],
    ]
    .concat();
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], b"V_MPEG4/ISO/AVC"));
    entry.extend(element(&[0x63, 0xa2], &avcc));
    entry.extend(element(&[0xe0], b"\xb0\x81\x3e\xba\x81\x2e"));
    let mut bytes = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".to_vec();
    bytes.extend(element(
        &[0x16, 0x54, 0xae, 0x6b],
        &element(&[0xae], &entry),
    ));
    bytes.extend(b"\x1f\x43\xb6\x75\xff\xe7\x80");
    for (pts, flags, nal) in [
        (0, 0x80, &raw[37..62]),
        (80, 0x80, &raw[66..88]),
        (40, 0, &raw[92..]),
    ] {
        let mut block = vec![0x81, 0, pts, flags];
        block.extend((nal.len() as u32).to_be_bytes());
        block.extend_from_slice(nal);
        bytes.extend(element(&[0xa3], &block));
    }
    let session = Inputs::from_bytes("flags.mkv", bytes.into(), None).unwrap();
    let [idr, p, b] = [1, 2, 3].map(FrameId);
    let picture = session.picture_references(p).unwrap();
    assert_eq!(picture.missing_slot_count(), 0);
    assert!(picture.slots().any(|r| *r == Some(idr)));
    assert!(session.matroska_sample(p).unwrap().keyframe);
    assert_eq!(session.frame(p).unwrap().kind, FrameKind::VideoKey);
    let request = Request::new(&session, p).unwrap();
    let cold = request.plan(None, &mut || false).unwrap();
    assert_eq!(
        cold.samples.iter().map(|s| s.id).collect::<Vec<_>>(),
        [idr, p]
    );
    assert_eq!(session.presentation().restart(p), Restart::Dependent);
    assert_eq!(session.nearest_restart_before(b), Some(idr));
    let warm = Request::new(&session, b)
        .unwrap()
        .plan(Some(cold.position), &mut || false)
        .unwrap();
    assert!(warm.resume);
    assert_eq!(warm.samples.len(), 1);
    assert_eq!(warm.samples[0].id, b);
}

#[test]
fn cold_hevc_prefetch_counts_skipped_leading_pictures_against_the_record_limit() {
    use analyzer_playback::MAX_ANALYSIS_RECORDS;

    // 1,032 grey 64x64 frames at 25 fps. x265 ultrafast, keyint=516,
    // open-gop=1, scenecut=0, bframes=3, b-adapt=0, ctu=32, info=0.
    let raw = include_bytes!("support/open-gop.mkv");
    let s = Inputs::from_bytes("open.mkv", raw.as_slice().into(), None).unwrap();
    let cra = s
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .nth(1)
        .unwrap()
        .id;
    let last = FrameId(cra.0 + MAX_ANALYSIS_RECORDS as u32 - 1);
    let next = FrameId(last.0 + 1);
    let target = Request::new(&s, last).unwrap();
    assert_eq!(target.anchor(), cra);
    let cold = target.plan(None, &mut || false).unwrap();
    assert_eq!(cold.samples.len(), MAX_ANALYSIS_RECORDS - 3);
    assert_eq!(cold.samples[0].id, cra);
    assert_eq!(cold.samples[1].id, FrameId(cra.0 + 4));
    let later = Request::new(&s, next).unwrap();
    assert!(later.plan(None, &mut || false).is_none());
    assert!(
        later
            .plan(Some(cold.position), &mut || false)
            .unwrap()
            .resume
    );
    for end in [last, FrameId(last.0 - 1)] {
        let batch = Request::new(&s, end)
            .unwrap()
            .batch(11, &mut || false)
            .unwrap();
        assert_eq!(batch.last().unwrap().id, last);
        assert_eq!(batch.len(), MAX_ANALYSIS_RECORDS - 3);
    }
}

#[test]
fn prefetch_keeps_the_replay_prefix_and_stops_before_an_ineligible_sample() {
    let mut session = Inputs::from_bytes(
        "movie.mp4",
        include_bytes!("../../decode/tests/vp9-422.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap();
    let ids = |s: &analyzer_core::AnalysisSession, id, following| {
        Some(
            Request::new(s, FrameId(id))?
                .batch(following, &mut || false)?
                .into_iter()
                .map(|unit| unit.id.0)
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(ids(&session, 1, 0).unwrap(), [1]);
    assert_eq!(ids(&session, 1, 2).unwrap(), [1, 2, 3]);
    assert_eq!(ids(&session, 2, 1).unwrap(), [1, 2, 3]);
    let mut polls = 0;
    assert!(
        Request::new(&session, FrameId(1))
            .unwrap()
            .batch(2, &mut || {
                polls += 1;
                polls > 2
            })
            .is_none()
    );
    session.frames[2].is_corrupted = true;
    assert_eq!(ids(&session, 1, usize::MAX).unwrap(), [1]);
    assert!(ids(&session, 3, 1).is_none());
    let mkv = matroska_hevc();
    assert_eq!(ids(&mkv, 1, usize::MAX).unwrap(), [1]);
    assert_eq!(ids(&mkv, 3, usize::MAX).unwrap(), [3]);
}

#[test]
fn a_device_failure_defers_only_the_same_replay_configuration() {
    use analyzer_display_source::ReplayCooldown;
    use std::time::{Duration, Instant};

    let mut session = matroska_hevc();
    let key = |s: &analyzer_core::AnalysisSession, id| Request::new(s, FrameId(id)).unwrap().key();
    let first = key(&session, 1);
    let now = Instant::now();
    let mut cooldown = ReplayCooldown::default();
    assert!(!cooldown.blocked(first, now));
    cooldown.failed(first, now);
    assert!(cooldown.blocked(first, now));
    assert!(!cooldown.blocked(first, now + Duration::from_secs(5)));
    assert!(!cooldown.blocked(key(&session, 3), now));
    assert!(!cooldown.blocked(key(&matroska_hevc(), 1), now));
    session.revision += 1;
    assert!(!cooldown.blocked(key(&session, 1), now));
    let other = key(&session, 1);
    cooldown.failed(other, now);
    assert!(cooldown.blocked(first, now));
    cooldown.succeeded(other);
    assert!(!cooldown.blocked(other, now));
    assert!(cooldown.blocked(first, now));
    cooldown.succeeded(first);
    assert!(!cooldown.blocked(first, now));
}

#[test]
fn split_fields_require_native_weaving_and_have_no_second_display() {
    for (name, data, expected) in [
        (
            "fields.mp4",
            include_bytes!("../../decode/tests/paff-samples.mp4").as_slice(),
            7,
        ),
        (
            "fields.mkv",
            include_bytes!("../../decode/tests/paff-samples.mkv").as_slice(),
            1,
        ),
    ] {
        let s = Inputs::from_bytes(name, data.into(), None).unwrap();
        let mut pairs = 0;
        let mut continuations = 0;
        for f in s
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        {
            if let Some(picture) = s.picture_references(f.id) {
                if !picture.field_pair() {
                    continue;
                }
                pairs += 1;
                assert!(
                    Request::new(&s, f.id)
                        .and_then(|r| r.plan(None, &mut || false))
                        .is_none()
                );
            } else {
                continuations += 1;
                assert_eq!(s.presentation().has_display(f.id), Some(false));
                assert!(Request::new(&s, f.id).is_none());
            }
        }
        assert_eq!((pairs, continuations), (expected, expected));
    }
}

#[test]
fn hevc_field_sequence_is_not_a_whole_hardware_surface() {
    for bytes in [
        include_bytes!("../../decode/tests/field-tff.mp4").as_slice(),
        include_bytes!("../../decode/tests/field-bff.mp4").as_slice(),
    ] {
        let session = Inputs::from_bytes("fields.mp4", bytes.into(), None).unwrap();
        let mut count = 0;
        for frame in session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        {
            let picture = session.picture_references(frame.id).unwrap();
            assert!(picture.timing().unwrap().field_sequence);
            assert!(Request::new(&session, frame.id).is_none());
            count += 1;
        }
        assert_eq!(count, 12);
    }
}

#[test]
fn hevc_reference_only_picture_forces_native_replay_of_its_dependents() {
    let s = Inputs::from_bytes(
        "hidden.mp4",
        include_bytes!("../../decode/tests/weighted-hidden.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap();
    assert!(
        Request::new(&s, FrameId(1))
            .unwrap()
            .plan(None, &mut || false)
            .is_some()
    );
    assert!(
        s.picture_references(FrameId(2))
            .unwrap()
            .output_suppressed()
    );
    assert!(Request::new(&s, FrameId(2)).is_none());
    // This surface API cannot express a submitted reference without output.
    let trailing = Request::new(&s, FrameId(3)).unwrap();
    assert!(trailing.plan(None, &mut || false).is_none());
}
