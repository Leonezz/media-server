//! Optional hardware-only playback for indexed samples. The desktop injects
//! this backend explicitly. Device output never enters native analysis.
#![cfg(all(
    feature = "hardware",
    any(target_os = "linux", target_os = "windows", target_os = "macos")
))]

mod caps;
mod error;
mod output;
mod pipeline;
mod window;

#[cfg(test)]
mod tests;

use std::{collections::HashMap, time::Instant};

use analyzer_core::{AnalysisSession, FrameId};
use analyzer_display_source::{Configuration, ReplayCooldown, Request, prefer_native_cold_still};
use analyzer_playback::display::{DisplayBackend, DisplayBounds, DisplaySurface};
use yams_diagnostics::{Diagnostic, log_failure};

use error::Failure;
use window::Batch;

/// Each retained display has one outcome after a complete drain. A
/// verified identity with ambiguous pixels must not trigger another batch.
enum DisplayResult {
    Rendered(DisplaySurface),
    NativeFallback,
}

impl DisplayResult {
    fn surface(self) -> Option<DisplaySurface> {
        match self {
            Self::Rendered(surface) => Some(surface),
            Self::NativeFallback => None,
        }
    }
}

type Images = HashMap<FrameId, DisplayResult>;

pub fn create() -> Box<dyn DisplayBackend> {
    Box::<Renderer>::default()
}

struct Pictures {
    key: Configuration,
    bounds: DisplayBounds,
    images: Images,
}

#[derive(Default)]
struct Renderer {
    cache: Option<Pictures>,
    cooldown: ReplayCooldown,
}

impl DisplayBackend for Renderer {
    fn prefer_native_still(&self, session: &AnalysisSession, record: FrameId) -> bool {
        // Each batch drains its device before publishing.
        prefer_native_cold_still(session, record)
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
        let request = Request::new(session, record)?;
        let key = request.key();
        if let Some(cache) = self.cache.as_mut()
            && cache.key == key
            && cache.bounds == bounds
            && let Some(hit) = cache.images.remove(&record)
        {
            return if cancelled() { None } else { hit.surface() };
        }
        self.cache = None;
        if self.cooldown.blocked(key, Instant::now()) {
            return None;
        }
        let batch = Batch::prepare(session, &request, record, cancelled)?;
        match pipeline::decode(batch, bounds, cancelled) {
            Ok(mut images) => {
                let target = images.remove(&record)?.surface();
                if cancelled() {
                    return None;
                }
                if target.is_some()
                    || images
                        .values()
                        .any(|entry| matches!(entry, DisplayResult::Rendered(_)))
                {
                    self.cooldown.succeeded(key);
                }
                if !images.is_empty() {
                    self.cache = Some(Pictures {
                        key,
                        bounds,
                        images,
                    });
                }
                target
            }
            Err(Failure::Cancelled) => None,
            Err(error) => {
                self.cooldown.failed(key, Instant::now());
                log_failure!(
                    WARN,
                    "analyzer.display.gstreamer",
                    &error,
                    error.diagnostic_or("video.gstreamer.unavailable"),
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
