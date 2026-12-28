use std::path::PathBuf;

use analyzer_core::{FrameId, FrameKind};
use analyzer_inputs::Inputs;
use analyzer_playback::{Playback, VideoDecoder, display::DisplayBounds};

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

/// Two closed GOPs, with a crop that leaves nontrivial plane strides.
/// Set both the container and the encoder range for full-range HEVC.
#[derive(Clone, Copy, Debug)]
enum Encoder {
    Avc,
    Hevc,
    Av1,
    Vp9,
}

fn coded_sample(
    encoder: Encoder,
    grid: &str,
    depth: u8,
    range: &str,
) -> analyzer_core::AnalysisSession {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crop.mp4");
    let suffix = if depth == 8 {
        String::new()
    } else {
        format!("{depth}le")
    };
    let source = format!("testsrc2=size=258x162:rate=8:duration=1,format=yuv{grid}p{suffix}");
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-nostdin",
        "-filter_threads",
        "1",
        "-f",
        "lavfi",
        "-i",
        &source,
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_range",
        range,
        "-g",
        "4",
    ]);
    match encoder {
        Encoder::Avc => {
            cmd.args([
                "-c:v",
                "libx264",
                "-bf",
                "0",
                "-x264-params",
                "scenecut=0:threads=1",
            ]);
        }
        Encoder::Hevc => {
            cmd.args(["-c:v", "libx265", "-bf", "0"]);
            let signal = if range == "pc" { "full" } else { "limited" };
            cmd.args([
                "-tag:v",
                "hvc1",
                "-x265-params",
                &format!(
                    "open-gop=0:scenecut=0:log-level=error:pools=1:frame-threads=1:range={signal}"
                ),
            ]);
        }
        Encoder::Av1 => {
            cmd.args([
                "-c:v",
                "libsvtav1",
                "-preset",
                "10",
                "-svtav1-params",
                "lp=1:lookahead=0:pred-struct=1:hierarchical-levels=2",
            ]);
        }
        Encoder::Vp9 => {
            cmd.args([
                "-c:v",
                "libvpx-vp9",
                "-threads",
                "1",
                "-cpu-used",
                "6",
                "-auto-alt-ref",
                "0",
                "-lag-in-frames",
                "0",
                "-b:v",
                "0",
                "-crf",
                "24",
            ]);
        }
    }
    assert!(cmd.arg(&path).status().unwrap().success(), "{cmd:?}");
    Inputs::open_file(path).unwrap()
}

#[test]
#[ignore = "requires ffmpeg and multilib libx265"]
fn hevc_twelve_bit_never_negotiates_a_ten_bit_surface() {
    check_unsupported_depth(coded_sample(Encoder::Hevc, "420", 12, "tv"), [258, 162]);
}

fn vp9_twelve_bit() -> analyzer_core::AnalysisSession {
    let frames = support::ivf_frames(include_bytes!("../../decode/tests/vp9-12.ivf"));
    support::webm(b"V_VP9", [66, 50], &[], &frames)
}

#[test]
fn vp9_twelve_bit_is_refused_before_reading_the_gop_or_opening_a_device() {
    check_unsupported_depth(vp9_twelve_bit(), [66, 50]);
}

fn check_unsupported_depth(session: analyzer_core::AnalysisSession, size: [u16; 2]) {
    use analyzer_display_source::RequiredOutput;
    use analyzer_playback::{PlaneLayout, display::DisplayBackend};

    let id = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .nth(3)
        .unwrap()
        .id;
    let request = Request::for_active_parameters(&session, id).unwrap();
    assert_eq!(
        request.required_output(),
        RequiredOutput::CodedYuv {
            size,
            sampling: PlaneLayout::Yuv420,
            depth: 12
        }
    );
    assert!(matches!(
        super::Decoder::open(&request),
        Err(super::Failure::UnsupportedOutput)
    ));
    let bounds = DisplayBounds::new(size[0].into(), size[1].into());
    let mut renderer = super::Renderer::default();
    let mut checks = 0;
    assert!(
        renderer
            .render(&session, id, bounds, &mut || {
                checks += 1;
                false
            })
            .is_none()
    );
    // Only the initial cancellation check. Each preroll sample would
    // invoke it again, including when the input spans multiple chunks.
    assert_eq!(checks, 1);
    assert!(
        renderer
            .cooldown
            .blocked(request.key(), super::Instant::now())
    );
    let mut native = analyzer_decode::playback().video();
    assert!(matches!(
        native.decode_frame(&session, id),
        analyzer_playback::DecodeState::Ready(_)
    ));
}

