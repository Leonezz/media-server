use std::path::PathBuf;

use analyzer_core::{FrameId, FrameKind};
use analyzer_inputs::Inputs;
use analyzer_playback::{Playback, display::DisplayBounds};

use super::{create, source::Request};

#[test]
fn compile_the_preview_pipeline_when_a_device_is_available() {
    if objc2_metal::MTLCreateSystemDefaultDevice().is_some() {
        super::metal::Converter::new().unwrap();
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
fn system_diagnostics_retain_the_failed_operation_and_numeric_status() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport};
    let error = super::media::check("decode", -12909).unwrap_err();
    let report = DiagnosticReport::capture(&error)
        .with_fallback(error.diagnostic_or("video.hardware.unavailable"));
    assert_eq!(report.code(), "video.hardware.system");
    assert!(report.to_string().contains("-12909"));
    assert!(report.to_string().contains("decode"));
}

#[test]
fn an_isolated_small_key_can_skip_opening_the_hardware_session() {
    let backend = create();
    for (name, bytes) in [
        (
            "tiny.h264",
            include_bytes!("../../decode/tests/avc_cabac.h264").as_slice(),
        ),
        (
            "tiny.h265",
            include_bytes!("../../decode/tests/open_gop.h265").as_slice(),
        ),
    ] {
        let session = Inputs::from_bytes(name, bytes.into(), None).unwrap();
        let locate = |kind| session.frames.iter().find(|f| f.kind == kind).unwrap().id;
        assert!(backend.prefer_native_still(&session, locate(FrameKind::VideoKey)));
        assert!(!backend.prefer_native_still(&session, locate(FrameKind::VideoDelta)));
        assert!(!backend.prefer_native_still(&session, FrameId(u32::MAX)));
    }
    let bytes = include_bytes!("../../decode/tests/vp9-422.mp4");
    let session = Inputs::from_bytes("vp9.mp4", bytes.as_slice().into(), None).unwrap();
    assert!(!backend.prefer_native_still(&session, FrameId(1)));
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
    assert_eq!(request.anchor, key);
    let super::source::Description::Iso(entry) = request.description else {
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

/// Requires a Mac with hardware AVC decode. Compare cold and continuous
/// output by record, exercising seeks and the abbreviated preroll path.
#[test]
#[ignore = "requires macOS hardware AVC decoding"]
fn hardware_avc_seek_matches_continuous_output() {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../landing/media/analyzer/gallery.mp4");
    let session = Inputs::open_file(&path).unwrap();
    let playback = Playback::default().with_display(create);
    let bounds = DisplayBounds::new(256, 144);
    let mut cursor = playback.display();
    let ids = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .take(40)
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 40);
    let mut pictures = Vec::new();
    for &id in &ids {
        let (w, h, pixels) = cursor
            .render(&session, id, bounds, || false)
            .unwrap()
            .into_bgra();
        assert_eq!((w, h), (256, 144));
        assert!(pixels.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        pictures.push(pixels);
    }
    assert!(pictures.windows(2).any(|p| p[0] != p[1]));
    for i in [36, 1, 0, 22, 39] {
        let id = ids[i];
        assert!(cursor.render(&session, id, bounds, || true).is_none());
        let (_, _, seek) = cursor
            .render(&session, id, bounds, || false)
            .unwrap()
            .into_bgra();
        assert_eq!(seek, pictures[i], "seek to record {}", id.0);
    }
}

// Same source codes as the native preview suite. The MP4 sample
// description says PQ but the active SPS identifies HLG.
#[test]
fn display_uses_the_indexed_signal_even_when_the_container_disagrees() {
    let session = Inputs::from_bytes(
        "movie.mp4",
        include_bytes!("contradict.mp4").as_slice().into(),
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
#[ignore = "requires Metal and hardware HEVC Main 10"]
fn metal_hdr_surfaces_match_native_probes_through_resize_seek_and_cancel() {
    let playback = Playback::default().with_display(create);
    let mut cursor = playback.display();
    for (bytes, grey, patch) in [
        (
            include_bytes!("../../decode/tests/nclx-hevc.mp4").as_slice(),
            131,
            [116, 118, 196],
        ),
        (
            include_bytes!("contradict.mp4").as_slice(),
            102,
            [98, 99, 125],
        ),
    ] {
        let session = Inputs::from_bytes("movie.mp4", bytes.into(), None).unwrap();
        let mut original = None;
        for n in [64, 16, 64] {
            let bounds = DisplayBounds::new(n, n);
            let record = FrameId(1);
            let (w, h, bgra) = cursor
                .render(&session, record, bounds, || false)
                .unwrap()
                .into_bgra();
            assert_eq!((w, h), (n, n));
            for (x, y, target) in [(w / 2, 0, [grey; 3]), (7 * w / 8, h / 2, patch)] {
                let offset = (y * w + x) as usize * 4;
                assert_eq!(bgra[offset + 3], 255);
                for (v, expect) in bgra[offset..offset + 3].iter().zip(target) {
                    assert!(v.abs_diff(expect) <= 1, "{v} vs {expect}");
                }
            }
            if n == 64 {
                if let Some(last) = original.take() {
                    assert_eq!(bgra, last);
                }
                original = Some(bgra);
            }
            assert!(cursor.render(&session, record, bounds, || true).is_none());
        }
    }
}

fn element(id: &[u8], bytes: &[u8]) -> Vec<u8> {
    assert!(bytes.len() < 16_383);
    let size = (0x4000 | bytes.len() as u16).to_be_bytes();
    [id, &size, bytes].concat()
}

// Reuse the same coded sample and its real hvcC bytes so that the
// only differences are the declaration, PTS and container provenance.
fn matroska_hevc() -> analyzer_core::AnalysisSession {
    matroska_hevc_with_tail(&[])
}

fn matroska_hevc_with_tail(tail: &[u8]) -> analyzer_core::AnalysisSession {
    let movie = Inputs::from_bytes(
        "color.mp4",
        include_bytes!("contradict.mp4").as_slice().into(),
        None,
    )
    .unwrap();
    let cfg = movie
        .source
        .slice(movie.frames[0].payload_range.clone())
        .unwrap();
    let sample = movie
        .source
        .slice(movie.frames[1].payload_range.clone())
        .unwrap();
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], b"V_MPEGH/ISO/HEVC"));
    entry.extend(element(&[0x63, 0xa2], cfg));
    let mut video = b"\xb0\x81\x40\xba\x81\x40".to_vec();
    video.extend(element(
        &[0x55, 0xb0],
        b"\x55\xb1\x81\x09\x55\xba\x81\x10\x55\xbb\x81\x09\x55\xb9\x81\x01",
    ));
    entry.extend(element(&[0xe0], &video));
    let mut data = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".to_vec();
    data.extend(element(
        &[0x16, 0x54, 0xae, 0x6b],
        &element(&[0xae], &entry),
    ));
    data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x81\x05");
    data.extend(element(
        &[0xa3],
        &[b"\x81\0\0\x80".as_slice(), sample, tail].concat(),
    ));
    let mut group = element(&[0xa4], cfg);
    group.extend(element(
        &[0xa1],
        &[b"\x81\0\x28\0".as_slice(), sample].concat(),
    ));
    data.extend(element(&[0xa0], &group));
    Inputs::from_bytes("color.mkv", data.into(), None).unwrap()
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
#[ignore = "requires Metal and hardware HEVC Main 10"]
fn matroska_codec_state_and_iso_entry_display_the_same_coded_samples() {
    let movie = Inputs::from_bytes(
        "color.mp4",
        include_bytes!("contradict.mp4").as_slice().into(),
        None,
    )
    .unwrap();
    let matroska = matroska_hevc();
    let playback = Playback::default().with_display(create);
    let mut cursor = playback.display();
    for size in [64, 23] {
        let bounds = DisplayBounds::new(size, size);
        let expected = cursor
            .render(&movie, FrameId(1), bounds, || false)
            .unwrap()
            .into_bgra();
        for id in [1, 3, 1] {
            let surface = cursor
                .render(&matroska, FrameId(id), bounds, || false)
                .unwrap();
            assert_eq!(surface.into_bgra(), expected);
        }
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
        assert_eq!(&request.key.format, b"vp09");
        let super::source::Description::Private {
            atom,
            data,
            width,
            height,
            ..
        } = &request.description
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

fn prores_samples(tag: &[u8; 4], width: u8) -> analyzer_core::AnalysisSession {
    let mut entry = b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01".to_vec();
    entry.extend(element(&[0x86], b"V_PRORES"));
    entry.extend(element(&[0x63, 0xa2], tag));
    entry.extend(element(&[0xe0], &[0xb0, 0x81, width, 0xba, 0x81, 160]));
    let mut data = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".to_vec();
    data.extend(element(
        &[0x16, 0x54, 0xae, 0x6b],
        &element(&[0xae], &entry),
    ));
    data.extend(b"\x1f\x43\xb6\x75\xff\xe7\x80");
    // A 160x160 grey frame with one macroblock per slice. The first two
    // samples differ only in framing. The last adds a lossless alpha run
    // of 0x3fff over each macroblock, independently of the colour depth.
    let opaque = &[0x30, 5, 0, 2, 0, 2, 0x82, 0x30, 0x82, 0x30, 0x82, 0x30][..];
    let alpha = &[
        0x40, 5, 0, 2, 0, 2, 0, 2, 0x82, 0x30, 0x82, 0x30, 0x82, 0x30, 0xa0, 0, 0, 0x7f, 0x80,
    ][..];
    for (i, slice) in [opaque, opaque, alpha].into_iter().enumerate() {
        let mut body = vec![
            0,
            20,
            0,
            1,
            b't',
            b'e',
            b's',
            b't',
            0,
            160,
            0,
            160,
            0xc0,
            0x13,
            1,
            1,
            1,
            if i == 2 { 2 } else { 0 },
            0,
            0,
            0x40,
        ];
        let len = 8 + 100 * (2 + slice.len() as u32);
        body.extend(len.to_be_bytes());
        body.extend([0, 100, 0]);
        body.extend([0, slice.len() as u8].repeat(100));
        body.extend(slice.repeat(100));
        let mut block = vec![0x81, 0, i as u8, 0x80];
        if i == 1 {
            block.extend((body.len() as u32 + 8).to_be_bytes());
            block.extend(b"icpf");
        }
        block.extend(body);
        data.extend(element(&[0xa3], &block));
    }
    Inputs::from_bytes("frame.mkv", data.into(), None).unwrap()
}

#[test]
fn prores_replay_preserves_stored_bytes_and_reopens_for_alpha() {
    let s = prores_samples(b"ap4h", 160);
    let request = |id| Request::new(&s, FrameId(id)).unwrap();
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
#[ignore = "requires Metal and hardware ProRes 4444"]
fn hardware_prores_keeps_independent_alpha_on_seek_and_resize() {
    let s = prores_samples(b"ap4h", 160);
    let mut renderer = super::Renderer::default();
    for (id, side, a) in [
        (0, 16, 255),
        (1, 16, 255),
        (2, 16, 64),
        (0, 7, 255),
        (2, 7, 64),
    ] {
        let request = Request::new(&s, FrameId(id)).unwrap();
        let replay = request
            .plan(renderer.active.as_ref().map(|(p, _)| *p), &mut || false)
            .unwrap();
        let (w, h, image) = renderer
            .replay(
                &request,
                replay,
                DisplayBounds::new(side, side),
                std::time::Instant::now() + std::time::Duration::from_secs(2),
                &mut || false,
            )
            .unwrap_or_else(|e| panic!("record {id}: {e:?}"))
            .into_bgra();
        assert_eq!((w, h), (side, side));
        for pixel in image.as_chunks::<4>().0 {
            assert_eq!(pixel[3], a);
            assert!(
                pixel[..3].iter().all(|v| (129..=131).contains(v)),
                "{pixel:?}"
            );
        }
    }
}
