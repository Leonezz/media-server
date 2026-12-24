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
    assert_eq!(&request.entry[4..8], b"vp09");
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
