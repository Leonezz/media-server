use std::sync::atomic::{AtomicBool, Ordering};

use analyzer_core::{AnalysisSession, CodecKind, FrameId, FrameKind};
use analyzer_decode::HybridVideoDecoder;
use image::{
    Rgba, RgbaImage,
    imageops::{FilterType, resize},
};

const MAX_THUMBNAILS: usize = 48;

pub fn build(session: &AnalysisSession, cancelled: &AtomicBool) -> Vec<(FrameId, RgbaImage)> {
    let stopped = || cancelled.load(Ordering::Relaxed);
    let mut decoder = HybridVideoDecoder::new();
    let mut images = Vec::new();
    for id in sample_ids(session, stopped) {
        if stopped() {
            break;
        }
        let state = decoder.decode_thumbnail(session, id, stopped);
        let Some(frame) = state.frame() else {
            continue;
        };
        if stopped() {
            break;
        }
        let scale = (96.0 / frame.width as f32)
            .min(54.0 / frame.height as f32)
            .min(1.0);
        let width = ((frame.width as f32 * scale).round() as u32).max(1);
        let height = ((frame.height as f32 * scale).round() as u32).max(1);
        // Sample at twice the thumbnail resolution. This avoids allocating and
        // converting a full-size BGRA image for every 4K/8K keyframe.
        let sw = (2 * width).min(frame.width);
        let sh = (2 * height).min(frame.height);
        let src = RgbaImage::from_fn(sw, sh, |x, y| {
            let x = (2 * x + 1) * frame.width / (2 * sw);
            let y = (2 * y + 1) * frame.height / (2 * sh);
            let pixel = frame
                .probe_pixel(x, y)
                .expect("sample inside decoded picture");
            Rgba([pixel.b, pixel.g, pixel.r, 255])
        });
        images.push((id, resize(&src, width, height, FilterType::Triangle)));
    }
    images
}

/// Spread the thumbnail budget over keyframes across the entire recording.
fn sample_ids(session: &AnalysisSession, cancelled: impl Fn() -> bool) -> Vec<FrameId> {
    let candidates = |kind| {
        session
            .frames
            .iter()
            .take_while(|_| !cancelled())
            .filter(move |f| {
                f.kind == kind
                    && !f.is_corrupted
                    && matches!(f.codec, CodecKind::H264 | CodecKind::Hevc)
                    // HEVC replay requires an indexed access point and every
                    // active list slot. Do not spend the budget on known failures.
                    && (f.codec != CodecKind::Hevc
                        || session.picture_references(f.id).is_some_and(|p| {
                            matches!(p.details, analyzer_core::PictureDetails::Hevc { decode_start: Some(_), .. })
                                && !p.skipped_rasl() && p.missing_slot_count() == 0
                        }))
            })
            .map(|f| f.id)
    };
    let mut ids = sample(candidates(FrameKind::VideoKey), MAX_THUMBNAILS);
    ids.extend(sample(
        candidates(FrameKind::VideoDelta),
        MAX_THUMBNAILS - ids.len(),
    ));
    ids.sort_unstable();
    ids
}

/// Make two linear passes, keeping only the chosen IDs even for long recordings.
fn sample(mut ids: impl Iterator<Item = FrameId> + Clone, limit: usize) -> Vec<FrameId> {
    if limit == 0 {
        return Vec::new();
    }
    let total = ids.clone().count();
    let count = total.min(limit);
    let mut next = 0;
    (0..count)
        .map_while(|i| {
            let index = i * (total - 1) / count.saturating_sub(1).max(1);
            let item = ids.nth(index - next)?;
            next = index + 1;
            Some(item)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{ByteSource, InputFormat};

    #[test]
    fn thumbnails_cover_the_end_and_obey_the_budget() {
        let ids = (0..200).map(FrameId);
        assert_eq!(
            sample(ids.clone(), 3),
            [FrameId(0), FrameId(99), FrameId(199)]
        );
        assert_eq!(sample(ids.clone(), 1), [FrameId(0)]);
        assert!(sample(ids, 0).is_empty());
        assert!(sample(std::iter::empty(), 3).is_empty());
    }

    #[test]
    fn hevc_thumbnails_skip_random_access_leading_pictures_and_damage() {
        // Begin at the second VPS. Without the preceding GOP the CRA is
        // still decodable, but its three leading RASLs must not be output.
        let stream = include_bytes!("../../decode/tests/open_gop.h265");
        let source = ByteSource::from_bytes("cra.h265", (&stream[260..]).into());
        let mut session = AnalysisSession::from_source(source, InputFormat::AnnexBHevc).unwrap();
        let expected = [FrameId(3), FrameId(7)];
        assert_eq!(sample_ids(&session, || false), expected);
        let images = build(&session, &AtomicBool::new(false));
        assert!(images.iter().map(|(id, _)| *id).eq(expected));
        assert_ne!(images[0].1, images[1].1);
        session.frames[7].is_corrupted = true;
        assert_eq!(sample_ids(&session, || false), [FrameId(3)]);
        assert!(sample_ids(&session, || true).is_empty());
    }

    #[test]
    fn hevc_thumbnails_ignore_pictures_before_the_first_irap() {
        let stream = include_bytes!("../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("full.h265", stream.as_slice().into());
        let session = AnalysisSession::from_source(source, InputFormat::AnnexBHevc).unwrap();
        let key = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let mut partial = stream.to_vec();
        partial.drain(key.byte_range.clone());
        let source = ByteSource::from_bytes("partial.h265", partial.into());
        let gap = AnalysisSession::from_source(source, InputFormat::AnnexBHevc).unwrap();
        assert!(gap.frames.iter().any(|f| f.kind == FrameKind::VideoDelta));
        assert!(sample_ids(&gap, || false).is_empty());
    }

    #[test]
    fn thumbnails_require_real_decode_and_honor_cancellation() {
        let mut session = AnalysisSession::from_bytes(
            "demo.flv",
            analyzer_decode::build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let token = AtomicBool::new(true);
        assert!(build(&session, &token).is_empty());
        token.store(false, Ordering::Relaxed);
        let images = build(&session, &token);
        assert!(!images.is_empty());
        assert!(
            images
                .iter()
                .all(|(_, image)| image.width() <= 96 && image.height() <= 54)
        );
        for frame in &mut session.frames {
            frame.codec = CodecKind::Vp8;
        }
        assert!(build(&session, &token).is_empty());
    }
}
