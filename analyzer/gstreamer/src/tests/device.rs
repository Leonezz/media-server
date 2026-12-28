//! Opt-in hardware validation. Drive the device directly so a native
//! fallback cannot make an unsupported plugin or a bad output look correct.
use std::{path::Path, process::Command, sync::atomic::AtomicBool};

use analyzer_core::{AnalysisSession, FrameId, FrameKind, presentation::ActionKind};
use analyzer_decode::{DecodeState, VideoDecoder, playback};
use analyzer_display_source::{FrameProfile, Request};
use analyzer_inputs::Inputs;
use analyzer_playback::{
    ChannelView, Playback,
    display::{DisplayBackend, DisplayBounds, DisplaySurface, PlaneFormat},
};

use analyzer_runtime::thumbnails;

use crate::{
    Renderer, pipeline,
    window::{Batch, Input},
};

fn ffmpeg(dir: &Path, args: &[&str]) {
    let status = Command::new("ffmpeg")
        .current_dir(dir)
        .args(["-v", "error", "-nostdin", "-y", "-filter_threads", "1"])
        .args(args)
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg {args:?}");
}

fn generate(dir: &Path, profile: FrameProfile, delayed: bool) {
    use FrameProfile::*;
    let codec = match profile {
        Vp8 => "libvpx",
        Vp9Profile0 | Vp9Profile2Ten | Vp9Profile2Twelve => "libvpx-vp9",
        Av1Main8 | Av1Main10 => "libaom-av1",
    };
    // A finite source flushes the first-pass encoder's EOS statistics.
    let pixel = match profile.depth() {
        8 => "yuv420p",
        10 => "yuv420p10le",
        12 => "yuv420p12le",
        _ => unreachable!(),
    };
    let duration = if delayed { 2 } else { 1 };
    let source = format!("testsrc2=size=256x160:rate=12:duration={duration},format={pixel}");
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        &source,
        "-c:v",
        codec,
        "-b:v",
        "300k",
        "-crf",
        "30",
        "-threads",
        "2",
        "-g",
        if delayed { "24" } else { "6" },
        "-lag-in-frames",
        if delayed { "16" } else { "0" },
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-colorspace",
        "bt709",
    ];
    if codec == "libaom-av1" {
        args.extend(["-cpu-used", "7"]);
    } else {
        args.extend([
            "-auto-alt-ref",
            if delayed { "1" } else { "0" },
            "-deadline",
            "good",
            "-cpu-used",
            "4",
        ]);
        if delayed {
            let mut pass = args.clone();
            pass.extend(["-pass", "1", "-f", "null", "-"]);
            ffmpeg(dir, &pass);
            args.extend(["-pass", "2"]);
        }
    }
    args.push("source.webm");
    ffmpeg(dir, &args);
    if profile != Vp8 {
        ffmpeg(dir, &["-i", "source.webm", "-c", "copy", "source.mp4"]);
    }
}

fn compare(
    image: DisplaySurface,
    expected: &[u8],
    id: FrameId,
    bounds: DisplayBounds,
    [source_w, source_h]: [u32; 2],
) {
    let (width, height, bytes) = image.into_bgra();
    assert_eq!(Some((width, height)), bounds.fit(source_w, source_h));
    let (source_w, source_h) = (source_w as usize, source_h as usize);
    assert_eq!(expected.len(), source_w * source_h * 4);
    let width = width as usize;
    let height = height as usize;
    let mut differences = 0;
    let mut peak = 0;
    for (index, bgra) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let x = (2 * (index % width) + 1) * source_w / (2 * width);
        let y = (2 * (index / width) + 1) * source_h / (2 * height);
        let start = 4 * (y * source_w + x);
        let original = &expected[start..start + 4];
        differences += usize::from(bgra != original);
        for (a, b) in bgra.iter().zip(original) {
            peak = peak.max(a.abs_diff(*b));
        }
    }
    assert_eq!(differences, 0, "{id:?} {bounds:?}, peak difference {peak}");
}

