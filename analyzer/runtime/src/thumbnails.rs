use std::sync::atomic::{AtomicBool, Ordering};

use analyzer_app::VideoPin;
use analyzer_core::{AnalysisSession, FrameId, FrameKind};
use analyzer_playback::{
    DecodeState, VideoCursor, VideoSelection,
    display::{DisplayBounds, DisplayCursor},
};
use image::{
    Rgba, RgbaImage,
    imageops::{FilterType, resize},
};

/// The same frame can appear as a small timeline cell or a large poster.
/// Include its intended display size in the cache key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThumbnailRequest {
    Timeline(FrameId),
    Card(FrameId),
    SelectedCard(VideoPin),
    Poster(FrameId),
}

impl From<FrameId> for ThumbnailRequest {
    fn from(id: FrameId) -> Self {
        Self::Timeline(id)
    }
}

impl ThumbnailRequest {
    fn bounds(self) -> DisplayBounds {
        match self {
            Self::Timeline(_) => DisplayBounds::new(96, 54),
            Self::Card(_) | Self::SelectedCard(_) => DisplayBounds::new(256, 144),
            Self::Poster(_) => DisplayBounds::new(960, 540),
        }
    }
}

/// One result for each completed record, including unavailable pictures.
/// A cancelled in-flight request is not evidence of an unavailable picture.
/// Callers supply only the visible rows in source order. Keep one decoder for
/// adjacent pictures and never run a scan of the rest of the recording.
pub fn build<K: Copy + Into<ThumbnailRequest>>(
    playback: analyzer_playback::Playback,
    session: &AnalysisSession,
    ids: &[K],
    cancelled: &AtomicBool,
) -> Vec<(K, Option<RgbaImage>)> {
    let stopped = || cancelled.load(Ordering::Relaxed);
    let mut decoder = playback.video();
    let mut display = playback.display();
    ids.iter()
        .copied()
        .take_while(|_| !stopped())
        .map_while(|id| {
            let image = thumbnail(
                session,
                &mut decoder,
                &mut display,
                id.into(),
                ids.len() == 1,
                stopped,
            );
            (!stopped()).then_some((id, image))
        })
        .collect()
}

fn thumbnail(
    session: &AnalysisSession,
    decoder: &mut VideoCursor,
    display: &mut DisplayCursor,
    request: ThumbnailRequest,
    isolated: bool,
    stopped: impl Fn() -> bool,
) -> Option<RgbaImage> {
    let (id, selection) = match request {
        ThumbnailRequest::Timeline(id)
        | ThumbnailRequest::Card(id)
        | ThumbnailRequest::Poster(id) => (id, VideoSelection::for_record(session, id)),
        ThumbnailRequest::SelectedCard(pin) => (pin.frame, pin.selection),
    };
    let record = session.frame(id)?;
    if record.is_corrupted || !matches!(record.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
        return None;
    }
    if stopped() {
        return None;
    }
    let target = request.bounds();
    let samples = target.supersampled_2x();
    if !selection.is_record_preview(session, id) {
        if selection == VideoSelection::Default {
            return None;
        }
        let DecodeState::Ready(frame) = decoder.decode_selection(session, id, selection, &stopped)
        else {
            return None;
        };
        let (sw, sh) = samples.fit(frame.width(), frame.height())?;
        return downsample(sample_picture(&frame, sw, sh, stopped)?, target);
    }
    // Only one independent picture can take this shortcut. A batch or a
    // seek may amortize session setup across several decoder submissions.
    let native_first =
        isolated && record.kind == FrameKind::VideoKey && display.prefer_native_still(session, id);
    // Keep the same sampling grid and final filter across isolated keys,
    // hardware batches and native fallback. Even a poster fits in 1920 x 1080.
    let mut render = || {
        let src = crate::display::render(display, session, id, samples, &stopped)?;
        downsample(src, target)
    };
    if !native_first && let Some(image) = render() {
        return Some(image);
    }
    let state = (!stopped() && decoder.supports_thumbnail(session, id))
        .then(|| decoder.decode_thumbnail(session, id, &stopped));
    if stopped() {
        return None;
    }
    if native_first
        && !matches!(state, Some(DecodeState::Ready(_)))
        && let Some(image) = render()
    {
        return Some(image);
    }
    let frame = state.as_ref()?.frame()?;
    let (sw, sh) = samples.fit(frame.width(), frame.height())?;
    downsample(sample_picture(frame, sw, sh, stopped)?, target)
}