#[test]
#[ignore = "requires ffmpeg, 12-bit libx265 and hardware AVC"]
fn unsupported_depth_preserves_an_unrelated_warm_decoder() {
    use analyzer_playback::display::DisplayBackend;

    let bytes = include_bytes!("../../display-source/tests/support/avc3-changes.mp4").as_slice();
    let avc = Inputs::from_bytes("warm.mp4", bytes.into(), None).unwrap();
    let mut video = avc
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
    let key = video.next().unwrap().id;
    let next = video.next().unwrap().id;
    let mut renderer = super::Renderer::default();
    let bounds = DisplayBounds::new(258, 162);
    assert!(renderer.render(&avc, key, bounds, &mut || false).is_some());
    for session in [
        coded_sample(Encoder::Hevc, "420", 12, "tv"),
        vp9_twelve_bit(),
    ] {
        let unsupported = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        assert!(
            renderer
                .render(&session, unsupported, bounds, &mut || false)
                .is_none()
        );
    }
    let previous = renderer.active.as_ref().map(|(p, _)| *p);
    let request = Request::for_active_parameters(&avc, next).unwrap();
    assert!(request.plan(previous, &mut || false).unwrap().resume);
    assert!(renderer.render(&avc, next, bounds, &mut || false).is_some());
}

#[test]
#[ignore = "requires ffmpeg, multilib libx264/libx265 and Metal with 8/10-bit AVC and HEVC 4:2:0/4:2:2/4:4:4"]
fn metal_h26x_matches_native_at_the_coded_sampling_and_depth() {
    use analyzer_playback::PlaneLayout::*;
    for encoder in [Encoder::Avc, Encoder::Hevc] {
        for (grid, sampling) in [("420", Yuv420), ("422", Yuv422), ("444", Yuv444)] {
            for depth in [8, 10] {
                for range in ["tv", "pc"] {
                    eprintln!("{encoder:?} {grid} {depth} {range}");
                    let session = coded_sample(encoder, grid, depth, range);
                    check_coded_yuv(&session, sampling, depth, [258, 162], 8);
                }
            }
        }
    }
}

#[test]
#[ignore = "requires ffmpeg with libsvtav1, Metal and hardware AV1 Main 8/10"]
fn metal_av1_matches_native_at_both_ranges_and_depths() {
    check_420_ranges(Encoder::Av1);
}

#[test]
#[ignore = "requires ffmpeg with libvpx, Metal and hardware VP9 Profile 0/2"]
fn metal_vp9_matches_native_at_both_ranges_and_depths() {
    check_420_ranges(Encoder::Vp9);
}

fn check_420_ranges(encoder: Encoder) {
    for depth in [8, 10] {
        for range in ["tv", "pc"] {
            let session = coded_sample(encoder, "420", depth, range);
            let first = session
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::VideoKey)
                .unwrap();
            let request = Request::new(&session, first.id).unwrap();
            assert_eq!(request.color().coded().full_range, Some(range == "pc"));
            check_coded_yuv(
                &session,
                analyzer_playback::PlaneLayout::Yuv420,
                depth,
                [258, 162],
                8,
            );
            if matches!(encoder, Encoder::Av1) {
                let selected = analyzer_inputs::RecordingOptions::default()
                    .with_av1_operating_point(first.track_id, Default::default())
                    .index_source(session.source, session.format)
                    .unwrap();
                check_coded_yuv(
                    &selected,
                    analyzer_playback::PlaneLayout::Yuv420,
                    depth,
                    [258, 162],
                    8,
                );
            }
        }
    }
}

