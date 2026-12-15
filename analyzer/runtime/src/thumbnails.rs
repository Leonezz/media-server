use std::sync::atomic::{AtomicBool, Ordering};

use analyzer_core::{AnalysisSession, CodecKind, FrameId, FrameKind};
use analyzer_decode::HybridVideoDecoder;
use image::{
    Rgba, RgbaImage,
    imageops::{FilterType, resize},
};

/// One result for each requested record, including unavailable pictures.
/// Callers supply only the visible rows in source order. Keep one decoder for
/// adjacent pictures and never run a scan of the rest of the recording.
pub fn build(
    session: &AnalysisSession,
    ids: &[FrameId],
    cancelled: &AtomicBool,
) -> Vec<(FrameId, Option<RgbaImage>)> {
    let stopped = || cancelled.load(Ordering::Relaxed);
    let mut decoder = HybridVideoDecoder::new();
    ids.iter()
        .copied()
        .take_while(|_| !stopped())
        .map(|id| (id, thumbnail(session, &mut decoder, id, stopped)))
        .collect()
}

fn thumbnail(
    session: &AnalysisSession,
    decoder: &mut HybridVideoDecoder,
    id: FrameId,
    stopped: impl Fn() -> bool,
) -> Option<RgbaImage> {
    let record = session.frame(id)?;
    if record.is_corrupted || !matches!(record.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
        return None;
    }
    match record.codec {
        CodecKind::H264 => {}
        CodecKind::Hevc
            if session.picture_references(id).is_some_and(|p| {
                matches!(
                    p.details,
                    analyzer_core::PictureDetails::Hevc {
                        decode_start: Some(_),
                        ..
                    }
                ) && !p.skipped_rasl()
                    && p.missing_slot_count() == 0
            }) => {}
        _ => return None,
    }
    let state = decoder.decode_thumbnail(session, id, &stopped);
    let frame = state.frame()?;
    if stopped() {
        return None;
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

    Some(resize(&src, width, height, FilterType::Triangle))
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{ByteSource, InputFormat};

    fn all(session: &AnalysisSession, cancel: &AtomicBool) -> Vec<(FrameId, RgbaImage)> {
        let ids = session.frames.iter().map(|f| f.id).collect::<Vec<_>>();
        build(session, &ids, cancel)
            .into_iter()
            .filter_map(|(id, image)| Some((id, image?)))
            .collect()
    }

    #[test]
    fn only_requested_rows_are_returned_including_unavailable_pictures() {
        let session = AnalysisSession::from_bytes(
            "demo.flv",
            analyzer_decode::build_decodable_demo_flv_bytes(),
            None,
        )
        .unwrap();
        let ids = [FrameId(16), FrameId(0), FrameId(3), FrameId(u32::MAX)];
        let results = build(&session, &ids, &AtomicBool::new(false));
        assert!(results.iter().map(|(id, _)| *id).eq(ids));
        assert!(results[1].1.is_none() && results[2].1.is_some() && results[3].1.is_none());
    }

    #[test]
    fn hevc_thumbnails_skip_random_access_leading_pictures_and_damage() {
        // Begin at the second VPS. Without the preceding GOP the CRA is
        // still decodable, but its three leading RASLs must not be output.
        let stream = include_bytes!("../../decode/tests/open_gop.h265");
        let source = ByteSource::from_bytes("cra.h265", (&stream[260..]).into());
        let mut session = AnalysisSession::from_source(source, InputFormat::AnnexBHevc).unwrap();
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
        assert!(all(&gap, &AtomicBool::new(false)).is_empty());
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
            frame.codec = CodecKind::Vp8;
        }
        assert!(all(&session, &token).is_empty());
    }
}