fn check(
    session: &AnalysisSession,
    profile: FrameProfile,
    delayed: bool,
    independent: Option<Vec<u8>>,
) {
    let index = session.presentation();
    let displays = session
        .frames
        .iter()
        .filter_map(|f| {
            (matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                && index.has_display(f.id) == Some(true))
            .then_some(f.id)
        })
        .collect::<Vec<_>>();
    assert_eq!(displays.len(), if delayed { 24 } else { 12 });
    let hidden = index
        .actions()
        .iter()
        .filter(|a| matches!(a.kind, ActionKind::Reconstruct(_)) && a.display.is_none())
        .count();
    let repeats = index
        .actions()
        .iter()
        .filter(|a| matches!(a.kind, ActionKind::ShowExisting { .. }))
        .count();
    if delayed {
        assert!(
            hidden > 0,
            "encoder produced no hidden {profile:?} references"
        );
        if matches!(profile, FrameProfile::Av1Main8 | FrameProfile::Av1Main10) {
            assert!(repeats > 0, "encoder produced no show_existing_frame");
        }
    }
    let mut references = std::collections::HashMap::new();
    let mut native = playback().video();
    for (ordinal, &id) in displays.iter().enumerate() {
        let state = native.decode_frame(session, id);
        let DecodeState::Ready(frame) = state else {
            panic!("native record {id:?}: {state:?}");
        };
        assert_eq!((frame.width(), frame.height()), (256, 160));
        if let Some(raw) = &independent {
            let planes = frame.planes.as_u16().unwrap();
            let plane_len = 256 * 160 * 3 / 2;
            let start = ordinal * 2 * plane_len;
            let pixels = &raw[start..start + 2 * plane_len];
            assert!(
                planes.iter().flatten().copied().eq(pixels
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&p| u16::from_le_bytes(p))),
                "libvpx disagrees with native at {id:?}"
            );
        }
        references.insert(id, frame.to_bgra(ChannelView::Rgb));
    }
    // Every record, then a backward seek on a different grid. Check
    // individual batches and their prefetched displays against native RGB.
    let full = DisplayBounds::new(256, 160);
    let mut remaining = displays
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    while let Some(&id) = remaining.first() {
        let request = Request::new(session, id).unwrap_or_else(|| panic!("request {id:?}"));
        let batch = Batch::prepare(session, &request, id, &mut || false)
            .unwrap_or_else(|| panic!("batch {id:?} from {:?}", request.anchor()));
        assert!(matches!(batch.input, Input::Frame(shape) if shape.profile == profile));
        let factory = pipeline::factory(&batch.input).unwrap();
        let output = batch.output;
        let size = batch.input.size();
        if id == displays[0] {
            let interrupted = Batch::prepare(session, &request, id, &mut || false).unwrap();
            let mut checks = 0;
            assert!(matches!(
                pipeline::decode(interrupted, full, &mut || {
                    checks += 1;
                    checks >= 4
                }),
                Err(crate::Failure::Cancelled)
            ));
        }
        let images = pipeline::decode(batch, full, &mut || false)
            .unwrap_or_else(|e| panic!("{factory}, {id:?}: {e:?}"));
        assert!(images.contains_key(&id));
        eprintln!(
            "{profile:?} {factory} {output:?} {size:?} start={id:?} images={} hidden={hidden} redisplays={repeats}",
            images.len()
        );
        for (record, image) in images {
            assert!(remaining.remove(&record));
            compare(
                image.surface().unwrap(),
                &references[&record],
                record,
                full,
                size,
            );
        }
    }
    check_thumbnails(session, &displays, &references, [256, 160]);
}

