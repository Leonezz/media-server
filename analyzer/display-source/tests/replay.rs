use analyzer_core::{FrameId, FrameKind};
use analyzer_display_source::{Description, FrameProfile, Request, RequiredOutput};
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

fn ivf_frames(ivf: &'static [u8]) -> Vec<&'static [u8]> {
    let session = Inputs::from_bytes("ref.ivf", ivf.into(), None).unwrap();
    session
        .frames
        .iter()
        .map(|f| &ivf[f.payload_range.clone()])
        .collect()
}

fn webm(
    codec: &[u8],
    [w, h]: [u8; 2],
    private: &[u8],
    packets: &[&[u8]],
) -> analyzer_core::AnalysisSession {
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], codec));
    if !private.is_empty() {
        entry.extend(element(&[0x63, 0xa2], private));
    }
    entry.extend(element(&[0xe0], &[0xb0, 0x81, w, 0xba, 0x81, h]));
    let mut data = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67\xff".to_vec();
    data.extend(element(b"\x16\x54\xae\x6b", &element(&[0xae], &entry)));
    data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
    for (i, packet) in packets.iter().enumerate() {
        let [hi, lo] = i16::try_from(i).unwrap().to_be_bytes();
        let flags = if i == 0 || *packet == packets[0] {
            0x80
        } else {
            0
        };
        data.extend(element(
            &[0xa3],
            &[&[0x81, hi, lo, flags][..], *packet].concat(),
        ));
    }
    Inputs::from_bytes("clip.webm", data.into(), None).unwrap()
}

#[test]
fn vp8_replay_keeps_a_hidden_update_and_validates_the_restart() {
    let p = ivf_frames(include_bytes!("../../decode/tests/vp8.ivf"));
    let mut hidden = p[1].to_vec();
    hidden[0] &= !0x10;
    let s = webm(b"V_VP8", [50, 34], &[], &[p[0], &hidden, p[2], p[0]]);
    assert!(Request::new(&s, FrameId(1)).is_none());
    let request = Request::new(&s, FrameId(2)).unwrap();
    assert_eq!(&request.format(), b"vp08");
    assert_eq!(request.anchor(), FrameId(0));
    let (layout, frames) = request.framed_batch_420(7, &mut || false).unwrap();
    assert_eq!(layout.profile, FrameProfile::Vp8);
    assert_eq!(layout.size, [50, 34]);
    assert_eq!(frames.len(), 3);
    assert!(frames[0].display.is_some() && frames[1].display.is_none());
    assert_eq!(&frames[1].sample.bytes[..], &hidden);
    assert_eq!(frames[2].sample.id, FrameId(2));
    let wrong = webm(b"V_VP8", [51, 34], &[], &[p[0]]);
    assert!(Request::new(&wrong, FrameId(0)).is_none());
    let mut scaled = p[0].to_vec();
    scaled[7] |= 0x40;
    let zoom = webm(b"V_VP8", [50, 34], &[], &[&scaled]);
    assert!(Request::new(&zoom, FrameId(0)).is_none());
}

#[test]
fn vp9_uses_frame_boundaries_and_redisplay_clocks_without_the_superframe_index() {
    let p = ivf_frames(include_bytes!("../../decode/tests/vp9-refs.ivf"));
    let s = webm(b"V_VP9", [128, 98], &[], &p[..5]);
    let request = Request::new(&s, FrameId(4)).unwrap();
    let (layout, frames) = request.framed_batch_420(0, &mut || false).unwrap();
    assert_eq!(layout.profile, FrameProfile::Vp9Profile0);
    assert_eq!(frames.len(), 6);
    let [hidden, shown] = &frames[1..3] else {
        unreachable!()
    };
    assert_eq!(hidden.sample.id, FrameId(1));
    assert_eq!(shown.sample.id, hidden.sample.id);
    assert!(hidden.display.is_none() && shown.display.is_some());
    let payload = [hidden.sample.bytes.as_ref(), shown.sample.bytes.as_ref()].concat();
    assert_eq!(&payload, &p[1][..p[1].len() - 6]);
    let last = frames.last().unwrap();
    assert_eq!(last.sample.bytes.as_ref(), p[4]);
    assert_eq!(last.sample.pts, 4_000_000);
    let index = s.presentation();
    let event = index.display(last.display.unwrap()).unwrap();
    let producer = index.picture(event.target.unwrap()).unwrap().producer;
    assert_ne!(index.action(producer).unwrap().record, last.sample.id);
    assert!(request.framed_batch_420(0, &mut || true).is_none());
}

