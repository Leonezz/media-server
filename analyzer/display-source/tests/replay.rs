use analyzer_core::{FrameId, FrameKind};
use analyzer_display_source::{Description, FrameProfile, FrameScan, Request, RequiredOutput};
use analyzer_inputs::Inputs;

mod support;
use support::{element, ivf_frames, matroska_hevc, matroska_hevc_with_tail, prores_samples, webm};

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
        request.h26x_layout().unwrap().initialization.as_ptr(),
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
            request.h26x_layout().unwrap().initialization,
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
    assert_eq!(
        request.required_output(),
        RequiredOutput::CodedYuv {
            size: [35, 29],
            sampling: analyzer_playback::PlaneLayout::Yuv422,
            depth: 8,
        }
    );
    assert!(request.framed_batch_420(0, &mut || false).is_none());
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
fn vp9_output_follows_the_indexed_picture_even_without_an_accessible_key_payload() {
    use analyzer_core::ByteSource;
    use analyzer_playback::PlaneLayout;

    for (ivf, size, depth, sampling) in [
        (
            include_bytes!("../../decode/tests/vp9.ivf").as_slice(),
            [66, 50],
            8,
            PlaneLayout::Yuv420,
        ),
        (
            include_bytes!("../../decode/tests/vp9-10.ivf").as_slice(),
            [66, 50],
            10,
            PlaneLayout::Yuv420,
        ),
        (
            include_bytes!("../../decode/tests/vp9-12.ivf").as_slice(),
            [66, 50],
            12,
            PlaneLayout::Yuv420,
        ),
    ] {
        let key = ivf_frames(ivf)[0];
        // show_existing_frame must repeat the producer's profile.
        let repeat = if depth == 8 { [0x88] } else { [0x98] };
        let mut session = webm(b"V_VP9", size, &[], &[key, &repeat]);
        session.source = ByteSource::from_bytes("unavailable", Default::default());
        let request = Request::new(&session, FrameId(1))
            .unwrap_or_else(|| panic!("missing {depth}-bit request"));
        assert_eq!(
            request.required_output(),
            RequiredOutput::CodedYuv {
                size: size.map(u16::from),
                sampling,
                depth,
            }
        );
        assert!(request.plan(None, &mut || false).is_none());
    }
}

#[test]
fn vp9_hidden_inter_sizes_gate_whole_and_split_replay_and_stop_only_optional_prefetch() {
    let key = [0x82, 0x49, 0x83, 0x42, 0x20, 0, 0xf0, 0, 0xf6, 0];
    // Slot 0 is replaced by a hidden inter picture with explicit dimensions.
    // The display trigger still points at the original 16x16 picture in slot 1.
    let stable = [0x84, 0x00, 0x20, 0x48, 0x00, 0x03, 0xc0, 0x03, 0xc0];
    let resized = [0x84, 0x00, 0x20, 0x48, 0x00, 0x07, 0xc0, 0x03, 0xc0];
    let render = [
        0x84, 0x00, 0x20, 0x48, 0x00, 0x03, 0xc0, 0x03, 0xe0, 0x03, 0xe0, 0x01, 0xe0,
    ];
    for (hidden, compatible) in [
        (&stable[..], true),
        (&resized[..], false),
        (&render[..], false),
    ] {
        let packet = [hidden, &[0x89, 0xc1, hidden.len() as u8, 1, 0xc1]].concat();
        let s = webm(b"V_VP9", [16, 16], &[], &[&key, &packet, &[0x88]]);
        let first = Request::new(&s, FrameId(0)).unwrap();
        let next = Request::new(&s, FrameId(1)).unwrap();
        assert_eq!(first.key(), next.key());
        let warm = first.plan(None, &mut || false).unwrap().position;
        assert_eq!(next.plan(None, &mut || false).is_some(), compatible);
        assert_eq!(next.plan(Some(warm), &mut || false).is_some(), compatible);
        assert_eq!(
            next.framed_batch_420(0, &mut || false).is_some(),
            compatible
        );
        assert_eq!(
            first.batch(1, &mut || false).unwrap().len(),
            if compatible { 2 } else { 1 }
        );
        assert_eq!(
            first.framed_batch_420(1, &mut || false).unwrap().1.len(),
            if compatible { 3 } else { 1 }
        );
        let updated = Request::new(&s, FrameId(2));
        if compatible {
            assert_eq!(updated.unwrap().key(), first.key());
        } else {
            assert!(updated.is_none_or(|r| r.plan(None, &mut || false).is_none()));
        }
    }
}

#[test]
fn vp9_hidden_intra_must_keep_depth_sampling_and_component_order() {
    use codec_vp9::{
        config::VpBitDepth,
        header::{Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind},
        superframe::pack_superframe,
    };
    // Slot 0 changes. The display repeats the original picture in slot 1,
    // so checking only the displayed format would miss the hidden update.
    for (ivf, size) in [
        (
            include_bytes!("../../decode/tests/vp9-p1.ivf").as_slice(),
            [34, 26],
        ),
        (
            include_bytes!("../../decode/tests/vp9-10.ivf").as_slice(),
            [66, 50],
        ),
    ] {
        let header = Vp9FrameHeader::inspect(ivf_frames(ivf)[0]).unwrap();
        let mut yuv = *header.intra_info().unwrap();
        yuv.color_config.color_space = Vp9ColorSpace::Bt709;
        yuv.color_config.color_range = Vp9ColorRange::FullSwing;
        let mut changed = yuv;
        let split = yuv.color_config.bit_depth == VpBitDepth::Bit10;
        if split {
            changed.color_config.bit_depth = VpBitDepth::Bit12;
        } else {
            changed.color_config.subsampling_x = true;
        }
        let encode = |kind| {
            Vp9FrameHeader {
                profile: header.profile,
                kind,
            }
            .encode_prefix_with_tail(&[])
            .unwrap()
        };
        let key = |info| {
            encode(Vp9FrameHeaderKind::KeyFrame {
                show_frame: true,
                error_resilient_mode: false,
                info,
            })
        };
        let packet = |info, slot| {
            let mut update = encode(Vp9FrameHeaderKind::IntraOnly {
                error_resilient_mode: false,
                refresh_frame_flags: 1,
                info,
            });
            // The frame reader also consumes context control below the
            // intra prefix. The sRGB header leaves fewer than four bits.
            update.push(0);
            let show = encode(Vp9FrameHeaderKind::ShowExistingFrame {
                frame_to_show_map_idx: slot,
            });
            pack_superframe(&[update.into(), show.into()]).unwrap()
        };
        let mut updates = vec![yuv, changed];
        if !split {
            let mut rgb = yuv;
            rgb.color_config.color_space = Vp9ColorSpace::Srgb;
            updates.push(rgb);
            // A non-GBR target does not make an sRGB startup record safe.
            let s = webm(b"V_VP9", size, &[], &[&key(rgb), &packet(yuv, 0)]);
            let next = Request::new(&s, FrameId(1)).unwrap();
            assert_eq!(next.anchor(), FrameId(0));
            assert!(next.plan(None, &mut || false).is_none());
        }
        for update in updates {
            let s = webm(b"V_VP9", size, &[], &[&key(yuv), &packet(update, 1)]);
            let first = Request::new(&s, FrameId(0)).unwrap();
            let next = Request::new(&s, FrameId(1)).unwrap();
            let warm = first.plan(None, &mut || false).unwrap().position;
            let compatible = update == yuv;
            assert_eq!(next.plan(None, &mut || false).is_some(), compatible);
            assert_eq!(next.plan(Some(warm), &mut || false).is_some(), compatible);
            assert_eq!(
                first.batch(1, &mut || false).unwrap().len(),
                if compatible { 2 } else { 1 }
            );
            if split {
                assert_eq!(
                    next.framed_batch_420(0, &mut || false).is_some(),
                    compatible
                );
                assert_eq!(
                    first.framed_batch_420(1, &mut || false).unwrap().1.len(),
                    if compatible { 3 } else { 1 }
                );
            }
        }
    }
}