fn check_thumbnails(
    session: &AnalysisSession,
    displays: &[FrameId],
    references: &std::collections::HashMap<FrameId, Vec<u8>>,
    size: [u32; 2],
) {
    let thumb = DisplayBounds::new(63, 41);
    let mut renderer = Renderer::default();
    for slot in [displays.len() - 1, 0, 1, 7, 3] {
        let id = displays[slot];
        assert!(renderer.render(session, id, thumb, &mut || true).is_none());
        let image = renderer
            .render(session, id, thumb, &mut || false)
            .unwrap_or_else(|| panic!("thumbnail {id:?}"));
        compare(image, &references[&id], id, thumb, size);
    }
    // Exercise the runtime's actual supersampling and final thumbnail
    // filter. The hardware-only run has no native provider to fall back to.
    let slots = [displays.len() - 1, 0, 1, 7, 3].map(|i| displays[i]);
    let stopped = AtomicBool::new(false);
    let hardware = Playback::default().with_display(crate::create);
    assert!(hardware.is_empty());
    let expected = thumbnails::build(playback(), session, &slots, &stopped);
    let actual = thumbnails::build(hardware, session, &slots, &stopped);
    assert_eq!(actual.len(), slots.len());
    assert_eq!(expected.len(), slots.len());
    for ((id, image), (reference, pixels)) in actual.into_iter().zip(expected) {
        assert_eq!(id, reference);
        let hardware = image.unwrap();
        let native = pixels.unwrap();
        assert_eq!(hardware.dimensions(), native.dimensions());
        assert!(
            hardware.as_raw() == native.as_raw(),
            "filtered thumbnail {id:?}"
        );
    }
}

#[test]
#[ignore = "requires an AVC hardware plugin that decodes frames in field-capable sequences"]
fn avc_frame_in_field_sequence() {
    // Alternating luma and Cb lines expose swapped fields and an incorrect
    // field-based chroma lookup. Two GOPs include reordered B frames.
    let bytes = include_bytes!("../../../display-source/tests/support/avc-frame.mp4").as_slice();
    let session = Inputs::from_bytes("frame.mp4", bytes.into(), None).unwrap();
    let mut ids = session
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 12);
    ids.sort_by_key(|&id| session.presentation_time_us(id).unwrap());
    assert!(!ids.is_sorted());
    check_nalu(&session, &ids);
}

#[test]
#[ignore = "requires a device that returns paired AVC fields as a full-size surface"]
fn avc_paired_fields() {
    // JM 19, High profile, two IDR intervals. Every top and bottom
    // field has different luma and chroma and a distinct MP4 clock.
    let bytes = include_bytes!("../../../display-source/tests/support/avc-fields.mp4").as_slice();
    let session = Inputs::from_bytes("fields.mp4", bytes.into(), None).unwrap();
    let ids = session
        .frames
        .iter()
        .filter(|f| session.picture_continuation(f.id).is_some())
        .map(|f| f.id)
        .collect::<Vec<_>>();
    assert_eq!(ids.len(), 12);
    // Change only bottom_field_flag on each slice. Both fields keep
    // their clocks and prediction order, but exchange physical lines.
    // FFmpeg verifies the row swap in all three component planes.
    let mut bottom = bytes.to_vec();
    let decoder = playback();
    for id in &ids {
        let picture = session.picture_references(*id).unwrap();
        assert_eq!(picture.slices.len(), 2);
        for slice in &picture.slices {
            let unit = session.sub_unit(slice.sub_unit_id).unwrap();
            let inspect = decoder.unit_inspector(&session, unit.id).unwrap();
            let view = inspect(&session, unit, None, &mut || false).unwrap();
            let bit = view
                .tree
                .find_by_path("slice_header.bottom_field_flag")
                .unwrap()
                .span
                .start
                .to_wire_bits() as usize;
            bottom[unit.byte_range.start + bit / 8] ^= 0x80 >> (bit % 8);
        }
    }
    let bottom = Inputs::from_bytes("bottom.mp4", bottom.into(), None).unwrap();
    for (s, first) in [
        (&session, analyzer_core::FieldParity::Top),
        (&bottom, analyzer_core::FieldParity::Bottom),
    ] {
        let request = Request::new(s, ids[0]).unwrap();
        assert_eq!(
            request.h26x_layout().unwrap().scan,
            analyzer_display_source::FrameScan::AvcFieldPair(first)
        );
        let batch = Batch::prepare(s, &request, ids[0], &mut || false).unwrap();
        assert_eq!(batch.units.len(), 12);
        let images = pipeline::decode(batch, DisplayBounds::new(256, 160), &mut || false).unwrap();
        assert_eq!(images.len(), 6);
        for id in &ids[..6] {
            assert!(images.contains_key(id));
            assert!(!images.contains_key(&s.picture_continuation(*id).unwrap()));
        }
        check_nalu(s, &ids);
    }
}

