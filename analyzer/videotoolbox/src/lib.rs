//! Optional, display-only macOS decoder for indexed MP4 and Matroska samples.
#![cfg(target_os = "macos")]

mod decoder;
mod media;
mod metal;
mod surface;

#[cfg(test)]
mod tests;

use std::time::{Duration, Instant};

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_playback::display::{DisplayBackend, DisplayBounds, DisplaySurface};
use yams_diagnostics::{Diagnostic, Reason, log_failure, reason};

use analyzer_display_source::{Configuration, Position, Replay, Request, independent_dimensions};
use decoder::Decoder;

pub fn create() -> Box<dyn DisplayBackend> {
    Box::new(Renderer::default())
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("VideoToolbox {operation} returned {status}")]
    System {
        operation: &'static str,
        status: i32,
    },
    #[error("Missing CoreMedia object")]
    Empty,
    #[error("Hardware acceleration was not confirmed")]
    Software,
    #[error("Unsupported display dimensions or storage")]
    Dimensions,
    #[error("Cannot preserve the source colour interpretation")]
    Color,
    #[error("Metal resource unavailable during {0}")]
    Gpu(&'static str),
    #[error("Metal failed during {operation}")]
    Metal {
        operation: &'static str,
        #[source]
        source: objc2::rc::Retained<objc2_foundation::NSError>,
    },
    #[error("Unexpected pixel format")]
    PixelFormat,
    #[error("The output could not be tied to one input sample")]
    Callback,
    #[error("VideoToolbox dropped a picture")]
    Dropped,
    #[error("Replay deadline exceeded")]
    Deadline,
    #[error("Cancelled")]
    Cancelled,
}

impl Diagnostic for Failure {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::System { operation, status } => {
                reason!("video.hardware.system", api = *operation, status = *status)
            }
            Self::Empty => reason!("video.hardware.empty"),
            Self::Software => reason!("video.hardware.software"),
            Self::Dimensions => reason!("video.hardware.dimensions"),
            Self::Color => reason!("video.hardware.color"),
            Self::Gpu(operation) => reason!("video.hardware.metal_resource", api = *operation),
            Self::Metal { operation, source } => reason!(
                "video.hardware.metal",
                api = *operation,
                status = source.code() as i64
            ),
            Self::PixelFormat => reason!("video.hardware.pixel_format"),
            Self::Callback => reason!("video.hardware.callback"),
            Self::Dropped => reason!("video.hardware.dropped"),
            Self::Deadline => reason!("video.hardware.timeout"),
            Self::Cancelled => reason!("video.hardware.cancelled"),
        })
    }
}

#[derive(Default)]
struct Renderer {
    active: Option<(Position, Decoder)>,
    converter: Option<metal::Converter>,
    retry: Option<(Configuration, Instant)>,
}

impl DisplayBackend for Renderer {
    fn prefer_native_still(&self, session: &AnalysisSession, record: FrameId) -> bool {
        // The cost of a new VideoToolbox session and Metal pipeline can
        // exceed native decoding for an isolated small key picture.
        const MAX_STILL_PIXELS: u64 = 640 * 360;
        self.active.is_none()
            && independent_dimensions(session, record)
                .and_then(|(w, h)| w.checked_mul(h))
                .is_some_and(|area| (1..=MAX_STILL_PIXELS).contains(&area))
    }

    fn render(
        &mut self,
        session: &AnalysisSession,
        record: FrameId,
        bounds: DisplayBounds,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<DisplaySurface> {
        let request = Request::new(session, record)?;
        let now = Instant::now();
        if self
            .retry
            .is_some_and(|(key, retry)| key == request.key() && now < retry)
        {
            return None;
        }
        let replay = request.plan(
            self.active.as_ref().map(|(position, _)| *position),
            cancelled,
        )?;
        let deadline = now + Duration::from_secs(2);
        match self.replay(&request, replay, bounds, deadline, cancelled) {
            Ok(surface) => {
                self.retry = None;
                Some(surface)
            }
            Err(Failure::Cancelled) => None,
            Err(error) => {
                // Allow a busy hardware decoder to recover. One cooldown per
                // cursor also bounds retry and diagnostic volume on long clips.
                self.retry = Some((request.key(), Instant::now() + Duration::from_secs(5)));
                log_failure!(
                    WARN,
                    "analyzer.display.videotoolbox",
                    &error,
                    error.diagnostic_or("video.hardware.unavailable"),
                    "Hardware display unavailable",
                    record = record.0
                );
                None
            }
        }
    }
}

impl Renderer {
    fn replay(
        &mut self,
        request: &Request<'_>,
        replay: Replay<'_>,
        bounds: DisplayBounds,
        deadline: Instant,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<DisplaySurface, Failure> {
        // Take exclusive ownership before the first submission. Only a complete
        // result can commit a new resume point, including across cancellation.
        let active = self.active.take();
        let mut decoder = match active {
            Some((_, decoder)) if replay.resume => decoder,
            old => {
                drop(old);
                Decoder::open(request)?
            }
        };
        let (target, preroll) = replay.samples.split_last().ok_or(Failure::Empty)?;
        let mut check = || {
            if cancelled() {
                return Err(Failure::Cancelled);
            }
            if Instant::now() >= deadline {
                return Err(Failure::Deadline);
            }
            Ok(())
        };
        for sample in preroll {
            check()?;
            decoder.submit(sample, false)?;
        }
        check()?;
        let image = decoder.submit(target, true)?.ok_or(Failure::Dropped)?;
        check()?;
        let surface = surface::Surface::new(
            &image,
            request.required_output().into(),
            request.color(),
            bounds,
        )?;
        let converter = match &mut self.converter {
            Some(c) => c,
            slot @ None => slot.insert(metal::Converter::new()?),
        };
        check()?;
        let result = converter.render(&image, surface, target.id, cancelled)?;
        if Instant::now() >= deadline {
            return Err(Failure::Deadline);
        }
        self.active = Some((replay.position, decoder));
        Ok(result)
    }
}