#[test]
fn vp9_iso_start_checks_the_indexed_key_against_the_actual_vpcc() {
    use codec_vp9::{
        config::{VpBitDepth, VpChromaSubsampling, VpcCFullBox},
        header::{Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind},
    };
    use wire_codec::{WireDecode, WireEncode, cicp::CicpMatrixCoefficients};
    let id = FrameId(1);
    for (raw, split) in [
        (
            include_bytes!("../../decode/tests/pq-vp9.mp4").as_slice(),
            true,
        ),
        (
            include_bytes!("../../decode/tests/vp9-422.mp4").as_slice(),
            false,
        ),
    ] {
        let base = Inputs::from_bytes("vp9.mp4", raw.into(), None).unwrap();
        let config = base.frames[0].payload_range.clone();
        let sample = base.frames[1].payload_range.clone();
        let mut vpcc = VpcCFullBox::decode_exact(&raw[config.clone()]).unwrap();
        let mut bytes = raw.to_vec();
        if !split {
            // Make both declarations 4:4:4. An identity matrix is legal
            // in vpcC only with that sampling. The coded key stays YUV.
            let mut header = Vp9FrameHeader::inspect(&bytes[sample.clone()]).unwrap();
            let Vp9FrameHeaderKind::KeyFrame { ref mut info, .. } = header.kind else {
                panic!()
            };
            info.color_config.subsampling_x = false;
            info.color_config.subsampling_y = false;
            info.color_config.color_space = Vp9ColorSpace::Bt709;
            let prefix = header.encode_prefix_with_tail(&[]).unwrap();
            bytes[sample.start..][..prefix.len()].copy_from_slice(&prefix);
            vpcc.record.chroma_subsampling = VpChromaSubsampling::Yuv444;
        }
        for consistent in [true, false] {
            if !consistent {
                if split {
                    vpcc.record.bit_depth = VpBitDepth::Bit12;
                } else {
                    vpcc.record.matrix_coefficients = CicpMatrixCoefficients::Identity;
                }
            }
            bytes[config.clone()].copy_from_slice(&vpcc.encode_to_vec().unwrap());
            let session = Inputs::from_bytes("vp9.mp4", bytes.clone().into(), None).unwrap();
            let request = Request::new(&session, id).unwrap();
            assert_eq!(request.plan(None, &mut || false).is_some(), consistent);
            assert_eq!(
                request.framed_batch_420(0, &mut || false).is_some(),
                consistent && split
            );
        }
    }
}

#[test]
fn vp9_render_override_is_not_treated_as_an_unscaled_picture() {
    let key = [0x82, 0x49, 0x83, 0x42, 0x20, 0, 0xf0, 0, 0xf6, 0];
    let render = [
        0x86, 0x00, 0x40, 0x90, 0x00, 0x07, 0x80, 0x07, 0xc0, 0x07, 0xc0, 0x03, 0xc0, 0,
    ];
    let s = webm(b"V_VP9", [16, 16], &[], &[&key, &render, &[0x88]]);
    for id in [FrameId(1), FrameId(2)] {
        let picture = s
            .presentation()
            .displays_for_record(id)
            .next()
            .unwrap()
            .target
            .unwrap();
        let size = analyzer_inputs::indexed_vp9_picture(&s, picture)
            .unwrap()
            .size
            .unwrap();
        assert_eq!(size.coded.map(|v| v.get()), [16, 16]);
        assert_eq!(size.render.map(|v| v.get()), [32, 16]);
        assert!(Request::new(&s, id).is_none());
    }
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
fn vp9_profile_two_preserves_twelve_bits_without_admitting_444() {
    let p = ivf_frames(include_bytes!("../../decode/tests/vp9-12.ivf"));
    let s = webm(b"V_VP9", [66, 50], &[], &p[..1]);
    let request = Request::new(&s, FrameId(0)).unwrap();
    let (layout, frames) = request.framed_batch_420(0, &mut || false).unwrap();
    assert_eq!(layout.profile, FrameProfile::Vp9Profile2Twelve);
    assert_eq!(layout.profile.depth(), 12);
    assert_eq!(layout.size, [66, 50]);
    assert_eq!(frames[0].sample.bytes.as_ref(), p[0]);

    let p = ivf_frames(include_bytes!("../../decode/tests/vp9-p1.ivf"));
    let s = webm(b"V_VP9", [34, 26], &[], &p[..1]);
    let request = Request::new(&s, FrameId(0)).unwrap();
    assert!(request.framed_batch_420(0, &mut || false).is_none());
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
            assert_eq!(
                request.required_output(),
                RequiredOutput::CodedYuv {
                    size: size.map(u16::from),
                    sampling: analyzer_playback::PlaneLayout::Yuv420,
                    depth: profile.depth(),
                }
            );
            let whole = request.plan(None, &mut || false).unwrap();
            assert_eq!(whole.samples[0].bytes.as_ref(), sample);
            assert_eq!(whole.samples[1].bytes.as_ref(), p[1]);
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
        assert!(request.plan(None, &mut || false).is_none());
        assert!(request.framed_batch_420(0, &mut || false).is_none());
    }
}

