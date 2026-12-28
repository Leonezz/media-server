use analyzer_inputs::Inputs;
use gstreamer as gst;

use super::*;
use crate::window::Timeline;

mod device;

pub(super) fn clip() -> AnalysisSession {
    Inputs::from_bytes(
        "clip.mp4",
        include_bytes!("../../display-source/tests/support/contradict.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap()
}

#[test]
fn only_complete_unambiguous_replays_can_publish() {
    let mut plan = Timeline::default();
    plan.insert(85, FrameId(1)).unwrap();
    plan.insert(15, FrameId(2)).unwrap();
    assert!(plan.insert(85, FrameId(3)).is_none());
    assert_eq!(plan.take(15).unwrap().id, FrameId(2));
    assert!(plan.take(15).is_err());
    assert!(plan.take(17).is_err());
    assert_eq!(plan.take(85).unwrap().id, FrameId(1));
    plan.complete().unwrap();
    let mut short = Timeline::default();
    short.insert(175, FrameId(7)).unwrap();
    assert!(short.complete().is_err());
}

#[test]
fn the_source_clock_survives_pts_repair_and_rejects_missing_or_duplicate_tags() {
    gst::init().unwrap();
    let tag = gst::Caps::builder("timestamp/x-original-pts").build();
    let mut buffer = gst::Buffer::new();
    let b = buffer.get_mut().unwrap();
    b.set_pts(gst::ClockTime::from_nseconds(55));
    assert!(output::original_time(b, &tag).is_err());
    let stamp = gst::ClockTime::from_nseconds(17);
    gst::meta::ReferenceTimestampMeta::add(b, &tag, stamp, None);
    assert_eq!(output::original_time(b, &tag).unwrap(), 17);
    b.set_flags(gst::BufferFlags::CORRUPTED);
    assert!(output::original_time(b, &tag).is_err());
    b.unset_flags(gst::BufferFlags::CORRUPTED);
    gst::meta::ReferenceTimestampMeta::add(b, &tag, stamp, None);
    assert!(output::original_time(b, &tag).is_err());
}

#[test]
fn cancellation_never_opens_a_pipeline() {
    let session = clip();
    let mut worker = Renderer::default();
    assert!(
        worker
            .render(
                &session,
                FrameId(1),
                DisplayBounds::new(256, 144),
                &mut || true
            )
            .is_none()
    );
    assert!(worker.cache.is_none());
    assert!(!worker.cooldown.blocked(
        Request::new(&session, FrameId(1)).unwrap().key(),
        Instant::now()
    ));
}

fn sample(format: gstreamer_video::VideoFormat, crop: bool) -> gst::Sample {
    use gstreamer_video::{VideoCropMeta, VideoFormat, VideoInfo};
    gst::init().unwrap();
    let info = VideoInfo::builder(format, 4, 2).build().unwrap();
    let caps = info.to_caps().unwrap();
    let mut bytes = vec![0_u8; info.size()];
    let split = info.offset()[1];
    let data = match format {
        VideoFormat::Nv12 | VideoFormat::Y444 => [235, 128],
        VideoFormat::P01010le | VideoFormat::Y44416le => [940, 512],
        VideoFormat::P012Le => [3760, 2048],
        _ => unreachable!(),
    };
    let (y, uv) = bytes.split_at_mut(split);
    for (buf, code) in [y, uv].into_iter().zip(data) {
        if matches!(format, VideoFormat::Nv12 | VideoFormat::Y444) {
            buf.fill(code as u8);
        } else {
            let shift = if format == VideoFormat::P012Le { 4 } else { 6 };
            for pair in buf.as_chunks_mut::<2>().0 {
                pair.copy_from_slice(&((code as u16) << shift).to_le_bytes());
            }
        }
    }
    let mut buffer = gst::Buffer::from_mut_slice(bytes);
    if crop {
        VideoCropMeta::add(buffer.get_mut().unwrap(), (1, 0, 3, 2));
    }
    gst::Sample::builder().buffer(&buffer).caps(&caps).build()
}

#[test]
fn mapped_samples_must_match_the_indexed_geometry_precision_and_range() {
    use analyzer_core::VideoColor;
    use analyzer_playback::{ColorConversion, DefaultMatrix, display::PlaneFormat};
    use gstreamer_video::VideoFormat;
    let convert = |sample: &gst::Sample, format, size, full, cancel| {
        let color = ColorConversion::new(VideoColor::new(1, 1, 1, full), DefaultMatrix::Bt709);
        output::convert(
            sample,
            output::Layout {
                size,
                format,
                scan: analyzer_display_source::FrameScan::Progressive,
            },
            FrameId(2),
            color,
            DisplayBounds::new(4, 2),
            &mut pipeline::Deadline::start(&mut || cancel),
        )
    };
    for (format, expected, wrong) in [
        (VideoFormat::Nv12, PlaneFormat::Nv12, PlaneFormat::P010Le),
        (
            VideoFormat::P01010le,
            PlaneFormat::P010Le,
            PlaneFormat::P012Le,
        ),
        (
            VideoFormat::P012Le,
            PlaneFormat::P012Le,
            PlaneFormat::P010Le,
        ),
        (VideoFormat::Y444, PlaneFormat::Y444, PlaneFormat::Nv12),
        (
            VideoFormat::Y44416le,
            PlaneFormat::Y444TenLe,
            PlaneFormat::P010Le,
        ),
        (
            VideoFormat::Y44416le,
            PlaneFormat::Y444TwelveLe,
            PlaneFormat::P012Le,
        ),
    ] {
        let raw = sample(format, false);
        let (w, h, bytes) = convert(&raw, expected, [4, 2], false, false)
            .unwrap()
            .into_bgra();
        assert_eq!((w, h), (4, 2));
        assert_eq!(bytes, [255; 32]);
        for result in [
            convert(&raw, wrong, [4, 2], false, false),
            convert(&raw, expected, [8, 4], false, false),
            convert(&raw, expected, [4, 2], true, false),
            convert(&sample(format, true), expected, [4, 2], false, false),
        ] {
            assert!(matches!(result, Err(Failure::Layout)));
        }
        assert!(matches!(
            convert(&raw, expected, [4, 2], false, true),
            Err(Failure::Cancelled)
        ));
    }
}

#[test]
fn mixed_caps_require_a_proven_frame_and_never_admit_a_single_or_repeated_field() {
    use analyzer_core::VideoColor;
    use analyzer_display_source::FrameScan;
    use analyzer_playback::{ColorConversion, DefaultMatrix, display::PlaneFormat};
    use gstreamer_video::{
        VideoBufferFlags as Flags, VideoFormat, VideoInfo, VideoInterlaceMode as Mode, prelude::*,
    };
    gst::init().unwrap();
    let check = |scan, mode, flags| {
        let info = VideoInfo::builder(VideoFormat::Nv12, 4, 4)
            .interlace_mode(mode)
            .build()
            .unwrap();
        let caps = info.to_caps().unwrap();
        let mut buffer = gst::Buffer::from_mut_slice(vec![128_u8; info.size()]);
        buffer.get_mut().unwrap().set_video_flags(flags);
        let sample = gst::Sample::builder().buffer(&buffer).caps(&caps).build();
        output::convert(
            &sample,
            output::Layout {
                size: [4, 4],
                format: PlaneFormat::Nv12,
                scan,
            },
            FrameId(1),
            ColorConversion::new(VideoColor::new(1, 1, 1, false), DefaultMatrix::Bt709),
            DisplayBounds::new(4, 4),
            &mut pipeline::Deadline::start(&mut || false),
        )
    };
    let top = FrameScan::AvcFieldPair(analyzer_core::FieldParity::Top);
    let bottom = FrameScan::AvcFieldPair(analyzer_core::FieldParity::Bottom);
    for (grid, flags) in [
        (top, Flags::INTERLACED | Flags::TFF),
        (bottom, Flags::INTERLACED),
    ] {
        assert!(check(grid, Mode::Mixed, flags).is_ok());
        assert!(check(grid, Mode::Mixed, flags ^ Flags::TFF).is_ok());
        for bad in [Flags::empty(), flags | Flags::ONEFIELD, flags | Flags::RFF] {
            assert!(matches!(
                check(grid, Mode::Mixed, bad),
                Err(Failure::Layout)
            ));
        }
        assert!(matches!(
            check(grid, Mode::Progressive, flags),
            Err(Failure::Layout)
        ));
    }

    let frame = FrameScan::AvcFrameInFieldSequence;
    for flags in [
        Flags::empty(),
        Flags::INTERLACED,
        Flags::INTERLACED | Flags::TFF,
    ] {
        assert!(check(frame, Mode::Mixed, flags).is_ok());
        assert!(matches!(
            check(FrameScan::Progressive, Mode::Mixed, flags),
            Err(Failure::Layout)
        ));
    }
    assert!(check(frame, Mode::Progressive, Flags::empty()).is_ok());
    for (mode, flags) in [
        (Mode::Progressive, Flags::INTERLACED),
        (Mode::Progressive, Flags::INTERLACED | Flags::TFF),
        (Mode::Progressive, Flags::ONEFIELD),
        (Mode::Progressive, Flags::RFF),
        (Mode::Interleaved, Flags::INTERLACED),
        (Mode::Fields, Flags::empty()),
        (Mode::Mixed, Flags::INTERLACED | Flags::ONEFIELD),
        (
            Mode::Mixed,
            Flags::INTERLACED | Flags::TFF | Flags::ONEFIELD,
        ),
        (Mode::Mixed, Flags::ONEFIELD),
        (Mode::Mixed, Flags::RFF),
        (Mode::Mixed, Flags::INTERLACED | Flags::RFF),
    ] {
        assert!(
            matches!(check(frame, mode, flags), Err(Failure::Layout)),
            "{mode:?}, {flags:?}"
        );
    }
}

#[test]
fn cached_frames_require_the_same_source_revision_and_bounds() {
    let mut session = clip();
    let record = FrameId(1);
    let key = Request::new(&session, record).unwrap().key();
    let bounds = DisplayBounds::new(1, 1);
    let make = || Pictures {
        key,
        bounds,
        images: HashMap::from([(
            record,
            DisplayResult::Rendered(DisplaySurface::from_bgra(record, 1, 1, vec![42; 4]).unwrap()),
        )]),
    };
    let mut worker = Renderer {
        cache: Some(make()),
        cooldown: ReplayCooldown::default(),
    };
    let hit = |w: &mut Renderer, s: &AnalysisSession, b| {
        // Stop before creating any pipeline on a cache miss.
        let mut calls = 0;
        w.render(s, record, b, &mut || {
            calls += 1;
            calls > 2
        })
    };
    let (_, _, data) = hit(&mut worker, &session, bounds).unwrap().into_bgra();
    assert_eq!(data, [42; 4]);
    assert!(worker.cache.as_ref().unwrap().images.is_empty());

    let later = FrameId(2);
    let mut prefetched = make();
    prefetched
        .images
        .insert(record, DisplayResult::NativeFallback);
    prefetched.images.insert(
        later,
        DisplayResult::Rendered(DisplaySurface::from_bgra(later, 1, 1, vec![75; 4]).unwrap()),
    );
    worker.cache = Some(prefetched);
    assert!(hit(&mut worker, &session, bounds).is_none());
    let cached = &worker.cache.as_ref().unwrap().images;
    assert!(!cached.contains_key(&record));
    assert!(matches!(
        cached.get(&later),
        Some(DisplayResult::Rendered(_))
    ));

    worker.cache = Some(make());
    assert!(hit(&mut worker, &session, DisplayBounds::new(2, 1)).is_none());
    assert!(worker.cache.is_none());
    worker.cache = Some(make());
    session.revision += 1;
    assert!(hit(&mut worker, &session, bounds).is_none());
    assert!(worker.cache.is_none());
    assert!(!worker.cooldown.blocked(
        Request::new(&session, FrameId(1)).unwrap().key(),
        Instant::now()
    ));
}

#[test]
#[ignore = "requires an AVC hardware plugin and a physical decoder"]
fn device_avc_reordered_playback_and_seeks_agree() {
    use analyzer_core::FrameKind;
    use std::path::PathBuf;
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../landing/media/analyzer/gallery.mp4");
    let session = Inputs::open_file(&path).unwrap();
    let bounds = DisplayBounds::new(256, 144);
    let mut ids = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .take(40)
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 40);
    ids.sort_by_key(|&id| session.presentation_time_us(id).unwrap());
    let mut renderer = Renderer::default();
    let mut pictures = Vec::new();
    for &id in &ids {
        let (w, h, bytes) = renderer
            .render(&session, id, bounds, &mut || false)
            .unwrap_or_else(|| panic!("missing hardware display for {id:?}"))
            .into_bgra();
        assert_eq!((w, h), (256, 144));
        assert!(bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        pictures.push(bytes);
    }
    assert!(pictures.windows(2).any(|p| p[0] != p[1]));
    for i in [31, 1, 0, 22, 39] {
        let id = ids[i];
        assert!(
            renderer
                .render(&session, id, bounds, &mut || true)
                .is_none()
        );
        let mut cold = Renderer::default();
        let (_, _, bytes) = cold
            .render(&session, id, bounds, &mut || false)
            .unwrap()
            .into_bgra();
        assert_eq!(bytes, pictures[i], "seek to record {}", id.0);
    }
}

#[test]
#[ignore = "requires a physical HEVC decoder"]
fn device_rext_rejection_reports_the_backend_once_and_allows_native_fallback() {
    // This 64x64 range-extension stream is outside the advertised input
    // profiles or size limits on some devices. Others can decode it.
    let session = Inputs::from_bytes(
        "PRIVATE_clip.mp4",
        include_bytes!("../../display-source/tests/support/contradict.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap();
    let id = FrameId(1);
    let bounds = DisplayBounds::new(64, 64);
    let key = Request::new(&session, id).unwrap().key();
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let mut renderer = Renderer::default();
    assert!(
        renderer
            .render(&session, id, bounds, &mut || true)
            .is_none()
    );
    assert!(logs.contents().is_empty());
    if let Some(image) = renderer.render(&session, id, bounds, &mut || false) {
        let (w, h, _) = image.into_bgra();
        assert_eq!((w, h), (64, 64));
        assert!(logs.contents().is_empty());
        return;
    }
    assert!(renderer.cache.is_none());
    assert!(renderer.cooldown.blocked(key, Instant::now()));
    assert!(
        renderer
            .render(&session, id, bounds, &mut || false)
            .is_none()
    );
    let log = logs.contents();
    assert_eq!(
        log.matches("Hardware display unavailable").count(),
        1,
        "{log}"
    );
    assert!(
        log.contains("video.gstreamer.input_caps") || log.contains("video.gstreamer.decode"),
        "{log}"
    );
    for field in ["source=SourceId(", "revision=1", "track=0", "record=1"] {
        assert!(log.contains(field), "{log}");
    }
    assert!(!log.contains("PRIVATE"));
}

#[test]
#[ignore = "requires an HEVC Main 10 hardware plugin and a physical decoder"]
fn device_main10_uses_the_coded_hlg_signal() {
    // Two Main 10 pictures. The SPS says HLG, the container says PQ.
    // The smaller RExt fixture cannot negotiate Main 10 on D3D11 or VA.
    let session = Inputs::from_bytes(
        "hlg-main10.mp4",
        include_bytes!("../../display-source/tests/support/hlg-main10.mp4")
            .as_slice()
            .into(),
        None,
    )
    .unwrap();
    let target = FrameId(1);
    let request = Request::new(&session, target).unwrap();
    let batch = Batch::prepare(&session, &request, target, &mut || false).unwrap();
    let size = batch.input.size();
    let window::Input::Nalu(_, shape) = &batch.input else {
        panic!("expected HEVC");
    };
    assert!(matches!(
        shape.profile,
        analyzer_display_source::H26xProfile::Hevc(codec_hevc::ptl::HevcProfileTierLevel {
            general_profile_space: codec_hevc::ptl::HevcProfileSpace::General,
            general_profile_idc: codec_hevc::ptl::HevcProfileIdc::Main10,
            ..
        })
    ));
    assert_eq!(
        batch.output,
        analyzer_playback::display::PlaneFormat::P010Le
    );
    let color = request.color();
    assert!(color.conflicting());
    assert_eq!(
        color.mapping(),
        analyzer_playback::DisplayMapping::Bt2020Hlg
    );
    let bounds = DisplayBounds::new(size[0], size[1]);
    let mut frames = pipeline::decode(batch, bounds, &mut || false).unwrap();
    let (w, h, bytes) = frames
        .remove(&target)
        .unwrap()
        .surface()
        .unwrap()
        .into_bgra();
    assert_eq!([w, h], size);
    assert!(bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
    // Probe the neutral ramp against native reconstruction, including midtones
    // where accidentally applying the PQ transfer function is visible.
    for (x, level) in [
        (12, 0),
        (83, 21),
        (120, 58),
        (156, 102),
        (218, 172),
        (242, 255),
    ] {
        let start = (60 * w as usize + x) * 4;
        let pixel = &bytes[start..start + 3];
        assert!(
            pixel.iter().all(|v| v.abs_diff(level) <= 2),
            "x={x} {pixel:?}"
        );
    }
}

#[test]
fn a_cold_standalone_key_thumbnail_should_try_native_decoding_first() {
    let session = clip();
    let backend = create();
    assert!(backend.prefer_native_still(&session, FrameId(1)));
    assert!(!backend.prefer_native_still(&session, FrameId(0)));
    assert!(!backend.prefer_native_still(&session, FrameId(u32::MAX)));
}