fn check_nalu(session: &AnalysisSession, ids: &[FrameId]) {
    let mut references = std::collections::HashMap::new();
    let mut native = playback().video();
    let mut renderer = Renderer::default();
    let request = Request::new(session, ids[0]).unwrap();
    let batch = Batch::prepare(session, &request, ids[0], &mut || false).unwrap();
    let size = batch.input.size();
    let bounds = DisplayBounds::new(size[0], size[1]);
    eprintln!(
        "H.26x display on {}",
        pipeline::factory(&batch.input).unwrap()
    );
    for &id in ids {
        let state = native.decode_frame(session, id);
        let DecodeState::Ready(frame) = state else {
            panic!("native record {id:?}: {state:?}");
        };
        let expected = frame.to_bgra(ChannelView::Rgb);
        let image = renderer
            .render(session, id, bounds, &mut || false)
            .unwrap_or_else(|| panic!("hardware record {id:?}"));
        compare(image, &expected, id, bounds, size);
        references.insert(id, expected);
    }
    for i in [11, 0, 7, 2, 9] {
        let id = ids[i];
        let image = Renderer::default()
            .render(session, id, bounds, &mut || false)
            .unwrap();
        compare(image, &references[&id], id, bounds, size);
    }
    check_thumbnails(session, ids, &references, size);
}

fn exercise(profile: FrameProfile, delayed: bool) {
    let dir = tempfile::tempdir().unwrap();
    generate(dir.path(), profile, delayed);
    let mut files = vec!["source.webm"];
    if profile != FrameProfile::Vp8 {
        files.push("source.mp4");
    }
    if matches!(profile, FrameProfile::Av1Main8 | FrameProfile::Av1Main10) && !delayed {
        // Keep the av1C record and remove all in-band sequence headers.
        ffmpeg(
            dir.path(),
            &[
                "-i",
                "source.mp4",
                "-c",
                "copy",
                "-bsf:v",
                "filter_units=remove_types=1",
                "config-only.mp4",
            ],
        );
        files.push("config-only.mp4");
    }
    for name in files {
        eprintln!("checking {profile:?} {name}, delayed={delayed}");
        let session = Inputs::open_file(dir.path().join(name)).unwrap();
        if name == "config-only.mp4" {
            assert!(
                session
                    .frames
                    .iter()
                    .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
                    .all(|f| {
                        f.sub_units.iter().all(|id| {
                            session.sub_unit(*id).unwrap().kind
                                != analyzer_inputs::units::AV1_SEQUENCE_HEADER
                        })
                    }),
                "in-band sequence header survived the filter"
            );
        }
        let independent = if matches!(
            profile,
            FrameProfile::Vp9Profile2Ten | FrameProfile::Vp9Profile2Twelve
        ) {
            let pixel = format!("yuv420p{}le", profile.depth());
            let output = Command::new("ffmpeg")
                .current_dir(dir.path())
                .args([
                    "-v",
                    "error",
                    "-nostdin",
                    "-c:v",
                    "libvpx-vp9",
                    "-i",
                    name,
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    &pixel,
                    "-",
                ])
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output.status);
            eprintln!("libvpx raw bytes: {}", output.stdout.len());
            Some(output.stdout)
        } else {
            None
        };
        check(&session, profile, delayed, independent);
        if name == "config-only.mp4" {
            let track = session.frames.last().unwrap().track_id;
            let selected = analyzer_inputs::RecordingOptions::default()
                .with_av1_operating_point(track, Default::default())
                .index_source(session.source, session.format)
                .unwrap();
            check(&selected, profile, delayed, None);
        }
    }
}