#[test]
fn av1_rejects_mixed_sequence_records_before_any_backend_submission() {
    let p = ivf_frames(include_bytes!("../../decode/tests/av1.ivf"));
    let key = p[0];
    let sequence = &key[2..14];
    let init = [&[0x81, 0, 0x0c, 0][..], sequence].concat();
    let different = ivf_frames(include_bytes!("../../decode/tests/av1-10.ivf"));
    let other = &different[0][2..14];
    let trailing = [key, other].concat();
    let leading = [&key[..2], other, &key[2..]].concat();
    for sample in [trailing, leading] {
        let s = webm(b"V_AV1", [66, 50], &init, &[&sample]);
        let id = s.frames.last().unwrap().id;
        let request = Request::new(&s, id).unwrap();
        assert!(request.plan(None, &mut || false).is_none());
        assert!(request.framed_batch_420(0, &mut || false).is_none());
    }
    for (tail, accept) in [(other, false), (sequence, true)] {
        let delta = [p[1], tail].concat();
        let s = webm(b"V_AV1", [66, 50], &init, &[key, &delta]);
        let id = s.frames.last().unwrap().id;
        let request = Request::new(&s, id).unwrap();
        let key = Request::new(&s, request.anchor()).unwrap();
        let cursor = key.plan(None, &mut || false).unwrap().position;
        for from in [None, Some(cursor)] {
            assert_eq!(request.plan(from, &mut || false).is_some(), accept);
        }
        assert_eq!(request.framed_batch_420(0, &mut || false).is_some(), accept);
        let batch = key.batch(1, &mut || false).unwrap();
        assert_eq!(batch.len(), if accept { 2 } else { 1 });
    }
}

#[test]
fn av1_a_sequence_change_starts_cold_and_cannot_reuse_a_stale_prefix() {
    let p = ivf_frames(include_bytes!("../../decode/tests/av1.ivf"));
    let key = p[0];
    let init = [&[0x81, 0, 0x0c, 0][..], &key[2..14]].concat();
    // FFmpeg trace_headers: bit 88 of this sequence OBU is color_range.
    // The fixed av1C fields, maximum dimensions and subsampling stay equal.
    let mut next = key.to_vec();
    assert_eq!(next[13], 4);
    next[13] ^= 0x80;
    let s = webm(b"V_AV1", [66, 50], &init, &[key, &next, &next[14..]]);
    let ids: Vec<_> = s
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 3);
    let first = Request::new(&s, ids[0]).unwrap();
    let second = Request::new(&s, ids[1]).unwrap();
    let stripped = Request::new(&s, ids[2]).unwrap();
    assert_eq!(first.required_output(), second.required_output());
    assert_ne!(first.key(), second.key());
    let warm = first.plan(None, &mut || false).unwrap().position;
    let fresh = second.plan(Some(warm), &mut || false).unwrap();
    assert!(!fresh.resume);
    assert_eq!(fresh.samples.len(), 1);
    assert!(stripped.plan(None, &mut || false).is_none());
    assert!(stripped.framed_batch_420(0, &mut || false).is_none());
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
    assert!(Request::new(&s, id).is_none());
}

#[test]
fn av1_incompatible_hidden_update_stops_cold_warm_and_optional_replay() {
    use analyzer_core::presentation::ActionKind;

    let p = ivf_frames(include_bytes!("../../decode/tests/av1-ref.ivf"));
    let init = [&[0x81, 0, 0x0c, 0][..], &p[0][2..14]].concat();
    let mut record = p[1].to_vec();
    // FFmpeg trace_headers places render_and_frame_size_different at
    // bit 74 of the first hidden OBU. Only that picture requests 256x192.
    assert_eq!(&record[..5], &[0x12, 0, 0x32, 0xc7, 7]);
    assert_eq!(record[11], 0x11);
    record[3] += 4;
    record.splice(11..12, [0x20, 0x1f, 0xe0, 0x17, 0xf1]);

    let s = webm(b"V_AV1", [128, 96], &init, &[p[0], &record]);
    let id = s.frames.last().unwrap().id;
    let graph = s.presentation();
    let first = graph
        .actions_for_record(id)
        .find(|a| matches!(a.kind, ActionKind::Reconstruct(_)))
        .unwrap();
    let ActionKind::Reconstruct(hidden) = first.kind else {
        unreachable!()
    };
    assert!(first.display.is_none());
    let geometry = analyzer_inputs::ingest::av1::picture_size(&s, hidden).unwrap();
    assert_eq!(geometry.decoded, [128, 96]);
    assert_eq!(geometry.render, [256, 192]);
    let target = Request::new(&s, id).unwrap();
    let key = Request::new(&s, target.anchor()).unwrap();
    assert_eq!(key.key(), target.key());
    let prefix = key.plan(None, &mut || false).unwrap();
    assert!(target.plan(None, &mut || false).is_none());
    assert!(target.plan(Some(prefix.position), &mut || false).is_none());
    let batch = key.batch(1, &mut || false).unwrap();
    assert_eq!(batch.len(), 1);
    assert_eq!(batch[0].id, key.anchor());
}

