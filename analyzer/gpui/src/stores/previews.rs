//! Bounded previews are not the selected full-resolution decode. Timeline
//! rows and the main view share request and eviction policy, but scrolling
//! one viewport must never cancel work in the other.
use analyzer_app::{AnalysisView, OverviewImages, SessionState, StageDataKind, VideoPin};
use analyzer_core::{FrameId, SourceId};
use analyzer_runtime::thumbnails::ThumbnailRequest;
use gpui::{Context, Entity, RenderImage, Subscription};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use super::{EngineStore, ViewportStore, engine_store::render_image, viewport::ReferenceViewport};

const BATCH: usize = 48;

struct Request<K> {
    ids: Vec<K>,
    stop: Arc<AtomicBool>,
}
impl<K> Drop for Request<K> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(crate) struct Visible<T, const LIMIT: usize, K = FrameId> {
    pub(crate) cache: HashMap<K, Option<T>>,
    source: Option<(SourceId, u64)>,
    request: Option<Request<K>>,
}

impl<T, const LIMIT: usize, K> Default for Visible<T, LIMIT, K> {
    fn default() -> Self {
        Self {
            cache: HashMap::new(),
            source: None,
            request: None,
        }
    }
}

impl<T, const LIMIT: usize, K: Copy + Eq + std::hash::Hash> Visible<T, LIMIT, K> {
    /// Keep cached measurements across verified appends, including an
    /// in-flight decode, but never accept a result after a repair.
    pub(crate) fn missing(
        &mut self,
        tab: &SessionState,
        visible: &[K],
        mut release: impl FnMut(T),
    ) -> Option<Vec<K>> {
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

    pub(crate) fn start(&mut self, ids: &[K]) -> Arc<AtomicBool> {
        let stop = Arc::new(AtomicBool::new(false));
        self.request = Some(Request {
            ids: ids.to_vec(),
            stop: stop.clone(),
        });
        stop
    }

    pub(crate) fn finish(&mut self, results: impl IntoIterator<Item = (K, Option<T>)>) {
        if let Some(req) = self.request.take()
            && !req.stop.load(Ordering::Relaxed)
        {
            self.cache.extend(results);
        }
    }
}

fn overview_requests(images: OverviewImages) -> Vec<ThumbnailRequest> {
    let mut visible = Vec::new();
    if let Some(id) = images.poster.filter(|&id| Some(id) != images.selected) {
        visible.push(ThumbnailRequest::Poster(id));
    }
    for id in images.keyframes {
        if Some(id) != images.selected && Some(id) != images.poster {
            visible.push(ThumbnailRequest::Card(id));
        }
    }
    visible
}

fn reference_card(tab: &SessionState, id: FrameId) -> Option<ThumbnailRequest> {
    let pin = VideoPin::for_reference(&tab.session, id)?;
    Some(
        if pin.selection == analyzer_playback::VideoSelection::Default {
            ThumbnailRequest::Card(id)
        } else {
            ThumbnailRequest::SelectedCard(pin)
        },
    )
}

pub(crate) struct Previews {
    engine: Entity<EngineStore>,
    pictures: Visible<Arc<RenderImage>, 64, ThumbnailRequest>,
    _changes: [Subscription; 2],
    page: Option<ReferenceViewport>,
}

impl Previews {
    pub(crate) fn new(
        engine: Entity<EngineStore>,
        viewport: Entity<ViewportStore>,
        cx: &mut Context<Self>,
    ) -> Self {
        let page = viewport.read(cx).video.reference_graph;
        let paging = cx.observe(&viewport, |this, store, cx| {
            let page = store.read(cx).video.reference_graph;
            if this.page != page {
                this.page = page;
                this.refresh(cx)
            }
        });
        let changes = cx.observe(&engine, |this, _, cx| this.refresh(cx));
        cx.on_release(|this, cx| {
            for image in this.pictures.cache.drain().filter_map(|(_, image)| image) {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            engine,
            pictures: Default::default(),
            _changes: [changes, paging],
            page,
        }
    }

    pub(crate) fn image(
        &self,
        tab: &SessionState,
        id: FrameId,
        cx: &gpui::App,
    ) -> Option<Option<Arc<RenderImage>>> {
        let engine = self.engine.read(cx);
        let reference = tab.analysis_view == AnalysisView::Video;
        let active = if reference {
            tab.video_producer() == Some(id)
        } else {
            matches!(tab.stage_data, StageDataKind::Video { frame_id, .. } if frame_id == id)
        };
        if tab.id == engine.engine.active_tab && active {
            return engine
                .active_decode_state()
                .map(|_| engine.active_render_image());
        }
        let (source, rev) = self.pictures.source?;
        if source != tab.session.source_id
            || (rev != tab.session.revision && !tab.session.extends_revision(rev))
        {
            return None;
        }
        if reference {
            return self.pictures.cache.get(&reference_card(tab, id)?).cloned();
        }
        self.pictures
            .cache
            .get(&ThumbnailRequest::Poster(id))
            .or_else(|| self.pictures.cache.get(&ThumbnailRequest::Card(id)))
            .cloned()
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let store = self.engine.read(cx);
        let Some(tab) = store.engine.try_active_tab() else {
            // Leave a cancelled request installed until its own completion.
            // A late result must not consume the next source's request.
            if let Some(req) = &self.pictures.request {
                req.stop.store(true, Ordering::Relaxed);
            }
            for image in self.pictures.cache.drain().filter_map(|(_, image)| image) {
                cx.drop_image(image, None);
            }
            self.pictures.source = None;
            return;
        };
        let visible = if tab.analysis_view == AnalysisView::Overview {
            overview_requests(tab.overview_images())
        } else if tab.analysis_view == AnalysisView::Video
            && tab.video_focus.graph.is_some()
            && store.engine.secondary_tab().is_none()
        {
            store
                .reference_window(self.page)
                .map(|v| {
                    v.pictures()
                        .into_iter()
                        .filter(|&id| id != v.graph.frame)
                        .filter_map(|id| reference_card(tab, id))
                        .collect()
                })
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        // Keep at most one enlarged poster. Navigation may retain the
        // small cards so that swapping graph pages does not thrash.
        let mut released = Vec::new();
        self.pictures.cache.retain(|request, image| {
            if matches!(request, ThumbnailRequest::Poster(_)) && !visible.contains(request) {
                released.extend(image.take());
                return false;
            }
            true
        });
        let ids = self
            .pictures
            .missing(tab, &visible, |image| released.push(image));
        let session = tab.session.clone();
        for image in released {
            cx.drop_image(image, None);
        }
        let Some(ids) = ids else {
            return;
        };
        let stop = self.pictures.start(&ids);
        cx.spawn(async move |this, cx| {
            let results = cx
                .background_executor()
                .spawn(async move {
                    analyzer_runtime::thumbnails::build(crate::playback(), &session, &ids, &stop)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pictures.finish(
                    results
                        .into_iter()
                        .map(|(id, image)| (id, image.map(render_image))),
                );
                this.refresh(cx);
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_main_decode_and_visible_poster_are_never_scheduled_twice() {
        let one = FrameId(1);
        let two = FrameId(2);
        let images = |selected, poster| OverviewImages {
            selected,
            poster,
            keyframes: vec![one, two],
        };
        assert_eq!(
            overview_requests(images(Some(one), Some(one))),
            [ThumbnailRequest::Card(two)]
        );
        assert_eq!(
            overview_requests(images(None, Some(one))),
            [ThumbnailRequest::Poster(one), ThumbnailRequest::Card(two)]
        );
        assert_eq!(
            overview_requests(images(Some(two), Some(one))),
            [ThumbnailRequest::Poster(one)]
        );
    }
}
