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

type Images = HashMap<FrameId, DisplaySurface>;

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
            return (!cancelled()).then_some(hit);
        }
        self.cache = None;
        if self.cooldown.blocked(key, Instant::now()) {
            return None;
        }
        let batch = Batch::prepare(session, &request, record, cancelled)?;
        match pipeline::decode(batch, bounds, cancelled) {
            Ok(mut images) => {
                self.cooldown.succeeded(key);
                let target = images.remove(&record)?;
                if cancelled() {
                    return None;
                }
                self.cache = Some(Pictures {
                    key,
                    bounds,
                    images,
                });
                Some(target)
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