#[test]
fn av1_keeps_tiles_hidden_pictures_and_show_existing_in_decode_order() {
    let p = ivf_frames(include_bytes!("../../decode/tests/av1-ref.ivf"));
    let init = [&[0x81, 0, 0x0c, 0][..], &p[0][2..14]].concat();
    let s = webm(b"V_AV1", [128, 96], &init, &p[..3]);
    let id = s.frames.last().unwrap().id;
    let request = Request::new(&s, id).unwrap();
    assert_eq!(
        request.required_output(),
        RequiredOutput::CodedYuv {
            size: [128, 96],
            sampling: analyzer_playback::PlaneLayout::Yuv420,
            depth: 8,
        }
    );
    let replay = request.plan(None, &mut || false).unwrap();
    assert_eq!(replay.samples.len(), 3);
    let (_, frames) = request.framed_batch_420(0, &mut || false).unwrap();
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
fn av1_split_frame_backend_declines_grain_and_high_profile_without_losing_the_grid() {
    for (ivf, size, fields, sampling) in [
        (
            include_bytes!("../../decode/tests/av1-grain.ivf").as_slice(),
            [96, 80],
            [0x81, 0, 0x0c, 0],
            analyzer_playback::PlaneLayout::Yuv420,
        ),
        (
            include_bytes!("../../decode/tests/av1-high.ivf").as_slice(),
            [34, 26],
            [0x81, 0x20, 0, 0],
            analyzer_playback::PlaneLayout::Yuv444,
        ),
    ] {
        let p = ivf_frames(ivf);
        let init = [&fields[..], &p[0][2..14]].concat();
        let s = webm(b"V_AV1", size, &init, &p[..1]);
        let id = s.frames.last().unwrap().id;
        let request = Request::new(&s, id).unwrap();
        assert_eq!(
            request.required_output(),
            RequiredOutput::CodedYuv {
                size: size.map(u16::from),
                sampling,
                depth: 8,
            }
        );
        assert!(request.plan(None, &mut || false).is_some());
        let mut visits = 0;
        assert!(
            request
                .framed_batch_420(7, &mut || {
                    visits += 1;
                    false
                })
                .is_none()
        );
        assert_eq!(visits, 0, "decline before walking the sample range");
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
fn a_vp9_alpha_track_never_submits_only_the_base_picture() {
    let ivf = include_bytes!("../../decode/tests/vp9.ivf");
    let len = u32::from_le_bytes(ivf[32..36].try_into().unwrap()) as usize;
    let key = &ivf[44..44 + len];
    for mode in [0, 1, 2] {
        let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\x86\x85V_VP9".to_vec();
        entry.extend(element(
            &[0xe0],
            &[0xb0, 0x81, 66, 0xba, 0x81, 50, 0x53, 0xc0, 0x81, mode],
        ));
        let mut data = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm\x18\x53\x80\x67\xff".to_vec();
        data.extend(element(
            &[0x16, 0x54, 0xae, 0x6b],
            &element(&[0xae], &entry),
        ));
        data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\0");
        let mut block = element(&[0xa1], &[&[0x81, 0, 0, 0][..], key].concat());
        block.extend(element(
            &[0x75, 0xa1],
            &element(&[0xa6], &element(&[0xa5], key)),
        ));
        data.extend(element(&[0xa0], &block));
        let s = Inputs::from_bytes("alpha.webm", data.into(), None).unwrap();
        assert!(s.track_capabilities(s.frames[0].track_id).unwrap().indexed);
        assert_eq!(Request::new(&s, FrameId(0)).is_some(), mode == 0);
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
    let a = Request::new(&mp4, FrameId(1))
        .unwrap()
        .h26x_layout()
        .unwrap();
    let b = Request::new(&mkv, FrameId(1))
        .unwrap()
        .h26x_layout()
        .unwrap();
    assert_eq!(a, b);
    assert_eq!(a.depth, 10);
    assert_eq!(a.sampling, analyzer_playback::PlaneLayout::Yuv420);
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
    assert!(
        Request::new(&vp9, FrameId(1))
            .unwrap()
            .h26x_layout()
            .is_none()
    );
}

fn matroska_avc<'a>(
    avcc: &[u8],
    [width, height]: [u8; 2],
    slices: impl IntoIterator<Item = (u8, u8, &'a [u8])>,
) -> analyzer_core::AnalysisSession {
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], b"V_MPEG4/ISO/AVC"));
    entry.extend(element(&[0x63, 0xa2], avcc));
    entry.extend(element(&[0xe0], &[0xb0, 0x81, width, 0xba, 0x81, height]));
    let mut bytes = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".to_vec();
    bytes.extend(element(
        &[0x16, 0x54, 0xae, 0x6b],
        &element(&[0xae], &entry),
    ));
    bytes.extend(b"\x1f\x43\xb6\x75\xff\xe7\x80");
    for (pts, flags, nal) in slices {
        let mut block = vec![0x81, 0, pts, flags];
        block.extend((nal.len() as u32).to_be_bytes());
        block.extend_from_slice(nal);
        bytes.extend(element(&[0xa3], &block));
    }
    Inputs::from_bytes("slices.mkv", bytes.into(), None).unwrap()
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
    let session = matroska_avc(
        &avcc,
        [62, 46],
        [
            (0, 0x80, &raw[37..62]),
            (80, 0x80, &raw[66..88]),
            (40, 0, &raw[92..]),
        ],
    );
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

// Two pictures per GOP, encoded from solid red, blue and green with
// x264 / x265 Main 10. Toggle weightp under the same PPS ID, then resize.
// Both clips carry repeated headers and use a single sample description.
#[test]
fn active_mp4_parameters_follow_the_picture_without_rewriting_the_source() {
    use analyzer_display_source::ParameterSets;
    use analyzer_inputs::{Movie, MovieInventory};

    for (tag, bytes) in [
        (
            b"avc3",
            include_bytes!("support/avc3-changes.mp4").as_slice(),
        ),
        (
            b"hev1",
            include_bytes!("support/hev1-changes.mp4").as_slice(),
        ),
    ] {
        let mut session = Inputs::from_bytes("changes.mp4", bytes.into(), None).unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|frame| matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect();
        assert_eq!(ids.len(), 6);
        let mut position = None;
        let mut keys = Vec::new();
        let mut parameters = Vec::new();
        for (index, &id) in ids.iter().enumerate() {
            let frame = session.frame(id).unwrap();
            let binding = session.sample_binding(frame);
            let config = session.frame(binding.configuration.unwrap()).unwrap();
            let record = session.mp4_record(config.id).unwrap();
            assert_eq!(record.is_in_band_configuration(), index >= 2);
            assert_eq!(config.payload_range.is_empty(), index >= 2);
            let request = Request::for_active_parameters(&session, id).unwrap();
            assert_eq!(&request.format(), tag);
            assert_eq!(
                request.required_output(),
                RequiredOutput::CodedYuv {
                    size: if index < 4 { [96, 64] } else { [128, 80] },
                    sampling: analyzer_playback::PlaneLayout::Yuv420,
                    depth: if tag == b"avc3" { 8 } else { 10 },
                }
            );
            let Description::Parameters(active) = request.description() else {
                panic!("expected active parameter sets");
            };
            assert_eq!(active.length_size(), 4);
            parameters.push(match active.sets() {
                ParameterSets::Avc(nalus) if tag == b"avc3" => nalus.to_vec(),
                ParameterSets::Hevc(nalus) if tag == b"hev1" => nalus.to_vec(),
                _ => panic!("wrong parameter chain"),
            });
            keys.push(request.key());
            let replay = request.plan(position, &mut || false).unwrap();
            assert_eq!(replay.resume, index % 2 == 1);
            assert_eq!(replay.samples.len(), 1);
            let sample = &replay.samples[0];
            let stored = session.mp4_record(id).unwrap();
            assert_eq!(sample.pts, i64::try_from(stored.pts_ns).unwrap());
            assert_eq!(sample.dts, Some(i64::try_from(stored.dts_ns).unwrap()));
            assert_eq!(sample.bytes, &bytes[frame.payload_range.clone()]);
            assert_eq!(
                sample.bytes.as_ptr(),
                bytes[frame.payload_range.clone()].as_ptr()
            );
            assert!(sample.prefix.is_none());
            position = Some(replay.position);
            // A backend taking the original codec record still gets that
            // record and the same access unit. Never pass it a stale entry.
            if index < 2 {
                let original = Request::new(&session, id).unwrap();
                let entry = session.mp4_description(id).unwrap();
                assert!(
                    matches!(original.description(), Description::Iso(b) if b == &bytes[entry.range.clone()])
                );
                assert_eq!(
                    original.h26x_layout().unwrap().initialization,
                    &bytes[config.payload_range.clone()]
                );
                assert_eq!(
                    original
                        .plan(None, &mut || false)
                        .unwrap()
                        .samples
                        .last()
                        .unwrap()
                        .bytes,
                    sample.bytes
                );
            } else {
                assert!(Request::new(&session, id).is_none());
            }
        }
        for n in [0, 2, 4] {
            assert_eq!(keys[n], keys[n + 1]);
            assert_eq!(parameters[n], parameters[n + 1]);
        }
        assert_ne!(keys[0], keys[2]);
        assert_ne!(keys[2], keys[4]);
        let pps = parameters[0].len() - 1;
        assert_eq!(parameters[0][..pps], parameters[2][..pps]);
        assert_ne!(parameters[0][pps], parameters[2][pps]);
        assert_ne!(parameters[2][pps - 1], parameters[4][pps - 1]);

        let previous = Request::for_active_parameters(&session, ids[3]).unwrap();
        let seek = previous.plan(position, &mut || false).unwrap();
        assert!(!seek.resume);
        assert_eq!(
            seek.samples.iter().map(|s| s.id).collect::<Vec<_>>(),
            ids[2..4]
        );
        let config = session
            .sample_binding(session.frame(ids[3]).unwrap())
            .configuration
            .unwrap();
        let initial = session
            .sample_binding(session.frame(ids[0]).unwrap())
            .configuration
            .unwrap();
        let initial_range = session.frame(initial).unwrap().payload_range.clone();
        assert!(!initial_range.is_empty());
        // Only a derived record may lack a physical range, and a derived
        // configuration cannot borrow another record's contiguous bytes.
        session.frames[config.0 as usize].payload_range = initial_range.clone();
        assert!(Request::for_active_parameters(&session, ids[3]).is_none());
        session.frames[config.0 as usize].payload_range = 0..0;
        session.frames[initial.0 as usize].payload_range = 0..0;
        assert!(Request::for_active_parameters(&session, ids[0]).is_none());
        assert!(Request::for_active_parameters(&session, ids[3]).is_some());
        session.frames[initial.0 as usize].payload_range = initial_range;
        session.frames[config.0 as usize].is_corrupted = true;
        assert!(Request::for_active_parameters(&session, ids[3]).is_none());
        assert!(Request::for_active_parameters(&session, ids[0]).is_some());
    }
}

#[test]
fn identity_requires_coded_full_range_and_matching_container_signal() {
    let bytes = include_bytes!("support/avc-gbr.mp4").as_slice();
    let session = Inputs::from_bytes("gbr.mp4", bytes.into(), None).unwrap();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 4);
    for &id in &ids {
        let request = Request::for_active_parameters(&session, id).unwrap();
        assert_eq!(request.required_output(), RequiredOutput::Gbr8([256, 128]));
        assert_eq!(
            request.color().matrix(),
            analyzer_playback::YuvMatrix::Identity
        );
        assert!(request.h26x_layout().is_none());
        assert!(request.plan(None, &mut || false).is_some());
    }
    // Change only nclx. A disagreement must not be hidden by the priority
    // given to the coded signal when resolving native preview colours.
    let nclx = bytes.windows(4).position(|w| w == b"nclx").unwrap();
    let mut only_coded = bytes.to_vec();
    assert_eq!(&only_coded[nclx - 4..nclx], b"colr");
    only_coded[nclx - 4..nclx].copy_from_slice(b"free");
    let plain = Inputs::from_bytes("no-colr.mp4", only_coded.into(), None).unwrap();
    let request = Request::for_active_parameters(&plain, ids[0]).unwrap();
    assert_eq!(request.required_output(), RequiredOutput::Gbr8([256, 128]));
    assert!(
        request
            .color()
            .container()
            .is_none_or(|c| c.matrix.is_none())
    );
    for (field, value) in [(9, 1), (10, 0)] {
        let mut conflict = bytes.to_vec();
        conflict[nclx + field] = value;
        let other = Inputs::from_bytes("conflict.mp4", conflict.into(), None).unwrap();
        assert!(Request::for_active_parameters(&other, ids[0]).is_none());
    }
}

#[test]
fn the_first_hls_media_sequence_can_bind_to_an_unnumbered_init() {
    use analyzer_inputs::{
        Movie, MovieInventory, SessionBuilder, SessionOrigin,
        ingest::{
            IngestDraft,
            mp4::{Mp4Stream, push_box},
        },
    };
    // Remux the first two pictures of the changes fixtures as fragmented
    // MP4. Like an HLS client, learn the sequence only at the first moof.
    for bytes in [
        include_bytes!("support/avc3-hls.mp4").as_slice(),
        include_bytes!("support/hev1-hls.mp4").as_slice(),
    ] {
        for init_epoch in [None, Some(7), Some(6)] {
            let local = Inputs::from_bytes("hls.mp4", bytes.into(), None).unwrap();
            let mut draft = IngestDraft::default();
            let mut stream = Mp4Stream::default();
            let mut sequence = init_epoch;
            for packet in &local.packets {
                let kind = local.mp4_box_type(packet.id).unwrap();
                if kind == *b"moof" {
                    sequence = Some(7);
                }
                let id = push_box(&mut draft, kind, packet.byte_range.clone(), 0);
                let mut position = local.mp4_box_position(packet.id).unwrap();
                position.epoch = sequence;
                stream
                    .index_box(&mut draft, &local.source, id, Some(position), &mut ())
                    .unwrap();
            }
            stream.finish(&mut draft);
            let session =
                SessionBuilder::new(analyzer_inputs::formats::MP4, SessionOrigin::Recording)
                    .finish(local.source, draft)
                    .unwrap();
            let mut pictures = 0;
            for f in session
                .frames
                .iter()
                .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            {
                let binding = session.sample_binding(f);
                let config = session.frame(binding.configuration.unwrap()).unwrap();
                let origin = session.sample_binding(config);
                assert_eq!(binding.discontinuity, Some(7));
                if init_epoch == Some(6) {
                    // The index invalidates the numbered init and publishes
                    // a distinct configuration at the new discontinuity.
                    let init = &session.frames[0];
                    assert_eq!(session.sample_binding(init).discontinuity, init_epoch);
                    assert_ne!(config.id, init.id);
                    assert_eq!(origin.discontinuity, Some(7));
                    assert_eq!(binding.generation, Some(1));
                } else {
                    assert_eq!(origin.discontinuity, init_epoch);
                    assert_eq!(binding.generation, Some(0));
                }
                let request = Request::for_active_parameters(&session, f.id).unwrap();
                assert!(request.h26x_layout().is_none());
                assert!(request.plan(None, &mut || false).is_some());
                pictures += 1;
            }
            assert_eq!(pictures, 2);
        }
    }
}

// Replace one repeated VPS with a seven-byte PPS and an FD_NUT filling
// the remaining space. Preserve every sample extent and length prefix width.
fn with_hevc_pps(key: usize, pps: [u8; 7], select: bool) -> analyzer_core::AnalysisSession {
    let bytes = include_bytes!("support/hev1-changes.mp4").as_slice();
    let source = Inputs::from_bytes("hev1.mp4", bytes.into(), None).unwrap();
    let picture = source
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .nth(key)
        .unwrap();
    let mut data = bytes.to_vec();
    let vps = source
        .sub_unit(picture.sub_units[1])
        .unwrap()
        .byte_range
        .clone();
    assert_eq!(data[vps.start], 0x40);
    data[vps.start - 4..vps.start].copy_from_slice(&7u32.to_be_bytes());
    data[vps.start..vps.start + 7].copy_from_slice(&pps);
    data[vps.start + 7..vps.end].copy_from_slice(&[
        0, 0, 0, 13, 0x4c, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x80,
    ]);
    if select {
        // Change the first IDR's slice_pic_parameter_set_id from 0 to 1,
        // consuming two padding bits. All CABAC bytes stay identical.
        let idr = source
            .sub_unit(picture.sub_units[4])
            .unwrap()
            .byte_range
            .start;
        assert_eq!(&data[idr + 2..idr + 5], &[0xaf, 0x1d, 0x80]);
        data[idr + 2..idr + 5].copy_from_slice(&[0x93, 0xc7, 0x60]);
    }
    Inputs::from_bytes("pps.mp4", data.into(), None).unwrap()
}

#[test]
fn a_second_pps_in_the_same_snapshot_stops_prefetch_and_cold_replay() {
    use analyzer_inputs::DecoderParameters;
    // PPS 1 references SPS 0 and differs from PPS 0 only in its ID.
    let session = with_hevc_pps(0, [0x44, 1, 0x50, 0x5c, 0xad, 8, 0x90], true);
    let mut frames = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
    let first = frames.next().unwrap();
    let second = frames.next().unwrap();
    assert_eq!(
        session.sample_binding(first),
        session.sample_binding(second)
    );
    assert_eq!(
        session.parameter_revision(first.id),
        session.parameter_revision(second.id)
    );
    let key = Request::for_active_parameters(&session, first.id).unwrap();
    let delta = Request::for_active_parameters(&session, second.id).unwrap();
    assert_ne!(key.key(), delta.key());
    assert_eq!(key.batch(4, &mut || false).unwrap().len(), 1);
    let old = key.plan(None, &mut || false).unwrap().position;
    assert!(delta.plan(Some(old), &mut || false).is_none());
    assert!(delta.plan(None, &mut || false).is_none());
}

#[test]
fn a_pending_hevc_parameter_cannot_hide_replacement_of_the_active_pps() {
    use analyzer_display_source::{ParameterSets, ReplayCooldown};
    // PPS 1 references a future SPS 1. The active PPS 0 changes in the
    // second IDR before a complete replacement hvcC can be published.
    let session = with_hevc_pps(1, [0x44, 1, 0x48, 0x17, 0x2b, 0x42, 0x24], false);
    let frames: Vec<_> = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .collect();
    assert_eq!(frames.len(), 6);
    assert_eq!(
        session.sample_binding(frames[1]),
        session.sample_binding(frames[2])
    );
    let request = |i: usize| Request::for_active_parameters(&session, frames[i].id).unwrap();
    let pps = |i| {
        let r = request(i);
        let Description::Parameters(active) = r.description() else {
            panic!()
        };
        let ParameterSets::Hevc(sets) = active.sets() else {
            panic!()
        };
        sets[2].clone()
    };
    assert_ne!(pps(1), pps(2));
    let before = request(1);
    let after = request(2);
    assert_ne!(before.key(), after.key());
    let mut cooldown = ReplayCooldown::default();
    let now = std::time::Instant::now();
    cooldown.failed(before.key(), now);
    assert!(!cooldown.blocked(after.key(), now));
    let old = before.plan(None, &mut || false).unwrap().position;
    let replay = after.plan(Some(old), &mut || false).unwrap();
    assert!(!replay.resume);
    assert_eq!(replay.samples.len(), 1);
    assert_eq!(after.batch(5, &mut || false).unwrap().len(), 2);
}

// Insert an unreferenced PPS 1 pointing to a future SPS 1 in the first P
// sample. Optionally also replace PPS 0 with the one in the next IDR.
// The MP4 has a single chunk before moov. Only mdat and stsz sizes change.
fn hevc_delta_with_pending_pps(replace_active: bool) -> analyzer_core::AnalysisSession {
    let bytes = include_bytes!("support/hev1-changes.mp4").as_slice();
    let original = Inputs::from_bytes("source.mp4", bytes.into(), None).unwrap();
    let frames: Vec<_> = original
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .collect();
    let delta = frames[1];
    let at = original
        .sub_unit(delta.sub_units[0])
        .unwrap()
        .byte_range
        .end;
    let unit = |i: usize, n: usize| {
        let range = original
            .sub_unit(frames[i].sub_units[n])
            .unwrap()
            .byte_range
            .clone();
        &bytes[range]
    };
    let mut suffix = Vec::new();
    let mut append = |nal: &[u8]| {
        suffix.extend_from_slice(&u32::try_from(nal.len()).unwrap().to_be_bytes());
        suffix.extend_from_slice(nal);
    };
    append(&[0x44, 1, 0x48, 0x17, 0x2b, 0x42, 0x24]);
    if replace_active {
        // The second GOP disables weighted prediction. Its P slice is
        // encoded with that PPS and references the same preceding POC.
        append(unit(2, 3));
        append(unit(3, 1));
    } else {
        append(unit(1, 1));
    }
    let added = suffix
        .len()
        .checked_sub(delta.payload_range.end - at)
        .unwrap();
    let offset = |kind: &[u8; 4]| bytes.windows(4).position(|w| w == kind).unwrap();
    let mut data = bytes.to_vec();
    let sample_size = offset(b"stsz") + 16 + 4;
    let read = |i| u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap());
    assert_eq!(read(offset(b"stco") + 8), 1);
    assert_eq!(read(sample_size) as usize, delta.payload_range.len());
    for i in [offset(b"mdat") - 4, sample_size] {
        let len = read(i) + u32::try_from(added).unwrap();
        data[i..i + 4].copy_from_slice(&len.to_be_bytes());
    }
    data.splice(at..delta.payload_range.end, suffix);
    Inputs::from_bytes("pending.mp4", data.into(), None).unwrap()
}

