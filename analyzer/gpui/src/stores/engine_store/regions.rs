//! One locked sample. A superseded worker keeps its slot until it stops.
//! The stage observes both the viewport and completed decodes, so a lock
//! restored before pixels arrive is handled the same as a mouse click.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use analyzer_core::{AnalysisSession, SourceId};
use analyzer_playback::{
    DecodeState, PredictionError, dependencies::Point, reconstruction::Component,
    regions::EvidenceError,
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
    depth: u8,
}

type Outcome = Result<analyzer_runtime::dependencies::RegionTrace, PredictionError>;

struct RegionJob {
    target: Target,
    stop: Arc<AtomicBool>,
    session: Arc<AnalysisSession>,
    picture: DecodedPicture,
}

impl RegionJob {
    fn run(self) -> Outcome {
        self.picture.probe_region(
            &self.session,
            self.target.point,
            self.target.component,
            self.target.depth,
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
    fn region_target(&self, point: Point, component: Component, depth: u8) -> Option<Target> {
        let tab = self.engine.try_active_tab()?;
        let frame = self.frame_for(tab)?;
        let DecodeState::Ready(decoded) = &*frame.picture.state else {
            return None;
        };
        let probe = decoded.blocks.as_ref()?.regions()?;
        if probe.sample_replay().is_none() && probe.alpha_replay().is_none() {
            return None;
        }
        let component = if decoded.layout().sampling(component).is_some() {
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
            depth: if probe.dependency_source().is_some() {
                depth
            } else {
                0
            },
        };
        if let Some(prior) = self.region.target
            && prior.source == target.source
            && tab.session.extends_revision(prior.revision)
        {
            target.revision = prior.revision;
        }
        Some(target)
    }

    pub(crate) fn active_region(
        &self,
        point: Point,
        component: Component,
        depth: u8,
    ) -> Option<&Outcome> {
        let target = self.region_target(point, component, depth)?;
        self.region
            .result
            .as_ref()
            .filter(|_| self.region.target == Some(target))
    }

    fn region_job(
        &mut self,
        lock: Option<Point>,
        component: Component,
        depth: u8,
    ) -> Option<RegionJob> {
        let Some(target) = lock.and_then(|p| self.region_target(p, component, depth)) else {
            self.region.clear();
            return None;
        };
        if target.depth == 0 && self.region.target != Some(target) {
            let probe = self
                .active_decode_state()
                .and_then(DecodeState::frame)
                .and_then(|frame| frame.blocks.as_ref())
                .and_then(|blocks| blocks.regions());
            // Alpha has its own compressed partition, even when the
            // selected colour sample is already available in memory.
            if !probe.is_some_and(|probe| {
                probe.alpha_replay().is_some()
                    || matches!(
                        probe.sample(target.point, target.component),
                        Err(EvidenceError::Budget | EvidenceError::NotCaptured)
                    )
            }) {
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
        depth: u8,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.region_job(lock, component, depth) else {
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

    fn display(store: &mut EngineStore, frame_id: FrameId) {
        use super::super::DisplayFrame;
        use analyzer_runtime::decode::DecodeOutput;
        let tab = store.active_tab();
        let key = DecodeKey {
            session_id: tab.id,
            frame_id,
            decode_gen: tab.decode_gen,
            mode: DecodeMode::Video(store.active_channel_view()),
            action: tab.decode_action,
        };
        let session = tab.session.clone();
        store.decode.enqueue(key, session, None);
        let completed = store.decode.next_job(key.session_id).unwrap().run();
        let Some(DecodeOutput::Video(rendered)) = store.decode.finish(completed) else {
            panic!("Missing video display");
        };
        store
            .engine
            .apply_event(analyzer_app::AppEvent::FrameDecoded(rendered.summary()));
        store.caches.entry(key.session_id).or_default().frame = Some(DisplayFrame::new(rendered));
    }

    #[test]
    fn prores_alpha_is_bound_to_the_locked_point_and_uses_field_rows() {
        use analyzer_app::{AppCommand, PreparedSession};
        use analyzer_core::EntityAnchor;
        use analyzer_playback::regions::SampleRows;
        let bytes = include_bytes!("../../../../decode/tests/prores-alpha.mkv");
        let session =
            analyzer_inputs::Inputs::from_bytes("alpha.mkv", bytes.as_slice().into(), None)
                .unwrap();
        let mut store =
            EngineStore::new(vec![("alpha".into(), None, PreparedSession::new(session))]);
        let id = FrameId(1);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(id)));
        display(&mut store, id);
        for (y, rows, value) in [
            (16, SampleRows::TopField, 127),
            (15, SampleRows::BottomField, 63),
        ] {
            let point = (14, y);
            let job = store.region_job(Some(point), Component::Y, 0).unwrap();
            let target = job.target;
            store.region.finish(target, job.run());
            let result = store
                .active_region(point, Component::Y, 0)
                .unwrap()
                .as_ref()
                .unwrap();
            let alpha = result.alpha.as_ref().unwrap().as_ref().unwrap();
            assert_eq!(
                (alpha.rows, alpha.sample.value, alpha.field_point),
                (rows, value, (14, y / 2))
            );
            assert!(result.graph.is_none());
            assert!(store.active_region((13, y), Component::Y, 0).is_none());
        }
    }

    #[test]
    fn alpha_still_schedules_when_colour_is_cached_without_a_replay_provider() {
        use analyzer_app::PreparedSession;
        use analyzer_playback::{
            BlockMap, BlockProbe, CodingRegion, PlaneLayout,
            model::PictureGeometry,
            regions::{
                AlphaReplay, AlphaRunEvidence, Displacement, RegionDetails, RegionLayout,
                RegionProbe, SampleEvidence,
            },
        };
        #[derive(Debug)]
        struct Captured {
            original: BlockMap,
            sample: SampleEvidence,
            alpha: AlphaRunEvidence,
        }
        impl BlockProbe for Captured {
            fn picture_geometry(&self) -> PictureGeometry {
                self.original.picture_geometry()
            }
            fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
                self.original.region_at(x, y)
            }
            fn regions(&self) -> Option<&dyn RegionProbe> {
                Some(self)
            }
            fn same_map(&self, other: &dyn BlockProbe) -> bool {
                std::ptr::eq(self as &dyn BlockProbe, other)
            }
        }
        impl RegionProbe for Captured {
            fn plane_layout(&self) -> PlaneLayout {
                self.original.regions().unwrap().plane_layout()
            }
            fn layout(&self, at: Point) -> Option<RegionLayout> {
                self.original.regions().unwrap().layout(at)
            }
            fn visit_motion(&self, _: Point, _: &mut dyn FnMut(Displacement)) {}
            fn details(&self, at: Point) -> Option<RegionDetails> {
                self.original.regions().unwrap().details(at)
            }
            fn sample(&self, _: Point, _: Component) -> Result<SampleEvidence, EvidenceError> {
                Ok(self.sample.clone())
            }
            fn alpha_replay(&self) -> Option<AlphaReplay> {
                Some(|_, _, frame, _, _| {
                    Ok(frame
                        .blocks
                        .as_ref()
                        .unwrap()
                        .native::<Self>()
                        .unwrap()
                        .alpha
                        .clone())
                })
            }
        }

        let bytes = include_bytes!("../../../../decode/tests/prores-alpha.mkv");
        let session =
            analyzer_inputs::Inputs::from_bytes("alpha.mkv", bytes.as_slice().into(), None)
                .unwrap();
        let mut store =
            EngineStore::new(vec![("alpha".into(), None, PreparedSession::new(session))]);
        let id = FrameId(0);
        store.engine.reduce(analyzer_app::AppCommand::SelectAnchor(
            analyzer_core::EntityAnchor::Frame(id),
        ));
        display(&mut store, id);
        let point = (0, 1);
        let tab = store.active_tab();
        let session_id = tab.id;
        let trace = store
            .frame_for(tab)
            .unwrap()
            .picture
            .probe_region(&tab.session, point, Component::Y, 0, || false)
            .unwrap();
        let alpha = trace.alpha.unwrap().unwrap();
        let picture = &mut store
            .caches
            .get_mut(&session_id)
            .unwrap()
            .frame
            .as_mut()
            .unwrap()
            .picture;
        let mut frame = picture.state.frame().unwrap().clone();
        frame.blocks = Some(BlockMap::new(Captured {
            original: frame.blocks.take().unwrap(),
            sample: trace.sample,
            alpha: alpha.clone(),
        }));
        picture.state = Arc::new(DecodeState::Ready(frame));
        let job = store.region_job(Some(point), Component::Y, 0).unwrap();
        let target = job.target;
        store.region.finish(target, job.run());
        let trace = store
            .active_region(point, Component::Y, 0)
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(trace.alpha.as_ref().unwrap().as_ref().unwrap(), &alpha);
        assert!(store.region_job(Some(point), Component::Y, 0).is_none());
    }

    #[test]
    fn depth_runs_only_on_request_and_cannot_replace_another_lock() {
        use analyzer_app::{AppCommand, PreparedSession};
        use analyzer_core::EntityAnchor;
        let session = analyzer_inputs::Inputs::from_bytes(
            "sample.ivf",
            include_bytes!("../../../../decode/tests/vp9-refs.ivf")
                .as_slice()
                .into(),
            None,
        )
        .unwrap();
        let mut store = EngineStore::new(vec![("vp9".into(), None, PreparedSession::new(session))]);
        let id = FrameId(1);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(id)));
        display(&mut store, id);
        let point = (80, 64);
        assert!(store.region_job(Some(point), Component::Y, 0).is_none());
        let job = store.region_job(Some(point), Component::Y, 1).unwrap();
        let target = job.target;
        store.region.finish(target, job.run());
        let result = store
            .active_region(point, Component::Y, 1)
            .unwrap()
            .as_ref()
            .unwrap();
        let graph = result.graph.as_ref().unwrap().as_ref().unwrap();
        assert_eq!(graph.nodes[2].value, 106);
        assert!(store.active_region(point, Component::Y, 2).is_none());
        assert!(store.region_job(Some(point), Component::Y, 0).is_none());
        assert!(store.active_region(point, Component::Y, 1).is_none());
    }

    #[test]
    fn a_4k_vp8_lock_requests_only_the_missing_component_after_display() {
        use analyzer_app::{AppCommand, PreparedSession};
        use analyzer_core::EntityAnchor;

        let session = analyzer_inputs::Inputs::from_bytes(
            "sample.ivf",
            include_bytes!("../../../../decode/tests/vp8-4k.ivf")
                .as_slice()
                .into(),
            None,
        )
        .unwrap();
        let mut store = EngineStore::new(vec![("vp8".into(), None, PreparedSession::new(session))]);
        let frame_id = FrameId(0);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)));
        let point = (3839, 2159);
        let component = Component::Cr;
        assert!(store.region_job(Some(point), component, 0).is_none());

        display(&mut store, frame_id);
        let probe = store
            .active_decode_state()
            .unwrap()
            .frame()
            .unwrap()
            .blocks
            .as_ref()
            .unwrap()
            .regions()
            .unwrap();
        assert_eq!(probe.sample(point, component), Err(EvidenceError::Budget));
        assert!(probe.details(point).is_some());

        let job = store.region_job(Some(point), component, 0).unwrap();
        assert!(store.region_job(Some(point), component, 0).is_none());
        let target = job.target;
        store.region.finish(target, job.run());
        let sample = store
            .active_region(point, component, 0)
            .unwrap()
            .as_ref()
            .unwrap();
        let sample = &sample.sample;
        let output = sample
            .stages
            .last()
            .map_or(&sample.block.pre_filter, |stage| &stage.values);
        assert_eq!(output[sample.selected], 245);
        assert!(store.region_job(Some(point), component, 0).is_none());
        assert!(store.active_region(point, Component::Cb, 0).is_none());
        let next = store.region_job(Some(point), Component::Cb, 0).unwrap();
        assert!(store.active_region(point, component, 0).is_none());
        assert!(store.region_job(None, component, 0).is_none());
        assert!(next.stop.load(Ordering::Relaxed));
        assert!(next.run().is_err());
    }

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
            depth: 0,
            component: Component::Y,
        };
        let mut view = Selection::default();
        for other in [
            Target { point: (4, 1), ..a },
            Target { depth: 1, ..a },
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