#[test]
#[ignore = "requires ffmpeg with libaom, including on systems without an AV1 plugin"]
fn av1_playback_survives_an_unavailable_device() {
    let dir = tempfile::tempdir().unwrap();
    generate(dir.path(), FrameProfile::Av1Main8, false);
    let s = Inputs::open_file(dir.path().join("source.webm")).unwrap();
    let ids = [FrameId(1), FrameId(2), FrameId(10)];
    let stopped = AtomicBool::new(false);
    let expected = thumbnails::build(playback(), &s, &ids, &stopped);
    let combined = playback().with_display(crate::create);
    assert!(combined.same_set(playback()));
    let actual = thumbnails::build(combined, &s, &ids, &stopped);
    assert_eq!(expected.len(), ids.len());
    assert!(expected.iter().all(|(_, image)| image.is_some()));
    assert!(actual == expected);
    let request = Request::new(&s, ids[0]).unwrap();
    let batch = Batch::prepare(&s, &request, ids[0], &mut || false).unwrap();
    let Some(name) = pipeline::factory(&batch.input) else {
        return;
    };
    gstreamer::init().unwrap();
    if gstreamer::ElementFactory::find(name).is_none() {
        let mut renderer = Renderer::default();
        assert!(
            renderer
                .render(&s, ids[0], DisplayBounds::new(96, 54), &mut || false)
                .is_none()
        );
        assert!(
            renderer
                .cooldown
                .blocked(request.key(), std::time::Instant::now())
        );
        assert!(renderer.cache.is_none());
        eprintln!("{name} unavailable, native fallback verified");
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires ffmpeg, libvpx and VA VP9 decoding"]
fn black_va_picture_does_not_poison_prefetch_or_cool_down_the_track() {
    let dir = tempfile::tempdir().unwrap();
    ffmpeg(
        dir.path(),
        &[
            "-f",
            "lavfi",
            "-i",
            "nullsrc=size=256x160:rate=12:duration=0.5,geq=lum='if(eq(N,1),0,96)':cb=128:cr=128",
            "-c:v",
            "libvpx-vp9",
            "-lossless",
            "1",
            "-g",
            "12",
            "-keyint_min",
            "12",
            "-lag-in-frames",
            "0",
            "-auto-alt-ref",
            "0",
            "-threads",
            "2",
            "-color_range",
            "pc",
            "-colorspace",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_primaries",
            "bt709",
            "black.webm",
        ],
    );
    let session = Inputs::open_file(dir.path().join("black.webm")).unwrap();
    let ids: Vec<_> = session
        .frames
        .iter()
        .filter(|f| session.presentation().has_display(f.id) == Some(true))
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 6);
    let request = Request::new(&session, ids[0]).unwrap();
    let bounds = DisplayBounds::new(256, 160);
    let mut worker = Renderer::default();
    let mut native = playback().video();
    for (i, &id) in ids.iter().enumerate() {
        let DecodeState::Ready(frame) = native.decode_frame(&session, id) else {
            panic!("missing native reference {id:?}");
        };
        let expected = frame.to_bgra(ChannelView::Rgb);
        // The first batch covers all six images. A missing black
        // surface is a cached fallback decision, not a cache miss.
        let mut checks = 0;
        let output = worker.render(&session, id, bounds, &mut || {
            checks += 1;
            i > 0 && checks > 2
        });
        if i > 0 {
            assert!(checks <= 2, "reopened the device at {id:?}");
        }
        // A system-memory backend may return a verified black image.
        // VA readback that remains ambiguous must fall back only here.
        if i == 1 {
            assert!(expected.as_chunks::<4>().0.iter().all(|p| p[..3] == [0; 3]));
            if let Some(image) = output {
                compare(image, &expected, id, bounds, [256, 160]);
            } else {
                eprintln!("VA full-range black fell back only at {id:?}");
            }
        } else {
            compare(output.unwrap(), &expected, id, bounds, [256, 160]);
        }
        if i <= 1 {
            assert!(worker.cache.as_ref().unwrap().images.contains_key(&ids[2]));
        }
        assert!(
            !worker
                .cooldown
                .blocked(request.key(), std::time::Instant::now())
        );
    }

    // A cold seek directly to the black picture still keeps the next
    // verified frame. It must be reusable without a second device batch.
    let mut seek = Renderer::default();
    let _ = seek.render(&session, ids[1], bounds, &mut || false);
    assert!(seek.cache.as_ref().unwrap().images.contains_key(&ids[2]));
    let mut checks = 0;
    let next = seek.render(&session, ids[2], bounds, &mut || {
        checks += 1;
        checks > 2
    });
    assert!(next.is_some());
}

#[test]
#[ignore = "requires ffmpeg, libvpx and a VP8 hardware decoder"]
fn vp8() {
    exercise(FrameProfile::Vp8, false);
    exercise(FrameProfile::Vp8, true);
}

#[test]
#[ignore = "requires ffmpeg, libvpx and VP9 Profile 0 hardware"]
fn vp9_8() {
    exercise(FrameProfile::Vp9Profile0, false);
    exercise(FrameProfile::Vp9Profile0, true);
}

#[test]
#[ignore = "requires ffmpeg, libvpx and VP9 Profile 2 hardware"]
fn vp9_10() {
    exercise(FrameProfile::Vp9Profile2Ten, false);
    exercise(FrameProfile::Vp9Profile2Ten, true);
}

#[test]
#[ignore = "requires ffmpeg, libvpx and Windows NVDEC VP9 Profile 2 12-bit hardware"]
fn nvdec_vp9_12() {
    exercise(FrameProfile::Vp9Profile2Twelve, false);
    exercise(FrameProfile::Vp9Profile2Twelve, true);
}

#[test]
#[ignore = "requires ffmpeg, libx264 and libx265"]
fn unsupported_sampling_declines_before_reading_any_preroll_or_prefetch() {
    let dir = tempfile::tempdir().unwrap();
    let check = |session: AnalysisSession| {
        let target = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap()
            .id;
        let request = Request::new(&session, target).unwrap();
        assert!(request.h26x_layout().is_some());
        assert!(
            Batch::prepare(&session, &request, target, &mut || {
                panic!("entered the sample loop for an unsupported grid")
            })
            .is_none()
        );
    };
    check(hevc_clip(dir.path(), "yuv422p10le", "256x160"));
    for pixel in ["yuv422p", "yuv444p"] {
        let source = format!("testsrc2=size=256x160:rate=4:duration=1,format={pixel}");
        ffmpeg(
            dir.path(),
            &[
                "-f", "lavfi", "-i", &source, "-c:v", "libx264", "-threads", "1", "avc.mp4",
            ],
        );
        check(Inputs::open_file(dir.path().join("avc.mp4")).unwrap());
    }
}

fn hevc_clip(dir: &Path, pixel: &str, size: &str) -> AnalysisSession {
    let source = format!("testsrc2=size={size}:rate=12:duration=1,format={pixel}");
    ffmpeg(
        dir,
        &[
            "-f",
            "lavfi",
            "-i",
            &source,
            "-c:v",
            "libx265",
            "-x265-params",
            "keyint=6:min-keyint=6:scenecut=0:open-gop=0:log-level=error:pools=2:bframes=2",
            "-colorspace",
            "bt709",
            "-color_primaries",
            "bt709",
            "-color_trc",
            "bt709",
            "-color_range",
            "tv",
            "-tag:v",
            "hvc1",
            "hevc.mp4",
        ],
    );
    Inputs::open_file(dir.join("hevc.mp4")).unwrap()
}

fn check_nvdec_hevc(pixel: &str, size: &str, profile: &str, expected: PlaneFormat) {
    let dir = tempfile::tempdir().unwrap();
    let s = hevc_clip(dir.path(), pixel, size);
    let mut ids: Vec<_> = s
        .frames
        .iter()
        .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
        .map(|f| f.id)
        .collect();
    assert_eq!(ids.len(), 12);
    ids.sort_by_key(|&id| s.presentation_time_us(id).unwrap());
    assert!(!ids.is_sorted());
    let request = Request::new(&s, ids[0]).unwrap();
    let batch = Batch::prepare(&s, &request, ids[0], &mut || false).unwrap();
    assert_eq!(batch.output, expected);
    assert_eq!(pipeline::factory(&batch.input), Some("nvh265dec"));
    gstreamer::init().unwrap();
    let caps = crate::caps::input(&batch);
    assert_eq!(
        caps.structure(0).unwrap().get::<&str>("profile").unwrap(),
        profile
    );
    eprintln!("{profile} {pixel} {size} {expected:?}");
    check_nalu(&s, &ids);
}

#[test]
#[ignore = "requires ffmpeg, libx265 and Windows NVDEC HEVC Main 12 hardware"]
fn nvdec_hevc_main_12() {
    check_nvdec_hevc("yuv420p12le", "256x160", "main-12", PlaneFormat::P012Le);
}

#[test]
#[ignore = "requires ffmpeg, multilib libx265 and Windows NVDEC HEVC 4:4:4 hardware"]
fn nvdec_hevc_444() {
    for (pixel, profile, output) in [
        ("yuv444p", "main-444", PlaneFormat::Y444),
        ("yuv444p10le", "main-444-10", PlaneFormat::Y444TenLe),
        ("yuv444p12le", "main-444-12", PlaneFormat::Y444TwelveLe),
    ] {
        for size in ["256x160", "258x162"] {
            check_nvdec_hevc(pixel, size, profile, output);
        }
    }
}

#[test]
#[ignore = "requires ffmpeg with 12-bit libvpx, including on systems without NVDEC"]
fn twelve_bit_thumbnails_survive_an_unavailable_device() {
    let dir = tempfile::tempdir().unwrap();
    generate(dir.path(), FrameProfile::Vp9Profile2Twelve, false);
    let s = Inputs::open_file(dir.path().join("source.webm")).unwrap();
    let ids = [FrameId(0), FrameId(1), FrameId(10)];
    let stopped = AtomicBool::new(false);
    let expected = thumbnails::build(playback(), &s, &ids, &stopped);
    let combined = playback().with_display(crate::create);
    let actual = thumbnails::build(combined, &s, &ids, &stopped);
    assert_eq!(expected.len(), ids.len());
    assert!(expected.iter().all(|(_, image)| image.is_some()));
    assert!(actual == expected);
    let request = Request::new(&s, ids[0]).unwrap();
    let batch = Batch::prepare(&s, &request, ids[0], &mut || false).unwrap();
    if pipeline::factory(&batch.input).is_none() {
        assert!(matches!(
            pipeline::decode(batch, DisplayBounds::new(96, 54), &mut || false),
            Err(crate::Failure::UnsupportedProfile)
        ));
    }
}

#[test]
#[ignore = "requires ffmpeg, libaom and AV1 Main hardware"]
fn av1_8() {
    exercise(FrameProfile::Av1Main8, false);
    exercise(FrameProfile::Av1Main8, true);
}

#[test]
#[ignore = "requires ffmpeg, libaom and AV1 Main 10 hardware"]
fn av1_10() {
    exercise(FrameProfile::Av1Main10, false);
    exercise(FrameProfile::Av1Main10, true);
}