#[test]
fn preroll_compares_the_active_chain_across_pending_revisions() {
    use analyzer_inputs::DecoderParameters;
    for replace_active in [false, true] {
        let session = hevc_delta_with_pending_pps(replace_active);
        let mut frames = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
        let first = frames.next().unwrap();
        let delta = frames.next().unwrap();
        assert_eq!(session.sample_binding(first), session.sample_binding(delta));
        assert_ne!(
            session.parameter_revision(first.id),
            session.parameter_revision(delta.id)
        );
        let a = Request::for_active_parameters(&session, first.id).unwrap();
        let b = Request::for_active_parameters(&session, delta.id).unwrap();
        assert_eq!(b.anchor(), first.id);
        assert_ne!(a.key(), b.key());
        assert!(b.h26x_layout().is_none());
        let old = a.plan(None, &mut || false).unwrap().position;
        for previous in [None, Some(old)] {
            let replay = b.plan(previous, &mut || false);
            if replace_active {
                assert!(replay.is_none());
            } else {
                let replay = replay.unwrap();
                assert!(!replay.resume);
                assert_eq!(
                    replay.samples.iter().map(|s| s.id).collect::<Vec<_>>(),
                    [first.id, delta.id]
                );
            }
        }
    }
}

#[test]
fn hevc_replay_declines_a_missing_vps_or_a_foreign_sample_layer() {
    use analyzer_inputs::DecoderParameters;
    let bytes = include_bytes!("support/hev1-changes.mp4").as_slice();
    let original = Inputs::from_bytes("source.mp4", bytes.into(), None).unwrap();
    let first = original
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap();
    // Keep the hvcC intact. The first in-band SPS selects VPS 1 even
    // though only VPS 0 has been supplied.
    let mut data = bytes.to_vec();
    let sps = original.sub_unit(first.sub_units[2]).unwrap();
    assert_eq!(data[sps.byte_range.start], 0x42);
    data[sps.byte_range.start + 2] |= 0x10;
    let missing = Inputs::from_bytes("missing.mp4", data.into(), None).unwrap();
    let id = missing
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap()
        .id;
    assert!(missing.hevc_decoder_parameters(id).unwrap().vps.is_none());
    assert!(Request::for_active_parameters(&missing, id).is_none());

    let mut data = bytes.to_vec();
    // Change only the layer ID of the access unit delimiter.
    let aud = original.sub_unit(first.sub_units[0]).unwrap();
    data[aud.byte_range.start + 1] |= 1 << 3;
    let mixed = Inputs::from_bytes("mixed.mp4", data.into(), None).unwrap();
    assert!(!mixed.hevc_single_layer_sample(first.id));
    assert!(
        Request::for_active_parameters(&mixed, first.id)
            .and_then(|r| r.plan(None, &mut || false))
            .is_none()
    );
}