fn downsample(src: RgbaImage, target: DisplayBounds) -> Option<RgbaImage> {
    let (sw, sh) = src.dimensions();
    let (width, height) = target.fit(sw, sh)?;
    if (sw, sh) == (width, height) {
        Some(src)
    } else {
        Some(resize(&src, width, height, FilterType::Triangle))
    }
}

pub(super) fn sample_picture(
    frame: &analyzer_playback::DecodedVideoFrame,
    sw: u32,
    sh: u32,
    stopped: impl Fn() -> bool,
) -> Option<RgbaImage> {
    let mut src = RgbaImage::new(sw, sh);
    for (y, row) in src.rows_mut().enumerate() {
        if y % 16 == 0 && stopped() {
            return None;
        }
        let y = (2 * y as u32 + 1) * frame.height() / (2 * sh);
        for (x, sample) in row.enumerate() {
            let x = (2 * x as u32 + 1) * frame.width() / (2 * sw);
            let pixel = frame.probe_pixel(x, y)?;
            *sample = Rgba([
                pixel.b,
                pixel.g,
                pixel.r,
                pixel.alpha.map_or(255, |v| v.to_u8()),
            ]);
        }
    }
    Some(src)
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::ByteSource;

    fn all(session: &AnalysisSession, cancel: &AtomicBool) -> Vec<(FrameId, RgbaImage)> {
        let ids = session.frames.iter().map(|f| f.id).collect::<Vec<_>>();
        build(analyzer_decode::playback(), session, &ids, cancel)
            .into_iter()
            .filter_map(|(id, image)| Some((id, image?)))
            .collect()
    }

    #[test]
    fn sampled_preview_preserves_opacity_separately_from_colour() {
        use analyzer_playback::{
            ChannelView, ColorConversion, DecodedVideoFrame, DefaultMatrix, PlaneLayout,
            VideoPlanes,
        };
        let frame = DecodedVideoFrame {
            blocks: None,
            block_error: None,
            picture_hash: None,
            pts_ms: 0,
            label: String::new(),
            color: ColorConversion::new(Default::default(), DefaultMatrix::Bt709),
            planes: VideoPlanes::try_from_wide(
                (3, 1),
                PlaneLayout::Monochrome,
                10,
                [vec![512; 3], vec![], vec![]],
                || false,
            )
            .unwrap()
            .with_alpha(16, vec![0, 32768, 65535], || false)
            .unwrap(),
        };
        let image = sample_picture(&frame, 3, 1, || false).unwrap();
        assert_eq!(image.as_raw(), &frame.to_bgra(ChannelView::Rgb));
        assert_eq!(
            sample_picture(&frame, 1, 1, || false)
                .unwrap()
                .get_pixel(0, 0)
                .0[3],
            128
        );
    }

    #[test]
    fn preview_geometry_matches_its_surface_without_upscaling() {
        let id = FrameId(42);
        let poster = ThumbnailRequest::Poster(id);
        assert_eq!(poster.bounds().fit(3840, 2160), Some((960, 540)));
        assert_eq!(poster.bounds().fit(640, 360), Some((640, 360)));
        assert_eq!(poster.bounds().fit(1080, 1920), Some((304, 540)));
        assert_eq!(
            ThumbnailRequest::Card(id).bounds().fit(3840, 2160),
            Some((256, 144))
        );
        assert_eq!(
            ThumbnailRequest::from(id).bounds().fit(3840, 2160),
            Some((96, 54))
        );
    }

    #[test]
    fn display_thumbnails_filter_the_same_source_samples_as_native_thumbnails() {
        use analyzer_playback::display::{DisplayBackend, DisplaySurface};

        struct Stripes;
        impl DisplayBackend for Stripes {
            fn render(
                &mut self,
                _: &AnalysisSession,
                id: FrameId,
                bounds: DisplayBounds,
                _: &mut dyn FnMut() -> bool,
            ) -> Option<DisplaySurface> {
                let (w, h) = bounds.fit(192, 108)?;
                let image = RgbaImage::from_fn(w, h, |x, _| {
                    let column = (2 * x + 1) * 192 / (2 * w);
                    let value = (column % 2) as u8 * 200;
                    Rgba([value, 31, 71, 200 - value])
                });
                DisplaySurface::from_bgra(id, w, h, image.into_raw())
            }
        }

        let source = analyzer_inputs::Inputs::from_bytes(
            "test.flv",
            analyzer_decode::build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let playback = analyzer_playback::Playback::default().with_display(|| Box::new(Stripes));
        let images = build(playback, &source, &[FrameId(3)], &AtomicBool::new(false));
        let image = images[0].1.as_ref().unwrap();
        assert_eq!(image.dimensions(), (96, 54));
        // Point sampling alone would select the odd column at every output pixel.
        assert_eq!(image.get_pixel(48, 27).0, [100, 31, 71, 100]);
    }

    #[test]
    fn display_only_thumbnails_respect_the_target_and_reject_damaged_pictures() {
        let mut session = analyzer_inputs::Inputs::from_bytes(
            "test.flv",
            analyzer_decode::build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let playback = crate::display::tests::display(analyzer_playback::Playback::default());
        let id = FrameId(3);
        let requests = [
            ThumbnailRequest::Timeline(id),
            ThumbnailRequest::Card(id),
            ThumbnailRequest::Poster(id),
        ];
        let cancel = AtomicBool::new(false);
        let images = build(playback, &session, &requests, &cancel);
        for (request, image) in images {
            assert_eq!(
                image.unwrap().dimensions(),
                request.bounds().fit(1280, 720).unwrap()
            );
        }
        session.frames[3].is_error_propagated = true;
        assert!(build(playback, &session, &[id], &cancel)[0].1.is_none());
    }

    #[test]
    fn isolated_keys_can_avoid_startup_without_losing_display_only_or_batched_requests() {
        use analyzer_playback::Playback;
        use analyzer_playback::display::{DisplayBackend, DisplaySurface};

        struct Cold;
        impl DisplayBackend for Cold {
            fn prefer_native_still(&self, _: &AnalysisSession, _: FrameId) -> bool {
                true
            }

            fn render(
                &mut self,
                _: &AnalysisSession,
                id: FrameId,
                _: DisplayBounds,
                _: &mut dyn FnMut() -> bool,
            ) -> Option<DisplaySurface> {
                DisplaySurface::from_bgra(id, 1, 1, vec![1, 2, 3, 255])
            }
        }
        let bytes = include_bytes!("../../decode/tests/open_gop.h265");
        let session = analyzer_inputs::Inputs::from_source(
            ByteSource::from_bytes("sample.h265", bytes.as_slice().into()),
            analyzer_inputs::formats::HEVC_ANNEX_B,
        )
        .unwrap();
        let key = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let delta = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap()
            .id;
        let cancel = AtomicBool::new(false);
        let render = |playback, ids: &[FrameId]| {
            build(playback, &session, ids, &cancel)
                .into_iter()
                .map(|(_, image)| image.unwrap().dimensions())
                .collect::<Vec<_>>()
        };
        let native = analyzer_decode::playback();
        let combined = native.with_display(|| Box::new(Cold));
        let expected = render(native, &[key]);
        assert_ne!(expected, [(1, 1)]);
        assert_eq!(render(combined, &[key]), expected);
        assert_eq!(render(combined, &[key, delta]), [(1, 1), (1, 1)]);
        assert_eq!(render(combined, &[delta]), [(1, 1)]);
        assert_eq!(
            render(Playback::default().with_display(|| Box::new(Cold)), &[key]),
            [(1, 1)]
        );
        cancel.store(true, Ordering::Relaxed);
        assert!(render(combined, &[key]).is_empty());
    }

    #[test]
    fn only_requested_rows_are_returned_including_unavailable_pictures() {
        let session = analyzer_inputs::Inputs::from_bytes(
            "demo.flv",
            analyzer_decode::build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let ids = [FrameId(16), FrameId(0), FrameId(3), FrameId(u32::MAX)];
        let results = build(
            analyzer_decode::playback(),
            &session,
            &ids,
            &AtomicBool::new(false),
        );
        assert!(results.iter().map(|(id, _)| *id).eq(ids));
        assert!(results[1].1.is_none() && results[2].1.is_some() && results[3].1.is_none());
    }

    #[test]
    fn cancellation_during_a_request_does_not_cache_a_missing_picture() {
        #[derive(Clone, Copy)]
        struct Request<'a>(FrameId, Option<&'a AtomicBool>);
        impl From<Request<'_>> for ThumbnailRequest {
            fn from(request: Request<'_>) -> Self {
                if let Some(stop) = request.1 {
                    stop.store(true, Ordering::Relaxed);
                }
                request.0.into()
            }
        }
        let session = analyzer_inputs::Inputs::from_bytes(
            "demo.flv",
            analyzer_decode::build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let cancel = AtomicBool::new(false);
        let requests = [
            Request(FrameId(0), None),
            Request(FrameId(3), Some(&cancel)),
            Request(FrameId(5), None),
        ];
        let results = build(analyzer_decode::playback(), &session, &requests, &cancel);
        assert!(cancel.load(Ordering::Relaxed));
        assert!(matches!(
            results.as_slice(),
            [(Request(FrameId(0), _), None)]
        ));
    }

    #[test]
    fn hevc_thumbnails_skip_random_access_leading_pictures_and_damage() {
        // Begin at the second VPS. Without the preceding GOP the CRA is
        // still decodable, but its three leading RASLs must not be output.
        let stream = include_bytes!("../../decode/tests/open_gop.h265");
        let source = ByteSource::from_bytes("cra.h265", (&stream[260..]).into());
        let mut session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let expected = [FrameId(3), FrameId(7)];
        let images = all(&session, &AtomicBool::new(false));
        assert!(images.iter().map(|(id, _)| *id).eq(expected));
        assert_ne!(images[0].1, images[1].1);
        session.frames[7].is_corrupted = true;
        assert!(
            all(&session, &AtomicBool::new(false))
                .iter()
                .map(|(id, _)| *id)
                .eq([FrameId(3)])
        );
        assert!(all(&session, &AtomicBool::new(true)).is_empty());
    }

    #[test]
    fn hevc_thumbnails_ignore_pictures_before_the_first_irap() {
        let stream = include_bytes!("../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("full.h265", stream.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let key = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let mut partial = stream.to_vec();
        partial.drain(key.byte_range.clone());
        let source = ByteSource::from_bytes("partial.h265", partial.into());
        let gap =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        assert!(gap.frames.iter().any(|f| f.kind == FrameKind::VideoDelta));
        assert!(all(&gap, &AtomicBool::new(false)).is_empty());
    }

    #[test]
    fn vp8_surfaces_share_real_pixels_and_skip_invisible_updates() {
        use analyzer_decode::{ChannelView, VideoDecoder};
        let mut bytes = include_bytes!("../../decode/tests/vp8.ivf").to_vec();
        let original =
            analyzer_inputs::Inputs::from_bytes("vp8.ivf", bytes.clone().into(), None).unwrap();
        bytes[original.frames[1].payload_range.start] &= !0x10;
        let s = analyzer_inputs::Inputs::from_bytes("vp8.ivf", bytes.into(), None).unwrap();
        let playback = analyzer_decode::playback();
        let target = FrameId(2);
        let preview = playback.video().decode_frame(&s, target);
        let bgra = preview.frame().unwrap().to_bgra(ChannelView::Rgb);
        let requests = [
            ThumbnailRequest::Timeline,
            ThumbnailRequest::Card,
            ThumbnailRequest::Poster,
        ]
        .into_iter()
        .flat_map(|request| [request(FrameId(1)), request(target)])
        .collect::<Vec<_>>();
        let images = build(playback, &s, &requests, &AtomicBool::new(false));
        assert_eq!(images.len(), 6);
        for pair in images.as_chunks::<2>().0 {
            assert!(pair[0].1.is_none());
            assert_eq!(pair[1].1.as_ref().unwrap().as_raw(), &bgra);
        }
    }

    #[test]
    fn excluded_trigger_only_has_a_thumbnail_for_the_visible_occurrence() {
        use analyzer_inputs::demo::{build_edited_av2_mp4, edited_pair::edited_pair};
        for bytes in [
            build_edited_av2_mp4(&[(40, 80)], true),
            edited_pair([(40, 7200); 2], 10_800),
        ] {
            let s = analyzer_inputs::Inputs::from_bytes("edit.mp4", bytes, None).unwrap();
            let g = s.presentation();
            let event = g
                .displays()
                .iter()
                .find(|e| !g.is_auxiliary_display(e.id))
                .unwrap();
            let id = g.action(event.trigger).unwrap().record;
            assert!(g.clock_excluded(id));
            let playback = analyzer_decode::playback();
            assert!(!playback.video().supports_thumbnail(&s, id));
            let chosen = ThumbnailRequest::SelectedCard(VideoPin {
                frame: id,
                selection: VideoSelection::Display(event.id),
            });
            let ids = [
                chosen,
                ThumbnailRequest::Timeline(id),
                ThumbnailRequest::Card(id),
                ThumbnailRequest::Poster(id),
                chosen,
            ];
            let images = build(playback, &s, &ids, &AtomicBool::new(false));
            assert_eq!(images.len(), ids.len());
            assert!(images[1..4].iter().all(|(_, image)| image.is_none()));
            assert_eq!(images[0].1.as_ref().unwrap(), images[4].1.as_ref().unwrap());
        }
    }

    #[test]
    fn av2_cards_keep_sibling_outputs_and_the_record_default_separate() {
        use analyzer_core::presentation::DisplayEventId;
        use analyzer_playback::ChannelView;
        let bytes = include_bytes!("../../inputs/tests/svt-av2.ivf");
        let session =
            analyzer_inputs::Inputs::from_bytes("svt-av2.ivf", bytes.as_slice().into(), None)
                .unwrap();
        let playback = analyzer_decode::playback();
        let card = |frame, id| {
            ThumbnailRequest::SelectedCard(VideoPin {
                frame: FrameId(frame),
                selection: VideoSelection::Display(DisplayEventId(id)),
            })
        };
        let ids = [
            card(1, 1),
            card(1, 2),
            ThumbnailRequest::Card(FrameId(1)),
            card(0, 1),
        ];
        let images = build(playback, &session, &ids, &AtomicBool::new(false));
        assert_eq!(images.len(), ids.len());
        for (index, id) in [1, 2].into_iter().enumerate() {
            let preview = playback.video().decode_selection(
                &session,
                FrameId(1),
                VideoSelection::Display(DisplayEventId(id)),
                || false,
            );
            assert_eq!(
                images[index].1.as_ref().unwrap().as_raw(),
                &preview.frame().unwrap().to_bgra(ChannelView::Rgb)
            );
        }
        assert_ne!(images[0].1, images[1].1);
        assert_eq!(images[1].1, images[2].1);
        assert!(images[3].1.is_none());
    }

    #[test]
    fn card_poster_and_timeline_resolve_redisplay_to_the_source_picture() {
        check_redisplay(include_bytes!("../../decode/tests/vp9-refs.ivf"), 4, 5);
        check_redisplay(include_bytes!("../../decode/tests/av1-ref.ivf"), 2, 0);
    }
    fn check_redisplay(bytes: &'static [u8], trigger: u32, repeat: u32) {
        use analyzer_playback::{ChannelView, VideoDecoder};
        let s = analyzer_inputs::Inputs::from_bytes("refs.ivf", bytes.into(), None).unwrap();
        let playback = analyzer_decode::playback();
        let requests = [
            ThumbnailRequest::Timeline,
            ThumbnailRequest::Card,
            ThumbnailRequest::Poster,
        ]
        .into_iter()
        .flat_map(|request| [0, 1, trigger, repeat].map(|i| request(FrameId(i))))
        .collect::<Vec<_>>();
        let images = build(playback, &s, &requests, &AtomicBool::new(false));
        assert_eq!(images.len(), 12);
        for group in images.as_chunks::<4>().0 {
            assert!(group.iter().all(|(_, image)| image.is_some()));
            assert_eq!(group[0].1, group[3].1);
            assert_ne!(group[1].1, group[2].1);
        }
        let preview = playback.video().decode_frame(&s, FrameId(trigger));
        assert_eq!(
            images[6].1.as_ref().unwrap().as_raw(),
            &preview.frame().unwrap().to_bgra(ChannelView::Rgb)
        );
    }

    #[test]
    fn thumbnails_require_real_decode_and_honor_cancellation() {
        let mut session = analyzer_inputs::Inputs::from_bytes(
            "demo.flv",
            analyzer_decode::build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let token = AtomicBool::new(true);
        assert!(all(&session, &token).is_empty());
        token.store(false, Ordering::Relaxed);
        let images = all(&session, &token);
        assert!(!images.is_empty());
        assert!(
            images
                .iter()
                .all(|(_, image)| image.width() <= 96 && image.height() <= 54)
        );
        for frame in &mut session.frames {
            frame.codec = analyzer_core::CodecKind::Unknown("no-decoder".into());
        }
        assert!(all(&session, &token).is_empty());
    }
}