#[test]
fn vp9_refuses_ambiguous_preroll_and_excess_submissions_before_opening_a_device() {
    let p = ivf_frames(include_bytes!("../../decode/tests/vp9-refs.ivf"));
    let twice = [0x88, 0x89, 0xc1, 1, 1, 0xc1];
    let s = webm(b"V_VP9", [128, 98], &[], &[p[0], &twice, &[0x88]]);
    assert!(Request::new(&s, FrameId(1)).is_none());
    let target = Request::new(&s, FrameId(2)).unwrap();
    assert!(target.framed_batch_420(0, &mut || false).is_none());

    let count = analyzer_playback::MAX_ANALYSIS_RECORDS / 2;
    let mut packets = vec![p[1]; count];
    packets[0] = p[0];
    packets.push(&[0x88]);
    packets.push(&[0x88]);
    let s = webm(b"V_VP9", [128, 98], &[], &packets);
    let batch = |i| {
        Request::new(&s, FrameId(i))
            .unwrap()
            .framed_batch_420(0, &mut || false)
    };
    assert_eq!(
        batch(count as u32).unwrap().1.len(),
        analyzer_playback::MAX_ANALYSIS_RECORDS
    );
    assert!(batch(count as u32 + 1).is_none());
    // Preloading an extra record must not disqualify the requested one.
    let request = Request::new(&s, FrameId(count as u32)).unwrap();
    let (_, frames) = request.framed_batch_420(7, &mut || false).unwrap();
    assert_eq!(frames.len(), analyzer_playback::MAX_ANALYSIS_RECORDS);
    assert_eq!(frames.last().unwrap().sample.id, FrameId(count as u32));
}

#[test]
fn vp9_profiles_outside_the_semiplanar_contract_stay_native() {
    for (ivf, size) in [
        (
            include_bytes!("../../decode/tests/vp9-p1.ivf").as_slice(),
            [34, 26],
        ),
        (
            include_bytes!("../../decode/tests/vp9-12.ivf").as_slice(),
            [66, 50],
        ),
    ] {
        let p = ivf_frames(ivf);
        let s = webm(b"V_VP9", size, &[], &p[..1]);
        let request = Request::new(&s, FrameId(0)).unwrap();
        assert!(request.framed_batch_420(0, &mut || false).is_none());
    }
}

#[test]
fn av1_cold_seek_inserts_only_sequence_obus_in_their_temporal_unit() {
    // The IVF key begins with a temporal delimiter and a twelve-byte
    // sequence OBU. Fixed av1C fields were independently muxed by FFmpeg.
    for (ivf, size, flags, profile) in [
        (
            include_bytes!("../../decode/tests/av1.ivf").as_slice(),
            [66, 50],
            0x0c,
            FrameProfile::Av1Main8,
        ),
        (
            include_bytes!("../../decode/tests/av1-10.ivf").as_slice(),
            [80, 64],
            0x4c,
            FrameProfile::Av1Main10,
        ),
    ] {
        let p = ivf_frames(ivf);
        let key = p[0];
        assert_eq!(&key[..4], &[0x12, 0, 0x0a, 10]);
        let init = [&[0x81, 0, flags, 0][..], &key[2..14]].concat();
        let stripped = [&key[..2], &key[14..]].concat();
        for (sample, expected) in [(key, key), (&key[14..], &key[2..]), (&stripped, key)] {
            let s = webm(b"V_AV1", size, &init, &[sample, p[1]]);
            let id = s.frames.last().unwrap().id;
            let request = Request::new(&s, id).unwrap();
            let (layout, frames) = request.framed_batch_420(0, &mut || false).unwrap();
            assert_eq!(layout.profile, profile);
            assert_eq!(layout.size, size.map(u32::from));
            assert_eq!(frames.len(), 2);
            assert_eq!(frames[0].sample.bytes.as_ref(), expected);
            assert_eq!(frames[1].sample.bytes.as_ref(), p[1]);
        }
    }
}