// libx264 fake-interlaced=1, two slices per picture, reordered B pictures.
// Every slice is a frame even though the sequence permits field pictures.
#[test]
fn avc_frame_pictures_remain_eligible_in_a_field_capable_sequence() {
    let bytes = include_bytes!("support/avc-frame.mp4").as_slice();
    let session = Inputs::from_bytes("frame.mp4", bytes.into(), None).unwrap();
    let frames = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 12);
    for frame in frames {
        let request = Request::new(&session, frame.id).unwrap();
        let shape = request
            .h26x_layout()
            .expect("a complete non-adaptive frame");
        assert_eq!(shape.size, [256, 160]);
        assert_eq!(shape.depth, 8);
        assert_eq!(shape.scan, FrameScan::AvcFrameInFieldSequence);
        let replay = request.plan(None, &mut || false).unwrap();
        assert_eq!(replay.samples.last().unwrap().id, frame.id);
    }
}

#[test]
fn avc_prefetch_keeps_whole_frames_and_stops_before_independent_fields_or_mbaff() {
    use analyzer_inputs::DecoderParameters;
    use wire_codec::WireEncode;

    // Both JM vectors have one slice per coded picture. Preserve each field
    // as a separate SimpleBlock with its own timestamp.
    let wrap = |raw: &'static [u8], size| {
        let stream = Inputs::from_bytes("source.h264", raw.into(), None).unwrap();
        let pictures = stream
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
        let first = pictures.clone().next().unwrap().id;
        let config = stream
            .avc_decoder_parameters(first)
            .unwrap()
            .decoder_record(None)
            .unwrap()
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let slices = pictures
            .flat_map(|f| &f.sub_units)
            .enumerate()
            .map(|(i, &unit)| {
                let range = stream.sub_unit(unit).unwrap().byte_range.clone();
                ((i * 20) as u8, if i == 0 { 0x80 } else { 0 }, &raw[range])
            });
        matroska_avc(&config, size, slices)
    };
    let mixed = wrap(
        include_bytes!("../../../codec/h264/tests/fixtures/paff-mixed-cavlc.264"),
        [64, 64],
    );
    let first = Request::new(&mixed, FrameId(1)).unwrap();
    let ids: Vec<_> = first
        .batch(8, &mut || false)
        .unwrap()
        .into_iter()
        .map(|s| s.id.0)
        .collect();
    assert_eq!(ids, [1, 2, 3]);
    assert!(mixed.picture_references(FrameId(4)).unwrap().field_pair());
    assert!(
        Request::new(&mixed, FrameId(4))
            .unwrap()
            .plan(None, &mut || false)
            .is_none()
    );
    assert!(Request::new(&mixed, FrameId(5)).is_none());

    let mbaff = wrap(
        include_bytes!("../../../codec/h264/tests/fixtures/mbaff-skip-cabac.264"),
        [48, 64],
    );
    for request in [
        Request::new(&mbaff, FrameId(1)),
        Request::for_active_parameters(&mbaff, FrameId(1)),
    ] {
        let request = request.unwrap();
        assert!(request.h26x_layout().is_none());
        assert!(request.plan(None, &mut || false).is_none());
        assert!(request.batch(8, &mut || false).is_none());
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
            assert!(Request::for_active_parameters(&session, frame.id).is_none());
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
    for prepare in [Request::new, Request::for_active_parameters] {
        assert!(prepare(&s, FrameId(2)).is_none());
        // A hidden reference ends optional prefetch. A cold replay that
        // needs that reference cannot drop it just to produce the target.
        let first = prepare(&s, FrameId(1)).unwrap();
        let batch = first.batch(8, &mut || false).unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].id, FrameId(1));
        let trailing = prepare(&s, FrameId(3)).unwrap();
        assert!(trailing.plan(None, &mut || false).is_none());
        let warm = first.plan(None, &mut || false).unwrap().position;
        assert!(trailing.plan(Some(warm), &mut || false).is_none());
    }
}

