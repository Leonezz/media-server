use std::path::PathBuf;

use analyzer_core::{FrameId, FrameKind};
use analyzer_inputs::Inputs;
use analyzer_playback::{Playback, display::DisplayBounds};

use analyzer_display_source::Request;

#[path = "../../display-source/tests/support/mod.rs"]
mod support;

use super::create;
use support::{matroska_hevc, prores_samples};

#[test]
fn compile_the_preview_pipeline_when_a_device_is_available() {
    if objc2_metal::MTLCreateSystemDefaultDevice().is_some() {
        super::metal::Converter::new().unwrap();
    }
}

#[test]
fn system_diagnostics_retain_the_failed_operation_and_numeric_status() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport};
    let error = super::media::check("decode", -12909)
        .unwrap_err()
        .submit(FrameId(7));
    let report = DiagnosticReport::capture(&error)
        .with_fallback(error.diagnostic_or("video.hardware.unavailable"));
    assert_eq!(report.code(), "video.hardware.system");
    assert!(report.to_string().contains("-12909"));
    assert!(report.to_string().contains("decode"));
    assert!(report.to_string().contains("failed_record=7"));
    assert_eq!(report.frames()[0].operation(), "videotoolbox.submit");
    assert!(
        yams_diagnostics::typed_causes::<super::Failure>(&error)
            .any(|cause| matches!(cause, super::Failure::System { status: -12909, .. }))
    );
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

#[test]
#[ignore = "requires Metal and hardware VP9 profile 2"]
fn vp9_bitstream_matrix_overrides_the_sample_entry() {
    let mut mp4 = include_bytes!("../../decode/tests/pq-vp9.mp4").to_vec();
    let matrix = mp4.windows(4).position(|s| s == b"vpcC").unwrap() + 13;
    let render = |data: &[u8]| {
        let session = Inputs::from_bytes("vp9.mp4", data.to_vec().into(), None).unwrap();
        let id = FrameId(1);
        let request = Request::new(&session, id).unwrap();
        assert_eq!(request.color().coded().matrix, Some(9));
        create()
            .render(&session, id, DisplayBounds::new(64, 64), &mut || false)
            .expect("VP9 hardware display")
            .into_bgra()
    };
    let original = render(&mp4);
    assert_eq!(mp4[matrix], 9);
    mp4[matrix] = 1;
    assert_eq!(render(&mp4), original);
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
            include_bytes!("../../display-source/tests/support/contradict.mp4").as_slice(),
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

#[test]
#[ignore = "requires Metal and hardware HEVC Main 10"]
fn matroska_codec_state_and_iso_entry_display_the_same_coded_samples() {
    let movie = Inputs::from_bytes(
        "color.mp4",
        include_bytes!("../../display-source/tests/support/contradict.mp4")
            .as_slice()
            .into(),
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

#[test]
#[ignore = "requires Metal, hardware AVC and hardware HEVC Main 10"]
fn in_band_changes_reopen_at_the_active_pps_and_seek_to_exact_surfaces() {
    use analyzer_playback::display::DisplayBackend;
    let mut renderer = super::Renderer::default();
    for bytes in [
        include_bytes!("../../display-source/tests/support/avc3-changes.mp4").as_slice(),
        include_bytes!("../../display-source/tests/support/hev1-changes.mp4").as_slice(),
    ] {
        let session = Inputs::from_bytes("changes.mp4", bytes.into(), None).unwrap();
        let ids: Vec<_> = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.id)
            .collect();
        assert_eq!(ids.len(), 6);
        for limit in [256, 48] {
            let bounds = DisplayBounds::new(limit, limit);
            let mut pictures = Vec::new();
            for (index, &id) in ids.iter().enumerate() {
                let (w, h, pixels) = renderer
                    .render(&session, id, bounds, &mut || false)
                    .expect("confirmed hardware surface")
                    .into_bgra();
                if limit == 256 {
                    assert_eq!((w, h), if index < 4 { (96, 64) } else { (128, 80) });
                }
                // RGB source sequence is red, blue, green. Verify a visible
                // colour change even when only the PPS has changed.
                let channel = [2, 0, 1][index / 2];
                assert!(pixels.as_chunks::<4>().0.iter().all(|p| {
                    p[3] == 255 && p[channel] > 90 && (0..3).all(|c| c == channel || p[c] < 40)
                }));
                pictures.push((w, h, pixels));
            }
            // Cancel after the first sample has already been submitted.
            // Its partial decode state must never become a resume point.
            let request = Request::for_active_parameters(&session, ids[3]).unwrap();
            let plan = request.plan(None, &mut || false).unwrap();
            assert_eq!(plan.samples.len(), 2);
            let mut checks = 0;
            let result = renderer.replay(
                &request,
                plan,
                bounds,
                super::Instant::now() + super::REPLAY_TIMEOUT,
                &mut || {
                    checks += 1;
                    checks == 2
                },
            );
            assert!(matches!(result, Err(super::Failure::Cancelled)));
            assert!(renderer.active.is_none());
            for index in [3, 0, 5, 2, 1, 4] {
                let id = ids[index];
                assert!(
                    renderer
                        .render(&session, id, bounds, &mut || true)
                        .is_none()
                );
                let actual = renderer
                    .render(&session, id, bounds, &mut || false)
                    .expect("hardware seek")
                    .into_bgra();
                assert_eq!(actual, pictures[index]);
            }
        }
    }
}

#[test]
#[ignore = "requires Metal and hardware AVC High 4:4:4 Predictive"]
fn metal_preserves_full_range_gbr_on_seek_and_resize() {
    // Four libx264rgb frames, eight swatches, one column of swatches
    // rotated per picture. FFmpeg rgb24 and native decode agree exactly.
    const RGB: [[u8; 3]; 8] = [
        [0, 0, 0],
        [255, 255, 255],
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [127, 127, 127],
        [1, 254, 3],
        [233, 17, 98],
    ];
    let bytes = include_bytes!("../../display-source/tests/support/avc-gbr.mp4").as_slice();
    let session = Inputs::from_bytes("gbr.mp4", bytes.into(), None).unwrap();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 4);
    let mut cursor = Playback::default().with_display(create).display();
    for limit in [256, 113, 32] {
        let bounds = DisplayBounds::new(limit, limit);
        for i in [0, 1, 2, 3, 1, 3, 0] {
            let (w, h, bgra) = cursor
                .render(&session, ids[i], bounds, || false)
                .expect("hardware display")
                .into_bgra();
            assert_eq!((w, h), (limit, limit.div_ceil(2)));
            for (index, pixel) in bgra.as_chunks::<4>().0.iter().enumerate() {
                let x = index % w as usize;
                let column = (2 * x + 1) * RGB.len() / (2 * w as usize);
                let [r, g, b] = RGB[(column + i) % RGB.len()];
                assert_eq!(*pixel, [b, g, r, 255], "frame {i}, pixel {index}");
            }
        }
        assert!(cursor.render(&session, ids[1], bounds, || true).is_none());
    }
}