#[test]
fn av1_never_submits_unindexed_actions_from_the_configuration() {
    let p = ivf_frames(include_bytes!("../../decode/tests/av1.ivf"));
    let key = p[0];
    // A second temporal delimiter has no place inside this frame unit.
    for other in [&key[..2], &key[14..]] {
        let init = [&[0x81, 0, 0x0c, 0][..], &key[2..14], other].concat();
        let s = webm(b"V_AV1", [66, 50], &init, &[&key[14..], p[1]]);
        let id = s.frames.last().unwrap().id;
        let request = Request::new(&s, id).unwrap();
        assert!(request.framed_batch_420(0, &mut || false).is_none());
    }
}

#[test]
fn av1_render_size_is_checked_at_the_producer_before_submission() {
    let p = ivf_frames(include_bytes!("../../decode/tests/av1.ivf"));
    let mut key = p[0].to_vec();
    // FFmpeg trace_headers locates render_and_frame_size_different at
    // bit 39 of this frame OBU. Insert a 132x100 render region at bit 40.
    assert_eq!(&key[14..19], &[0x32, 0xf8, 3, 0x14, 0]);
    key[15] += 4;
    key[18] = 1;
    key.splice(19..19, [0, 131, 0, 99]);
    let init = [&[0x81, 0, 0x0c, 0][..], &key[2..14]].concat();
    let s = webm(b"V_AV1", [66, 50], &init, &[&key]);
    let id = s.frames.last().unwrap().id;
    let picture = s
        .presentation()
        .actions_for_record(id)
        .find_map(|a| {
            if let analyzer_core::presentation::ActionKind::Reconstruct(id) = a.kind {
                Some(id)
            } else {
                None
            }
        })
        .unwrap();
    let size = analyzer_inputs::ingest::av1::picture_size(&s, picture).unwrap();
    assert_eq!(size.decoded, [66, 50]);
    assert_eq!(size.render, [132, 100]);
    let request = Request::new(&s, id).unwrap();
    assert!(request.framed_batch_420(0, &mut || false).is_none());
}

#[test]
fn av1_keeps_tiles_hidden_pictures_and_show_existing_in_decode_order() {
    let p = ivf_frames(include_bytes!("../../decode/tests/av1-ref.ivf"));
    let init = [&[0x81, 0, 0x0c, 0][..], &p[0][2..14]].concat();
    let s = webm(b"V_AV1", [128, 96], &init, &p[..3]);
    let id = s.frames.last().unwrap().id;
    let (_, frames) = Request::new(&s, id)
        .unwrap()
        .framed_batch_420(0, &mut || false)
        .unwrap();
    assert!(frames.iter().any(|f| f.display.is_none()));
    assert_eq!(frames.iter().filter(|f| f.display.is_some()).count(), 3);
    let bytes = frames
        .iter()
        .flat_map(|f| f.sample.bytes.iter().copied())
        .collect::<Vec<_>>();
    assert_eq!(bytes, p[..3].concat());
    let last = frames.last().unwrap();
    assert_eq!(last.sample.id, id);
    let graph = s.presentation();
    let trigger = graph.display(last.display.unwrap()).unwrap().trigger;
    assert!(matches!(
        graph.action(trigger).unwrap().kind,
        analyzer_core::presentation::ActionKind::ShowExisting { .. }
    ));
}

#[test]
fn av1_declines_unverified_grain_and_high_profile_outputs() {
    for (ivf, size, fields) in [
        (
            include_bytes!("../../decode/tests/av1-grain.ivf").as_slice(),
            [96, 80],
            [0x81, 0, 0x0c, 0],
        ),
        (
            include_bytes!("../../decode/tests/av1-high.ivf").as_slice(),
            [34, 26],
            [0x81, 0x20, 0, 0],
        ),
    ] {
        let p = ivf_frames(ivf);
        let init = [&fields[..], &p[0][2..14]].concat();
        let s = webm(b"V_AV1", size, &init, &p[..1]);
        let id = s.frames.last().unwrap().id;
        assert!(
            Request::new(&s, id)
                .unwrap()
                .framed_batch_420(0, &mut || false)
                .is_none()
        );
    }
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
        let key = ivf_frames(ivf)[0];
        let s = webm(
            b"V_VP9",
            [66, 50],
            &[1, 1, profile, 3, 1, depth],
            &[key, key],
        );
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
        let (layout, frames) = request.framed_batch_420(7, &mut || false).unwrap();
        assert_eq!(layout.profile.depth(), depth);
        assert_eq!(frames.len(), 1);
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