#[test]
fn avc_field_replay_preserves_both_samples_and_never_prefetches_half_a_pair() {
    use analyzer_core::{ByteSource, FieldParity};
    use analyzer_inputs::Movie;

    let bytes = include_bytes!("support/avc-fields.mp4").as_slice();
    let mut session = Inputs::from_bytes("fields.mp4", bytes.into(), None).unwrap();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 24);
    let split = session.frame(ids[1]).unwrap().payload_range.start + 2;
    session.source =
        ByteSource::from_chunks("fields", vec![bytes[..split].into(), bytes[split..].into()]);
    for (n, &[id, next]) in ids.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(session.picture_continuation(id), Some(next));
        assert!(Request::new(&session, next).is_none());
        let request = Request::new(&session, id).unwrap();
        assert!(request.plan(None, &mut || false).is_none());
        assert_eq!(
            request.h26x_layout().unwrap().scan,
            FrameScan::AvcFieldPair(FieldParity::Top)
        );
        let replay = request.avc_field_batch(0, &mut || false).unwrap();
        assert_eq!(replay.len(), n % 6 + 1);
        let last = replay.last().unwrap();
        for (sample, expected) in last.iter().zip([id, next]) {
            assert_eq!(sample.id, expected);
            let record = session.mp4_record(expected).unwrap();
            assert_eq!(sample.pts, record.pts_ns as i64);
            assert_eq!(sample.dts, Some(record.dts_ns as i64));
            assert_eq!(
                sample.bytes,
                &bytes[session.frame(expected).unwrap().payload_range.clone()]
            );
        }
        assert_eq!(
            request
                .avc_field_batch(usize::MAX, &mut || false)
                .unwrap()
                .len(),
            6
        );
    }
    let first = Request::new(&session, ids[0]).unwrap();
    // Cancellation between reads must propagate even during optional prefetch.
    for stop in 1..=6 {
        let mut calls = 0;
        assert!(
            first
                .avc_field_batch(2, &mut || {
                    calls += 1;
                    calls == stop
                })
                .is_none()
        );
        assert_eq!(calls, stop);
    }
    session.frames[ids[3].0 as usize].is_corrupted = true;
    let first = Request::new(&session, ids[0]).unwrap();
    assert_eq!(first.avc_field_batch(2, &mut || false).unwrap().len(), 1);
    for id in [ids[2], ids[4]] {
        assert!(
            Request::new(&session, id)
                .unwrap()
                .avc_field_batch(0, &mut || false)
                .is_none()
        );
    }
    assert!(
        Request::new(&session, ids[12])
            .unwrap()
            .avc_field_batch(0, &mut || false)
            .is_some()
    );
}