#[test]
#[ignore = "requires ffmpeg, Metal and hardware VP9 Profile 0"]
fn metal_vp9_matches_native_across_hidden_updates_and_redisplay() {
    // The final records redisplay a hidden ALTREF and then the original key.
    let session = remux_ivf("vp9-refs");
    check_coded_yuv(
        &session,
        analyzer_playback::PlaneLayout::Yuv420,
        8,
        [128, 98],
        6,
    );
}

#[test]
#[ignore = "requires ffmpeg, Metal and hardware AV1 Main 8/10"]
fn metal_av1_matches_the_displayed_picture_including_redisplay_and_grain() {
    for (name, size, depth, count) in [
        ("av1-ref", [128, 96], 8, 18),
        ("av1-grain", [96, 80], 8, 3),
        ("av1-tiles", [192, 64], 8, 2),
        ("av1-sr", [128, 96], 8, 3),
        ("av1-qm", [194, 142], 10, 6),
        ("av1-10", [80, 64], 10, 4),
        ("2020-av1", [64, 64], 10, 1),
        ("p3-av1", [64, 64], 10, 1),
    ] {
        eprintln!("{name}");
        let session = remux_ivf(name);
        check_coded_yuv(
            &session,
            analyzer_playback::PlaneLayout::Yuv420,
            depth,
            size,
            count,
        );
    }
}

fn remux_ivf(name: &str) -> analyzer_core::AnalysisSession {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.mp4");
    let input = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../decode/tests")
        .join(format!("{name}.ivf"));
    let mut cmd = std::process::Command::new("ffmpeg");
    cmd.args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
        .arg(input)
        .args(["-map", "0:v:0", "-c:v", "copy"])
        .arg(&path);
    assert!(cmd.status().unwrap().success(), "{cmd:?}");
    Inputs::open_file(path).unwrap()
}

fn check_coded_yuv(
    session: &analyzer_core::AnalysisSession,
    sampling: analyzer_playback::PlaneLayout,
    depth: u8,
    size: [u16; 2],
    count: usize,
) {
    use analyzer_display_source::RequiredOutput;
    use analyzer_playback::{ChannelView, DecodeState};
    let mut native = analyzer_decode::playback().video();
    // Drive VideoToolbox directly so software fallback cannot satisfy the test.
    let mut hardware = create();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), count);
    let [w, h] = size.map(u32::from);
    let full = w.max(h);
    let small = full * 7 / 16 + 1;
    let seeks = [count - 1, 1.min(count - 1), 5.min(count - 1), 0];
    for (i, limit) in (0..count)
        .map(|i| (i, full))
        .chain(seeks.into_iter().map(|i| (i, small)))
    {
        let id = ids[i];
        let bounds = DisplayBounds::new(limit, limit);
        let request = Request::for_active_parameters(session, id).unwrap();
        assert_eq!(
            request.required_output(),
            RequiredOutput::CodedYuv {
                size,
                sampling,
                depth
            }
        );
        if limit == small {
            assert!(hardware.render(session, id, bounds, &mut || true).is_none());
        }
        let (width, height, bgra) = hardware
            .render(session, id, bounds, &mut || false)
            .unwrap_or_else(|| panic!("missing hardware output at {id:?}"))
            .into_bgra();
        assert_eq!(Some((width, height)), bounds.fit(w, h));
        let DecodeState::Ready(frame) = native.decode_frame(session, id) else {
            panic!("missing reference at {id:?}");
        };
        let expected = frame.to_bgra(ChannelView::Rgb);
        let (width, height) = (width as usize, height as usize);
        for (index, pixel) in bgra.as_chunks::<4>().0.iter().enumerate() {
            let x = (2 * (index % width) + 1) * w as usize / (2 * width);
            let y = (2 * (index / width) + 1) * h as usize / (2 * height);
            let start = 4 * (y * w as usize + x);
            assert_eq!(pixel, &expected[start..start + 4], "{id:?} at {x},{y}");
        }
    }
}
