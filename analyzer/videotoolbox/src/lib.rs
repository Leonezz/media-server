//! Optional, display-only macOS decoder for indexed MP4 and Matroska samples.
#![cfg(target_os = "macos")]

mod decoder;
mod media;
mod metal;
mod surface;

#[cfg(test)]
mod tests;

use std::time::Instant;

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_playback::display::{DisplayBackend, DisplayBounds, DisplaySurface};
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, log_failure, reason};

use analyzer_display_source::{
    Position, REPLAY_TIMEOUT, Replay, ReplayCooldown, Request, prefer_native_cold_still,
};
use decoder::Decoder;

pub fn create() -> Box<dyn DisplayBackend> {
    Box::new(Renderer::default())
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("VideoToolbox could not submit the coded sample")]
    Submit(#[source] ContextError),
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
    #[error("No hardware output can preserve the coded sample layout")]
    UnsupportedOutput,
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

impl Failure {
    #[track_caller]
    fn submit(self, record: FrameId) -> Self {
        let context =
            frame!("videotoolbox.submit", failed_record = record.0).with_reason(self.diagnostic());
        Self::Submit(ContextError::with_frame(self, context))
    }
}

impl Diagnostic for Failure {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Submit(source) => return source.diagnostic(),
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
            Self::UnsupportedOutput => reason!("video.hardware.unsupported_output"),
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
    cooldown: ReplayCooldown,
}

impl DisplayBackend for Renderer {
    fn prefer_native_still(&self, session: &AnalysisSession, record: FrameId) -> bool {
        self.active.is_none() && prefer_native_cold_still(session, record)
    }

    fn render(
        &mut self,
        session: &AnalysisSession,
        record: FrameId,
        bounds: DisplayBounds,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<DisplaySurface> {
        if cancelled() {
            return None;
        }
        let request = Request::for_active_parameters(session, record)?;
        let now = Instant::now();
        // VP8 replay is available for GStreamer, outside this backend's formats.
        if &request.format() == b"vp08" || self.cooldown.blocked(request.key(), now) {
            return None;
        }
        // Refuse an unrepresentable layout before reading a GOP or
        // taking ownership of a different, still reusable session.
        let result = if surface::Output::from(request.required_output()).supported() {
            let replay = request.plan(
                self.active.as_ref().map(|(position, _)| *position),
                cancelled,
            )?;
            self.replay(&request, replay, bounds, now + REPLAY_TIMEOUT, cancelled)
        } else {
            Err(Failure::UnsupportedOutput)
        };
        match result {
            Ok(surface) => {
                self.cooldown.succeeded(request.key());
                Some(surface)
            }
            Err(Failure::Cancelled) => None,
            Err(error) => {
                self.cooldown.failed(request.key(), Instant::now());
                log_failure!(
                    WARN,
                    "analyzer.display.videotoolbox",
                    &error,
                    error.diagnostic_or("video.hardware.unavailable"),
                    "Hardware display unavailable",
                    source = tracing::field::debug(session.source_id),
                    revision = session.revision,
                    track = request.track().0,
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
        replay: Replay,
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
            decoder
                .submit(sample, false)
                .map_err(|e| e.submit(sample.id))?;
        }
        check()?;
        let image = decoder
            .submit(target, true)
            .and_then(|image| image.ok_or(Failure::Dropped))
            .map_err(|e| e.submit(target.id))?;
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