fn av1_selection(
    session: &analyzer_core::AnalysisSession,
    index: u8,
) -> analyzer_core::AnalysisSession {
    let track = session.frames.last().unwrap().track_id;
    analyzer_inputs::RecordingOptions::default()
        .with_av1_operating_point(track, index.try_into().unwrap())
        .index_source(session.source.clone(), session.format)
        .unwrap()
}

#[test]
fn explicit_unrestricted_av1_preserves_cold_warm_and_split_replay() {
    let p = ivf_frames(include_bytes!("../../decode/tests/av1.ivf"));
    let key = p[0];
    let init = [&[0x81, 0, 0x0c, 0][..], &key[2..14]].concat();
    // The sequence is present only in av1C. Reinsert it for frame-unit
    // devices but keep the bytes untouched for a whole-sample decoder.
    let s = webm(b"V_AV1", [66, 50], &init, &[&key[14..], p[1]]);
    let selected = av1_selection(&s, 0);
    assert_eq!(selected.presentation().displays().len(), 2);
    let id = selected.frames.last().unwrap().id;
    let request = Request::new(&selected, id).unwrap();
    let first = Request::new(&selected, request.anchor()).unwrap();
    let cold = first.plan(None, &mut || false).unwrap();
    assert_eq!(cold.samples[0].bytes.as_ref(), &key[14..]);
    let warm = request.plan(Some(cold.position), &mut || false).unwrap();
    assert!(warm.resume);
    assert_eq!(warm.samples.len(), 1);
    assert_eq!(warm.samples[0].bytes.as_ref(), p[1]);
    let (_, frames) = request.framed_batch_420(0, &mut || false).unwrap();
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].sample.bytes.as_ref(), &key[2..]);
    assert_eq!(frames[1].sample.bytes.as_ref(), p[1]);
}

#[test]
fn av1_layer_selection_never_submits_excluded_pictures_to_a_device() {
    // Two spatial layers per temporal unit. Selecting S0 leaves only one
    // picture in the graph, but submitting the original bytes would send S1.
    let p = ivf_frames(include_bytes!("../../decode/tests/av1-svc.ivf"));
    let init = [&[0x81, 0, 0x0c, 0][..], &p[0][2..20]].concat();
    let s = webm(b"V_AV1", [64, 64], &init, &p);
    for (index, count) in [(0, 16), (1, 8), (2, 8), (3, 4)] {
        let selected = av1_selection(&s, index);
        assert_eq!(selected.presentation().displays().len(), count);
        for event in selected.presentation().displays().iter() {
            let action = selected.presentation().action(event.trigger).unwrap();
            assert!(Request::new(&selected, action.record).is_none());
        }
    }
}

#[test]
fn an_excluded_prefix_cannot_cross_into_an_unrestricted_av1_sequence() {
    let svc = ivf_frames(include_bytes!("../../decode/tests/av1-svc.ivf"));
    let ordinary = ivf_frames(include_bytes!("../../decode/tests/av1.ivf"));
    let key = ordinary[0];
    let init = [&[0x81, 0, 0x0c, 0][..], &svc[0][2..20]].concat();
    // T2 is excluded by the opening mask (0x303). The next sequence has
    // no filter and its key is the only action retained from this sample.
    let changed = [&key[..2], &[0x36, 0x40, 1, 0x80], &key[2..]].concat();
    for (sample, allowed) in [(key, true), (&changed, false)] {
        let s = webm(b"V_AV1", [66, 50], &init, &[sample]);
        let selected = av1_selection(&s, 0);
        assert_eq!(selected.presentation().displays().len(), 1);
        let id = selected.frames.last().unwrap().id;
        let request = Request::new(&selected, id).unwrap();
        assert_eq!(request.plan(None, &mut || false).is_some(), allowed);
        assert_eq!(
            request.framed_batch_420(0, &mut || false).is_some(),
            allowed
        );
    }
}
