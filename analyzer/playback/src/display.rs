//! Bounded, display-only output for playback, posters and thumbnails.
//! A successful display carries no decoded planes, block map or other evidence.
use analyzer_core::{AnalysisSession, FrameId, FrameKind};

mod biplanar;
pub use biplanar::{BiPlanar420, PlaneFormat};

const MAX_DISPLAY_PIXELS: u32 = 1920 * 1080;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayBounds {
    width: u32,
    height: u32,
    supersample: bool,
}

impl DisplayBounds {
    pub const fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            supersample: false,
        }
    }

    /// Request up to two samples per output pixel along each axis. Round
    /// the final size first so narrow or odd aspect ratios keep the same grid.
    pub const fn supersampled_2x(self) -> Self {
        Self {
            supersample: true,
            ..self
        }
    }

    fn samples(self, pixels: u32) -> u32 {
        if self.supersample {
            pixels.saturating_mul(2)
        } else {
            pixels
        }
    }

    /// Preserve aspect ratio, avoid upscaling and enforce the shared display budget.
    pub fn fit(self, width: u32, height: u32) -> Option<(u32, u32)> {
        if self.width == 0 || self.height == 0 || width == 0 || height == 0 {
            return None;
        }
        let scale = (self.width as f64 / width as f64)
            .min(self.height as f64 / height as f64)
            .min(1.);
        let scaled = |n: u32| {
            let pixels = (n as f64 * scale).round().max(1.) as u32;
            self.samples(pixels).min(n)
        };
        let size = (scaled(width), scaled(height));
        (size.0.checked_mul(size.1)? <= MAX_DISPLAY_PIXELS).then_some(size)
    }
}

/// A tightly packed image identified by its actual output record. A decoder
/// that cannot associate its output with a record must decline the request.
pub struct DisplaySurface {
    record: FrameId,
    width: u32,
    height: u32,
    bgra: Vec<u8>,
}

impl DisplaySurface {
    pub fn from_bgra(record: FrameId, width: u32, height: u32, bgra: Vec<u8>) -> Option<Self> {
        let pixels = width.checked_mul(height)?;
        ((1..=MAX_DISPLAY_PIXELS).contains(&pixels) && pixels as usize * 4 == bgra.len()).then_some(
            Self {
                record,
                width,
                height,
                bgra,
            },
        )
    }

    pub fn into_bgra(self) -> (u32, u32, Vec<u8>) {
        (self.width, self.height, self.bgra)
    }
}

pub trait DisplayBackend: Send {
    /// A hint for a single independent thumbnail. Default to this backend
    /// unless its cold start could cost more than the native reconstruction.
    /// This query must not open a device or advance the decoder.
    fn prefer_native_still(&self, _session: &AnalysisSession, _record: FrameId) -> bool {
        false
    }

    /// Return None when unavailable, cancelled or unable to render this exact
    /// display. The backend owns platform diagnostics and recovery. The caller
    /// remains free to reconstruct the record with its native decoder.
    fn render(
        &mut self,
        session: &AnalysisSession,
        record: FrameId,
        bounds: DisplayBounds,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<DisplaySurface>;
}

pub struct DisplayCursor {
    create: Option<fn() -> Box<dyn DisplayBackend>>,
    backend: Option<Box<dyn DisplayBackend>>,
}

impl DisplayCursor {
    pub(crate) fn new(create: Option<fn() -> Box<dyn DisplayBackend>>) -> Self {
        Self {
            create,
            backend: None,
        }
    }

    pub fn prefer_native_still(&mut self, session: &AnalysisSession, record: FrameId) -> bool {
        self.create.is_some_and(|create| {
            self.backend
                .get_or_insert_with(create)
                .prefer_native_still(session, record)
        })
    }

    pub fn render(
        &mut self,
        session: &AnalysisSession,
        record: FrameId,
        bounds: DisplayBounds,
        mut cancelled: impl FnMut() -> bool,
    ) -> Option<DisplaySurface> {
        let create = self.create?;
        let frame = session.frame(record)?;
        if frame.is_corrupted
            || frame.is_error_propagated
            || !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
            || bounds.width == 0
            || bounds.height == 0
            || cancelled()
        {
            return None;
        }
        let index = session.presentation();
        let mut displays = index.displays_for_record(record);
        if index.has_display(record) == Some(false)
            || displays.next().is_some_and(|d| d.target.is_err())
            || displays.next().is_some()
        {
            return None;
        }
        let backend = self.backend.get_or_insert_with(create);
        let surface = backend.render(session, record, bounds, &mut cancelled)?;
        (surface.record == record
            && surface.width <= bounds.samples(bounds.width)
            && surface.height <= bounds.samples(bounds.height)
            && !cancelled())
        .then_some(surface)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supersampling_preserves_the_output_grid_and_limits_the_intermediate_image() {
        let target = DisplayBounds::new(96, 54);
        let samples = target.supersampled_2x();
        for ((w, h), expected) in [
            ((1920, 806), (192, 80)),
            ((806, 1920), (46, 108)),
            ((191, 73), (191, 73)),
            ((4000, 1), (192, 1)),
            ((16, 9), (16, 9)),
        ] {
            let (sw, sh) = samples.fit(w, h).unwrap();
            assert_eq!((sw, sh), expected);
            assert_eq!(target.fit(sw, sh), target.fit(w, h));
        }
        let poster = DisplayBounds::new(960, 540).supersampled_2x();
        assert_eq!(poster.fit(3840, 2160), Some((1920, 1080)));
        let large = DisplayBounds::new(1920, 1080).supersampled_2x();
        assert_eq!(large.fit(3840, 2160), None);
    }

    #[test]
    fn pixels_require_exact_dimensions_and_checked_storage() {
        let id = FrameId(0);
        assert!(DisplaySurface::from_bgra(id, 0, 0, vec![]).is_none());
        assert!(DisplaySurface::from_bgra(id, u32::MAX, u32::MAX, vec![]).is_none());
        for n in [7, 9] {
            assert!(DisplaySurface::from_bgra(id, 2, 1, vec![0; n]).is_none());
        }
        assert!(DisplaySurface::from_bgra(id, 2, 1, vec![0; 8]).is_some());
        let bounds = DisplayBounds::new(1920, 1080);
        assert_eq!(bounds.fit(0, 1080), None);
        assert_eq!(bounds.fit(8000, 1), Some((1920, 1)));
        assert_eq!(bounds.fit(640, 480), Some((640, 480)));
    }
}
