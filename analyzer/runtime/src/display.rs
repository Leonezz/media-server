//! Conversion at the frontend boundary. The image container carries BGRA
//! bytes in the same order used for software preview and the sprite atlas.
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_playback::display::{DisplayBounds, DisplayCursor};
use image::RgbaImage;

pub(super) const PREVIEW: DisplayBounds = DisplayBounds::new(1920, 1080);

pub(super) fn render(
    cursor: &mut DisplayCursor,
    session: &AnalysisSession,
    id: FrameId,
    bounds: DisplayBounds,
    stopped: impl Fn() -> bool,
) -> Option<RgbaImage> {
    let (w, h, pixels) = cursor.render(session, id, bounds, stopped)?.into_bgra();
    RgbaImage::from_raw(w, h, pixels)
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use analyzer_playback::{
        Playback,
        display::{DisplayBackend, DisplaySurface},
    };

    struct Renderer;
    impl DisplayBackend for Renderer {
        fn render(
            &mut self,
            _: &AnalysisSession,
            id: FrameId,
            bounds: DisplayBounds,
            _: &mut dyn FnMut() -> bool,
        ) -> Option<DisplaySurface> {
            if id.0 == 0 {
                return None;
            }
            let (w, h) = bounds.fit(1280, 720)?;
            DisplaySurface::from_bgra(id, w, h, [id.0 as u8, 0, 0, 255].repeat((w * h) as usize))
        }
    }

    pub(crate) fn display(playback: Playback) -> Playback {
        playback.with_display(|| Box::new(Renderer))
    }

    #[test]
    fn reject_wrong_outputs_and_late_cancellation() {
        struct BadOutput;
        impl DisplayBackend for BadOutput {
            fn render(
                &mut self,
                _: &AnalysisSession,
                id: FrameId,
                _: DisplayBounds,
                _: &mut dyn FnMut() -> bool,
            ) -> Option<DisplaySurface> {
                // First return an image from the previous record, then one that
                // exceeds the requested dimensions.
                DisplaySurface::from_bgra(FrameId(0), 2, 1, vec![id.0 as u8; 8])
            }
        }
        let bytes = include_bytes!("../../decode/tests/vp8.ivf");
        let session =
            analyzer_inputs::Inputs::from_bytes("v.ivf", bytes.as_slice().into(), None).unwrap();
        let mut bad = Playback::default()
            .with_display(|| Box::new(BadOutput))
            .display();
        assert!(
            bad.render(&session, FrameId(1), PREVIEW, || false)
                .is_none()
        );
        assert!(
            bad.render(&session, FrameId(0), DisplayBounds::new(1, 1), || false)
                .is_none()
        );
        let mut checks = 0;
        let mut good = display(Playback::default()).display();
        assert!(
            good.render(&session, FrameId(1), DisplayBounds::new(1, 1), || {
                checks += 1;
                checks == 2
            })
            .is_none()
        );
        assert_eq!(checks, 2);
    }
}
