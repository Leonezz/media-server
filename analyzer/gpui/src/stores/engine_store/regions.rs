//! One locked sample. A superseded worker keeps its slot until it stops.
//! The stage observes both the viewport and completed decodes, so a lock
//! restored before pixels arrive is handled the same as a mouse click.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use analyzer_core::{AnalysisSession, SourceId};
use analyzer_playback::{
    DecodeState, PredictionError,
    dependencies::Point,
    reconstruction::Component,
    regions::{EvidenceError, SampleEvidence},
};
use analyzer_runtime::decode::{DecodeKey, DecodedPicture};
use gpui::Context;

use super::EngineStore;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Target {
    key: DecodeKey,
    source: SourceId,
    revision: u64,
    point: Point,
    component: Component,
}

type Outcome = Result<SampleEvidence, PredictionError>;

struct RegionJob {
    target: Target,
    stop: Arc<AtomicBool>,
    session: Arc<AnalysisSession>,
    picture: DecodedPicture,
}

impl RegionJob {
    fn run(self) -> Outcome {
        self.picture.replay_region(
            &self.session,
            self.target.point,
            self.target.component,
            || self.stop.load(Ordering::Relaxed),
        )
    }
}

#[derive(Default)]
pub(super) struct Selection {
    target: Option<Target>,
    running: Option<Arc<AtomicBool>>,
    result: Option<Outcome>,
}

impl Selection {
    pub(super) fn clear(&mut self) {
        self.target = None;
        self.result = None;
        if let Some(stop) = &self.running {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn start(&mut self, target: Target) -> Option<Arc<AtomicBool>> {
        if self.target != Some(target) {
            self.clear();
            self.target = Some(target);
        }
        if self.result.is_some() || self.running.is_some() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.running = Some(stop.clone());
        Some(stop)
    }

    fn finish(&mut self, target: Target, result: Outcome) {
        if let Some(stop) = self.running.take()
            && !stop.load(Ordering::Relaxed)
            && self.target == Some(target)
        {
            self.result = Some(result);
        }
    }
}

impl Drop for Selection {
    fn drop(&mut self) {
        self.clear();
    }
}

impl EngineStore {
    fn region_target(&self, point: Point, component: Component) -> Option<Target> {
        let tab = self.engine.try_active_tab()?;
        let frame = self.frame_for(tab)?;
        let DecodeState::Ready(decoded) = &*frame.picture.state else {
            return None;
        };
        let probe = decoded.blocks.as_ref()?.regions()?;
        probe.sample_replay()?;
        let component = if decoded.layout.sampling(component).is_some() {
            component
        } else {
            Component::Y
        };
        let mut target = Target {
            key: frame.key,
            source: tab.session.source_id,
            revision: tab.session.revision,
            point,
            component,
        };
        if let Some(prior) = self.region.target
            && prior.source == target.source
            && tab.session.extends_revision(prior.revision)
        {
            target.revision = prior.revision;
        }
        Some(target)
    }

    pub(crate) fn active_region(&self, point: Point, component: Component) -> Option<&Outcome> {
        let target = self.region_target(point, component)?;
        self.region
            .result
            .as_ref()
            .filter(|_| self.region.target == Some(target))
    }

    fn region_job(&mut self, lock: Option<Point>, component: Component) -> Option<RegionJob> {
        let Some(target) = lock.and_then(|p| self.region_target(p, component)) else {
            self.region.clear();
            return None;
        };
        if self.region.target != Some(target) {
            let probe = self
                .active_decode_state()
                .and_then(DecodeState::frame)
                .and_then(|frame| frame.blocks.as_ref())
                .and_then(|blocks| blocks.regions());
            if !matches!(
                probe.map(|p| p.sample(target.point, target.component)),
                Some(Err(EvidenceError::Budget | EvidenceError::NotCaptured))
            ) {
                self.region.clear();
                return None;
            }
        }
        let stop = self.region.start(target)?;
        let tab = self.active_tab();
        let frame = self.frame_for(tab).expect("selected region has a picture");
        Some(RegionJob {
            target,
            stop,
            session: tab.session.clone(),
            picture: frame.picture.clone(),
        })
    }

    pub(crate) fn sync_region(
        &mut self,
        lock: Option<Point>,
        component: Component,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.region_job(lock, component) else {
            return;
        };
        let target = job.target;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { job.run() })
                .await;
            // The store may have gone away with its window.
            let _ = this.update(cx, |store, cx| {
                store.region.finish(target, result);
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::{DecodeGen, SessionId};
    use analyzer_core::FrameId;
    use analyzer_playback::ChannelView;
    use analyzer_runtime::decode::DecodeMode;

    #[test]
    fn a_superseded_sample_cannot_replace_a_newer_lock_even_if_the_user_returns() {
        let a = Target {
            key: DecodeKey {
                session_id: SessionId(1),
                frame_id: FrameId(3),
                decode_gen: DecodeGen(2),
                mode: DecodeMode::Video(ChannelView::Rgb),
                action: None,
            },
            source: SourceId::allocate(),
            revision: 4,
            point: (3, 1),
            component: Component::Y,
        };
        let mut view = Selection::default();
        for other in [
            Target { point: (4, 1), ..a },
            Target {
                component: Component::Cr,
                ..a
            },
            Target { revision: 5, ..a },
            Target {
                source: SourceId::allocate(),
                ..a
            },
        ] {
            let stop = view.start(a).unwrap();
            assert!(view.start(a).is_none());
            assert!(!stop.load(Ordering::Relaxed));
            assert!(view.start(other).is_none());
            assert!(stop.load(Ordering::Relaxed));
            assert!(view.start(a).is_none());
            view.finish(a, Err("late".into()));
            assert!(view.result.is_none());
        }
        let stop = view.start(a).unwrap();
        view.finish(a, Err("current".into()));
        assert!(matches!(
            view.result,
            Some(Err(PredictionError::Unavailable("current")))
        ));
        assert!(view.start(a).is_none());
        assert!(!stop.load(Ordering::Relaxed));
        view.clear();
        let stop = view.start(a).unwrap();
        drop(view);
        assert!(stop.load(Ordering::Relaxed));
    }
}
