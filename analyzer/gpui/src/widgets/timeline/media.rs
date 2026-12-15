use crate::stores::engine_store::render_image;
use analyzer_app::{SessionState, TimelineDimension, TimelineItemCategory};
use analyzer_core::{FrameId, SourceId};
use analyzer_runtime::waveforms::{self, Envelope};
use gpui::{Context, RenderImage, Window};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{Timeline, TimelineLayout};

pub(super) type Audio = Visible<Envelope, 1024>;
pub(super) type Video = Visible<Arc<RenderImage>, 256>;
const BATCH: usize = 48;

struct Request {
    ids: Vec<FrameId>,
    stop: Arc<AtomicBool>,
}
impl Drop for Request {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(super) struct Visible<T, const LIMIT: usize> {
    pub(super) cache: HashMap<FrameId, Option<T>>,
    source: Option<(SourceId, u64)>,
    request: Option<Request>,
}

impl<T, const LIMIT: usize> Default for Visible<T, LIMIT> {
    fn default() -> Self {
        Self {
            cache: HashMap::new(),
            source: None,
            request: None,
        }
    }
}

impl<T, const LIMIT: usize> Visible<T, LIMIT> {
    /// Keep cached measurements across verified appends, including an
    /// in-flight decode, but never accept a result after a repair.
    fn missing(
        &mut self,
        tab: &SessionState,
        visible: &[FrameId],
        mut release: impl FnMut(T),
    ) -> Option<Vec<FrameId>> {
        let session = &tab.session;
        let stable = self.source.is_some_and(|(source, revision)| {
            source == session.source_id
                && (revision == session.revision || session.extends_revision(revision))
        });
        if !stable {
            for value in self.cache.drain().filter_map(|(_, value)| value) {
                release(value);
            }
        }
        self.source = Some((session.source_id, session.revision));
        if let Some(job) = &self.request {
            if !stable || !job.ids.iter().any(|id| visible.contains(id)) {
                job.stop.store(true, Ordering::Relaxed);
            }
            return None;
        }
        if self.cache.len() + BATCH > LIMIT {
            self.cache.retain(|id, entry| {
                if visible.contains(id) {
                    return true;
                }
                if let Some(value) = entry.take() {
                    release(value);
                }
                false
            });
        }
        let ids: Vec<_> = visible
            .iter()
            .copied()
            .filter(|id| !self.cache.contains_key(id))
            .take(BATCH)
            .collect();
        (!ids.is_empty()).then_some(ids)
    }

    fn start(&mut self, ids: &[FrameId]) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        self.request = Some(Request {
            ids: ids.to_vec(),
            stop: stop.clone(),
        });
        stop
    }

    fn finish(&mut self, results: impl IntoIterator<Item = (FrameId, Option<T>)>) {
        if let Some(req) = self.request.take()
            && !req.stop.load(Ordering::Relaxed)
        {
            self.cache.extend(results);
        }
    }
}

impl Audio {
    pub(super) fn hint(&self, id: FrameId) -> String {
        match self.cache.get(&id) {
            None => "Measuring audio…".into(),
            Some(None) => "No decoded samples".into(),
            Some(Some(peaks)) => {
                let peak = peaks.iter().copied().fold(0., f32::max);
                if peak == 0. {
                    "PCM · silence".into()
                } else {
                    format!("PCM peak {:.1} dBFS", 20. * peak.log10())
                }
            }
        }
    }
}

impl Timeline {
    pub(super) fn request_media(
        &mut self,
        layout: &TimelineLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.services.engine.read(cx).active_tab();
        let mut audio = Vec::new();
        let mut pictures = Vec::new();
        for row in layout.viewport_rows(self.services.viewport.read(cx)) {
            let Some(item) = layout.item(tab, row) else {
                continue;
            };
            let Some(id) = item.frame_id else {
                continue;
            };
            match item.category {
                TimelineItemCategory::Audio
                    if tab.timeline_dimension == TimelineDimension::Frames =>
                {
                    audio.push(id)
                }
                TimelineItemCategory::Video => pictures.push(id),
                _ => {}
            }
        }
        // Packet fragmentation can repeat the same picture many times.
        pictures.sort_unstable();
        pictures.dedup();
        self.schedule_media(&audio, &pictures, window, cx);
    }

    pub(super) fn schedule_media(
        &mut self,
        audio: &[FrameId],
        pictures: &[FrameId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.services.engine.read(cx).active_tab();
        let audio = self.waveforms.missing(tab, audio, drop);
        let session = tab.session.clone();
        let mut evicted = Vec::new();
        let video = self
            .pictures
            .missing(tab, pictures, |image| evicted.push(image));
        for image in evicted {
            cx.drop_image(image, Some(window));
        }
        if let Some(ids) = audio {
            let stop = self.waveforms.start(&ids);
            let session = session.clone();
            cx.spawn(async move |this, cx| {
                let results = cx
                    .background_executor()
                    .spawn(async move { waveforms::measure(&session, &ids, &stop) })
                    .await;
                let _ = this.update(cx, |timeline, cx| {
                    timeline.waveforms.finish(results);
                    cx.notify();
                });
            })
            .detach();
        }
        if let Some(ids) = video {
            let stop = self.pictures.start(&ids);
            cx.spawn(async move |this, cx| {
                let results = cx
                    .background_executor()
                    .spawn(
                        async move { analyzer_runtime::thumbnails::build(&session, &ids, &stop) },
                    )
                    .await;
                let _ = this.update(cx, |timeline, cx| {
                    timeline.pictures.finish(
                        results
                            .into_iter()
                            .map(|(id, img)| (id, img.map(render_image))),
                    );
                    cx.notify();
                });
            })
            .detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::SessionId;
    use analyzer_core::{AnalysisSession, demo};
    #[test]
    fn cache_separates_missing_silent_and_cancelled_and_invalidates_on_source_change() {
        let fresh = || {
            SessionState::new(
                SessionId(1),
                "demo".into(),
                None,
                false,
                AnalysisSession::from_bytes("a.flv", demo::build_demo_flv_bytes(), None).unwrap(),
            )
            .0
        };
        let a = fresh();
        let mut audio = Audio::default();
        let ids = [FrameId(4), FrameId(6)];
        assert_eq!(audio.missing(&a, &ids, drop).unwrap(), ids);
        audio.cache.insert(ids[0], None);
        audio.cache.insert(ids[1], Some([0.; waveforms::BINS]));
        assert!(audio.missing(&a, &ids, drop).is_none());
        assert!(audio.hint(ids[0]).contains("No decoded"));
        assert!(audio.hint(ids[1]).contains("silence"));
        let stop = Arc::new(AtomicBool::new(false));
        audio.request = Some(Request {
            ids: ids.to_vec(),
            stop: stop.clone(),
        });
        let b = fresh();
        assert!(audio.missing(&b, &ids, drop).is_none());
        assert!(stop.load(Ordering::Relaxed) && audio.cache.is_empty());
        audio.request = None;
        assert_eq!(audio.missing(&b, &ids, drop).unwrap(), ids);
    }
}
