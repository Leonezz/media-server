use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use analyzer_app::{DecodeGen, DecodeSummary, ReferenceUsage, SessionId};
use analyzer_core::{AnalysisSession, FrameId, SourceId};
use analyzer_playback::{
    AudioAnalysis, AudioCursor, AudioDecoder, ChannelView, DecodeResult, DecodeState, Playback,
    PredictionError, VideoCursor, VideoSelection, YuvHistogram, display::DisplayCursor,
};
use analyzer_playback::{
    dependencies::Limits,
    prediction::{PredictionTrace, TracePoint},
    reconstruction::Component,
};
use image::RgbaImage;

// Keep one worker available for the primary and one for the comparison tab.
// The queue coalesces seeks and channel changes to one pending request per open session.
const MAX_IN_FLIGHT: usize = 2;

// A queue or delivery span can change threads. The worker and its nested
// stages are strictly synchronous. Never hold an entered span across await.
#[cfg(feature = "diagnostics")]
macro_rules! decode_span {
    ($target:literal, $name:literal, $key:ident $(, $field:ident = $value:expr)*) => {
        tracing::trace_span!(target: $target, $name,
            session = $key.session_id.0, frame = $key.frame_id.0, generation = $key.decode_gen.0,
            audio = matches!($key.mode, DecodeMode::Audio),
            $($field = $value),*)
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeMode {
    Video(ChannelView),
    Audio,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeKey {
    pub selection: VideoSelection,
    pub session_id: SessionId,
    pub frame_id: FrameId,
    pub decode_gen: DecodeGen,
    pub mode: DecodeMode,
}

#[derive(Clone)]
pub struct DecodedPicture {
    playback: Playback,
    source: SourceId,
    revision: u64,
    decoded_for: DecodeKey,
    pub state: Arc<DecodeState>,
    pub histogram: Option<Arc<YuvHistogram>>,
    /// Shared with the decoded planes across channel changes and verified appends.
    pub prediction_stats: Option<analyzer_app::PredictionStats>,
    pub reference_usage: Option<Arc<ReferenceUsage>>,
}

impl DecodedPicture {
    fn verified_picture(
        &self,
        session: &AnalysisSession,
    ) -> Result<&analyzer_playback::DecodedVideoFrame, PredictionError> {
        if self.source != session.source_id
            || (session.revision != self.revision && !session.extends_revision(self.revision))
        {
            return Err("The source changed after this picture was decoded".into());
        }
        let DecodeState::Ready(frame) = &*self.state else {
            return Err("Prediction requires an undamaged picture".into());
        };
        Ok(frame)
    }

    /// This never takes a playback cursor. A region provider can restore
    /// references on a bounded private timeline for this one component.
    pub fn probe_region(
        &self,
        session: &AnalysisSession,
        point: (u32, u32),
        component: Component,
        depth: u8,
        cancelled: impl Fn() -> bool,
    ) -> Result<crate::dependencies::RegionTrace, PredictionError> {
        let frame = self.verified_picture(session)?;
        let limits = (depth > 0).then_some(Limits {
            depth,
            ..Limits::default()
        });
        crate::dependencies::probe_region(
            session,
            self.decoded_for.frame_id,
            frame,
            TracePoint {
                visible: point,
                component,
            },
            limits,
            cancelled,
        )
    }

    /// Run on a background executor. A single-location replay shares the
    /// displayed planes for verification, never the foreground decoder cursor.
    pub fn trace_prediction(
        &self,
        session: &AnalysisSession,
        point: impl Into<analyzer_playback::prediction::TracePoint>,
        cancelled: impl Fn() -> bool,
    ) -> Result<PredictionTrace, PredictionError> {
        self.trace_prediction_with(&mut self.playback.video(), session, point, cancelled)
    }

    /// A workbench may keep one auxiliary cursor while the same picture
    /// remains selected. It never borrows the primary playback decoder.
    pub fn trace_prediction_with(
        &self,
        decoder: &mut VideoCursor,
        session: &AnalysisSession,
        point: impl Into<analyzer_playback::prediction::TracePoint>,
        cancelled: impl Fn() -> bool,
    ) -> Result<PredictionTrace, PredictionError> {
        if !self.playback.same_set(decoder.playback()) {
            return Err("The prediction decoder has changed".into());
        }
        let frame = self.verified_picture(session)?;
        let id = self.decoded_for.frame_id;
        crate::reference_scan::replay_picture(session, id).map_err(|s| s.label())?;
        decoder.trace_prediction(session, id, frame, point, cancelled)
    }
}

pub struct RenderedPicture {
    pub key: DecodeKey,
    pub picture: DecodedPicture,
    /// Four byte lanes in BGRA order, ready for the GPUI sprite atlas.
    pub bgra: Option<RgbaImage>,
}

impl RenderedPicture {
    /// Display-only output never changes the native result or its dimensions.
    pub fn display_only(&self) -> bool {
        self.bgra.is_some() && self.picture.state.frame().is_none()
    }

    pub fn summary(&self) -> DecodeSummary {
        let frame = self.picture.state.frame();
        DecodeSummary {
            session_id: self.key.session_id,
            frame_id: self.key.frame_id,
            decode_gen: self.key.decode_gen,
            width: frame.map_or(0, |f| f.width()),
            height: frame.map_or(0, |f| f.height()),
            corrupted: !matches!(&*self.picture.state, DecodeState::Ready(_)),
            error: match &*self.picture.state {
                DecodeState::Undecodable { missing_prereq, .. } => Some(missing_prereq.to_string()),
                _ => None,
            },
        }
    }
}

pub struct AnalyzedAudio {
    pub key: DecodeKey,
    pub analysis: DecodeResult<AudioAnalysis>,
}

pub enum DecodeOutput {
    Video(RenderedPicture),
    Audio(AnalyzedAudio),
}

struct Request {
    key: DecodeKey,
    session: Arc<AnalysisSession>,
    cached: Option<DecodedPicture>,
    #[cfg(feature = "diagnostics")]
    queue_wait: tracing::Span,
}

struct SessionDecoders {
    video: VideoCursor,
    display: DisplayCursor,
    audio: AudioCursor,
}

pub struct DecodeJob {
    request: Request,
    decoders: SessionDecoders,
    cancelled: Arc<AtomicBool>,
    reference_only: bool,
}

pub struct Completion {
    session_id: SessionId,
    decoders: SessionDecoders,
    result: Option<DecodeOutput>,
    #[cfg(feature = "diagnostics")]
    delivery: tracing::Span,
}

impl DecodeJob {
    /// Runs on a background executor. Neither decoding nor PCM analysis holds UI locks.
    pub fn run(self) -> Completion {
        self.execute(true)
    }

    /// Retain the source planes and measurements without allocating a BGRA preview.
    pub fn run_analysis(self) -> Completion {
        self.execute(false)
    }

    fn execute(mut self, render: bool) -> Completion {
        let Request {
            key,
            session,
            cached,
            #[cfg(feature = "diagnostics")]
            queue_wait,
        } = self.request;
        #[cfg(feature = "diagnostics")]
        drop(queue_wait);
        #[cfg(feature = "diagnostics")]
        let worker = decode_span!(
            "analyzer::perf",
            "Decode worker",
            key,
            reference = self.reference_only,
            cache_hit = cached.is_some(),
            cancelled = false
        )
        .entered();
        let cancelled = || self.cancelled.load(Ordering::Relaxed);
        let result = (|| {
            if cancelled() {
                return None;
            }
            let DecodeMode::Video(channel) = key.mode else {
                let chunk = {
                    #[cfg(feature = "diagnostics")]
                    let _decode =
                        tracing::trace_span!(target: "analyzer::perf", "Audio decode").entered();
                    self.decoders.audio.decode_request(
                        &session,
                        key.frame_id,
                        analyzer_playback::AudioPurpose::Analysis,
                        &mut || cancelled(),
                    )
                };
                if cancelled() {
                    return None;
                }
                #[cfg(feature = "diagnostics")]
                let _analysis =
                    tracing::trace_span!(target: "analyzer::perf", "Audio analysis").entered();
                let analysis = chunk.map(|chunk| chunk.analysis());
                return Some(DecodeOutput::Audio(AnalyzedAudio { key, analysis }));
            };
            let mut picture = if let Some(mut picture) = cached {
                // Advance the validated prefix for the next channel change.
                picture.revision = session.revision;
                picture
            } else {
                #[cfg(feature = "diagnostics")]
                let _decode =
                    tracing::trace_span!(target: "analyzer::perf", "Video decode").entered();
                let state = self.decoders.video.decode_selection(
                    &session,
                    key.frame_id,
                    key.selection,
                    cancelled,
                );
                if cancelled() {
                    return None;
                }
                DecodedPicture {
                    playback: self.decoders.video.playback(),
                    source: session.source_id,
                    revision: session.revision,
                    decoded_for: key,
                    state: Arc::new(state),
                    histogram: None,
                    prediction_stats: None,
                    reference_usage: None,
                }
            };
            // A paired preview needs the decoded map for its crop geometry, but
            // only the primary inspector consumes the two full-picture scans.
            if !self.reference_only
                && picture.histogram.is_none()
                && let Some(frame) = picture.state.frame()
            {
                // A best-effort preview can still have pixels. Only a verified map
                // can distinguish an unused candidate from missing observations.
                if matches!(&*picture.state, DecodeState::Ready(_))
                    && let Some(map) = frame.blocks.as_ref()
                {
                    #[cfg(feature = "diagnostics")]
                    let _references =
                        tracing::trace_span!(target: "analyzer::perf", "Reference usage").entered();
                    if map.coding_units().is_some()
                        && let Some(producer) = key.selection.producer(&session, key.frame_id)
                        && let Some(refs) = session.picture_references(producer.record)
                    {
                        picture.reference_usage =
                            ReferenceUsage::from_coding_units(refs, frame, cancelled).map(Arc::new);
                    } else if map.motion_grid().is_some()
                        && let Some((stats, references)) = ReferenceUsage::measure(
                            session.picture_references(key.frame_id),
                            frame.width(),
                            frame.height(),
                            |component, x, y| map.for_component(component).prediction_at(x, y),
                            cancelled,
                        )
                    {
                        picture.prediction_stats = Some(stats);
                        picture.reference_usage = references.map(Arc::new);
                    }
                }
                if cancelled() {
                    return None;
                }
                #[cfg(feature = "diagnostics")]
                let _histogram =
                    tracing::trace_span!(target: "analyzer::perf", "YUV histogram").entered();
                picture.histogram = Some(Arc::new(frame.yuv_histogram()));
            }
            if cancelled() {
                return None;
            }
            let bgra = if !render {
                None
            } else if let Some(frame) = picture.state.frame() {
                #[cfg(feature = "diagnostics")]
                let _convert = tracing::trace_span!(target: "analyzer::perf", "BGRA conversion",
                    width = frame.width(), height = frame.height())
                .entered();
                frame
                    .to_bgra(frame.effective_channel(channel))
                    .and_then(|data| RgbaImage::from_raw(frame.width(), frame.height(), data))
            } else if !self.reference_only
                && key.selection.is_record_preview(&session, key.frame_id)
                && channel == ChannelView::Rgb
            {
                crate::display::render(
                    &mut self.decoders.display,
                    &session,
                    key.frame_id,
                    crate::display::PREVIEW,
                    cancelled,
                )
            } else {
                None
            };
            if cancelled() {
                return None;
            }
            Some(DecodeOutput::Video(RenderedPicture { key, picture, bgra }))
        })();
        #[cfg(feature = "diagnostics")]
        {
            worker.record("cancelled", result.is_none());
            drop(worker);
        }
        Completion {
            session_id: key.session_id,
            decoders: self.decoders,
            result,
            #[cfg(feature = "diagnostics")]
            delivery: decode_span!(
                "analyzer::wait",
                "Wait for foreground",
                key,
                reference = self.reference_only,
                discarded = true
            ),
        }
    }
}

/// The scheduling side stays on the owning thread. Only a job, its cancellation
/// flag and the immutable session cross into the worker pool.
pub struct DecodeQueue {
    playback: Playback,
    pending: VecDeque<Request>,
    running: HashMap<SessionId, (DecodeKey, Arc<AtomicBool>)>,
    idle: HashMap<SessionId, SessionDecoders>,
}

impl DecodeQueue {
    pub fn new(playback: Playback) -> Self {
        Self {
            playback,
            pending: VecDeque::new(),
            running: HashMap::new(),
            idle: HashMap::new(),
        }
    }

    pub fn enqueue(
        &mut self,
        key: DecodeKey,
        session: Arc<AnalysisSession>,
        cached: Option<DecodedPicture>,
    ) {
        self.pending.retain(|r| {
            let keep = r.key.session_id != key.session_id;
            #[cfg(feature = "diagnostics")]
            if !keep {
                r.queue_wait.record("coalesced", true);
            }
            keep
        });
        if let Some((_, flag)) = self.running.get(&key.session_id) {
            flag.store(true, Ordering::Relaxed);
        }
        // A late loss report can invalidate a reference while keeping the
        // source and frame IDs. Only a proven append preserves prior planes.
        let cached = cached.filter(|picture| {
            matches!(key.mode, DecodeMode::Video(_))
                && self.playback.same_set(picture.playback)
                && picture.source == session.source_id
                && (picture.revision == session.revision
                    || session.extends_revision(picture.revision))
                && picture.decoded_for.session_id == key.session_id
                && picture.decoded_for.decode_gen == key.decode_gen
                && picture.decoded_for.frame_id == key.frame_id
                && picture.decoded_for.selection == key.selection
        });
        self.pending.push_back(Request {
            key,
            session,
            cached,
            #[cfg(feature = "diagnostics")]
            queue_wait: decode_span!(
                "analyzer::wait",
                "Wait for decoder",
                key,
                coalesced = false,
                cancelled = false
            ),
        });
    }

    pub fn next_job(&mut self, preferred: SessionId) -> Option<DecodeJob> {
        if self.running.len() >= MAX_IN_FLIGHT {
            return None;
        }
        let index = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, r)| !self.running.contains_key(&r.key.session_id))
            .min_by_key(|(_, r)| r.key.session_id != preferred)?
            .0;
        let request = self.pending.remove(index)?;
        let id = request.key.session_id;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.running.insert(id, (request.key, cancelled.clone()));
        Some(DecodeJob {
            request,
            decoders: self.idle.remove(&id).unwrap_or_else(|| SessionDecoders {
                video: self.playback.video(),
                display: self.playback.display(),
                audio: self.playback.audio(),
            }),
            cancelled,
            reference_only: false,
        })
    }

    /// Auxiliary replay has one foreground target across all tabs. Wait for
    /// even a cancelled job to return before starting its replacement.
    pub fn next_reference_job(&mut self) -> Option<DecodeJob> {
        if !self.running.is_empty() {
            return None;
        }
        let mut job = self.next_job(self.pending.front()?.key.session_id)?;
        job.reference_only = true;
        Some(job)
    }

    /// Recheck cancellation here too: the user may have moved while a worker's
    /// completion was waiting for the foreground executor.
    pub fn finish(&mut self, completion: Completion) -> Option<DecodeOutput> {
        let id = completion.session_id;
        let (_, flag) = self.running.remove(&id)?;
        if flag.load(Ordering::Relaxed) {
            return None;
        }
        #[cfg(feature = "diagnostics")]
        completion
            .delivery
            .record("discarded", completion.result.is_none());
        self.idle.insert(id, completion.decoders);
        completion.result
    }

    pub fn retain(&mut self, mut current: impl FnMut(DecodeKey) -> bool) {
        self.pending.retain(|r| {
            let keep = current(r.key);
            #[cfg(feature = "diagnostics")]
            if !keep {
                r.queue_wait.record("cancelled", true);
            }
            keep
        });
        for (key, flag) in self.running.values() {
            if !current(*key) {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn close(&mut self, id: SessionId) {
        self.retain(|key| key.session_id != id);
        self.idle.remove(&id);
    }
}

impl Drop for DecodeQueue {
    fn drop(&mut self) {
        for (_, flag) in self.running.values() {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::{ReferenceRegion, ReferenceSlot, project_reference_point};
    use analyzer_decode::build_decodable_demo_flv_bytes;
    use analyzer_inputs::{
        ByteSource, FrameKind, InputFormat, SessionBuilder, SessionOrigin, ingest,
    };

    #[test]
    fn audio_worker_keeps_the_failed_sample_until_the_ui_consumes_it() {
        let (mut session, mut key) = fixture();
        let frame = Arc::make_mut(&mut session)
            .frames
            .iter_mut()
            .find(|frame| frame.kind == FrameKind::Audio)
            .unwrap();
        frame.is_corrupted = true;
        key.frame_id = frame.id;
        key.mode = DecodeMode::Audio;
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(key, session, None);
        let completed = queue.next_job(key.session_id).unwrap().run();
        let Some(DecodeOutput::Audio(result)) = queue.finish(completed) else {
            panic!("expected audio");
        };
        assert_eq!(result.key, key);
        let error = result.analysis.unwrap_err();
        let report = yams_diagnostics::DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "audio.damaged");
        let analyzer_decode::DecodeError::DecoderFailed(cause) = error else {
            panic!("expected a failed sample");
        };
        assert_eq!(cause.frame_id(), key.frame_id);
        assert_eq!(cause.stage(), "aac.config");
    }

    fn fixture() -> (Arc<AnalysisSession>, DecodeKey) {
        let session =
            analyzer_inputs::Inputs::from_bytes("test.flv", build_decodable_demo_flv_bytes(), None)
                .unwrap();
        let frame_id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        (
            Arc::new(session),
            DecodeKey {
                selection: Default::default(),
                session_id: SessionId(1),
                frame_id,
                decode_gen: DecodeGen(1),
                mode: DecodeMode::Video(ChannelView::Rgb),
            },
        )
    }

    fn finish_video(queue: &mut DecodeQueue, done: Completion) -> RenderedPicture {
        let Some(DecodeOutput::Video(rendered)) = queue.finish(done) else {
            panic!("expected video output");
        };
        rendered
    }

    #[test]
    fn display_only_pixels_never_authorize_native_analysis() {
        use crate::display::tests::display;
        let (session, mut key) = fixture();
        let mut native = DecodeQueue::new(display(analyzer_decode::playback()));
        native.enqueue(key, session.clone(), None);
        let job = native.next_job(key.session_id).unwrap();
        let verified = finish_video(&mut native, job.run());
        assert!(!verified.display_only());
        let frame = verified.picture.state.frame().unwrap();
        assert_eq!(
            verified.bgra.unwrap().into_raw(),
            frame.to_bgra(ChannelView::Rgb).unwrap()
        );
        assert!(verified.picture.histogram.is_some());
        let mut queue = DecodeQueue::new(display(Playback::default()));
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        let shown = finish_video(&mut queue, done);
        assert!(shown.display_only());
        assert!(shown.bgra.is_some());
        assert!(matches!(
            &*shown.picture.state,
            DecodeState::Undecodable { .. }
        ));
        assert!(shown.picture.histogram.is_none());
        assert!(shown.picture.reference_usage.is_none());
        assert_eq!(shown.summary().width, 0);
        assert!(shown.summary().error.is_some());
        queue.enqueue(key, session.clone(), None);
        let job = queue.next_job(key.session_id).unwrap();
        assert!(finish_video(&mut queue, job.run_analysis()).bgra.is_none());
        queue.enqueue(key, session.clone(), None);
        let job = queue.next_reference_job().unwrap();
        assert!(finish_video(&mut queue, job.run()).bgra.is_none());
        key.mode = DecodeMode::Video(ChannelView::LumaY);
        queue.enqueue(key, session.clone(), None);
        let job = queue.next_job(key.session_id).unwrap();
        assert!(finish_video(&mut queue, job.run()).bgra.is_none());
        key.mode = DecodeMode::Video(ChannelView::Rgb);
        key.selection = VideoSelection::Action(analyzer_core::presentation::DecodeActionId(0));
        queue.enqueue(key, session, None);
        let job = queue.next_job(key.session_id).unwrap();
        assert!(finish_video(&mut queue, job.run()).bgra.is_none());
    }

    #[test]
    fn an_avc_configuration_update_cannot_preview_its_neighboring_picture() {
        use analyzer_core::presentation::ActionKind;
        let bytes = include_bytes!("../../decode/tests/paff-pps.mp4");
        let session =
            analyzer_inputs::Inputs::from_bytes("pps.mp4", bytes.as_slice().into(), None).unwrap();
        let frame = FrameId(5);
        let actions = || session.presentation().actions_for_record(frame);
        let update = actions()
            .find(|a| matches!(a.kind, ActionKind::Configure(_)))
            .unwrap();
        let producer = actions()
            .find(|a| matches!(a.kind, ActionKind::Reconstruct(_)))
            .unwrap();
        let mut cursor = analyzer_decode::playback().video();
        let DecodeState::Undecodable { missing_prereq, .. } =
            cursor.decode_selection(&session, frame, VideoSelection::Action(update.id), || false)
        else {
            panic!("an in-band PPS is not a picture")
        };
        assert_eq!(missing_prereq.frame_id(), frame);
        assert_eq!(missing_prereq.stage(), "select");
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(&missing_prereq).code(),
            "video.selection.configuration"
        );
        let image =
            cursor.decode_selection(&session, frame, VideoSelection::Action(producer.id), || {
                false
            });
        assert!(matches!(image, DecodeState::Ready(_)));
    }

    #[test]
    fn sibling_displays_in_one_av2_trigger_never_reuse_cached_planes() {
        use analyzer_core::presentation::{DisplayEventId, PictureId};
        let session = Arc::new(
            analyzer_inputs::Inputs::from_bytes(
                "svt.ivf",
                include_bytes!("../../inputs/tests/svt-av2.ivf")
                    .as_slice()
                    .into(),
                None,
            )
            .unwrap(),
        );
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        let key = DecodeKey {
            selection: VideoSelection::Display(DisplayEventId(1)),
            session_id: SessionId(7),
            frame_id: FrameId(1),
            decode_gen: DecodeGen(1),
            mode: DecodeMode::Video(ChannelView::Rgb),
        };
        let mut last = None;
        for (selection, producer, expected) in [
            (key.selection, PictureId(2), 44),
            (VideoSelection::Display(DisplayEventId(2)), PictureId(1), 72),
            (VideoSelection::Picture(PictureId(2)), PictureId(2), 44),
            (VideoSelection::Picture(PictureId(1)), PictureId(1), 72),
        ] {
            let key = DecodeKey { selection, ..key };
            queue.enqueue(key, session.clone(), last);
            let job = queue.next_job(key.session_id).unwrap();
            assert!(job.request.cached.is_none());
            let picture = finish_video(&mut queue, job.run()).picture;
            let frame = picture.state.frame().unwrap();
            assert_eq!(frame.probe_pixel(0, 0).unwrap().luma_y, expected);
            assert!(frame.block_error.is_none());
            let leaves = frame.blocks.as_ref().unwrap().av2_blocks().unwrap();
            let graph = session.presentation();
            let action = graph.picture(producer).unwrap().producer;
            assert!(leaves.at(0, 0).is_some());
            for leaf in leaves.visible() {
                assert_eq!(graph.action_for_unit(leaf.unit_id).unwrap().id, action);
            }
            assert!(picture.histogram.is_some());
            assert!(picture.reference_usage.is_none());
            last = Some(picture);
        }
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        queue.enqueue(
            DecodeKey {
                selection: VideoSelection::Display(DisplayEventId(2)),
                ..key
            },
            session,
            None,
        );
        assert!(queue.finish(done).is_none());
    }

    #[test]
    fn hidden_selection_cannot_reuse_a_visible_sibling_or_its_pending_job() {
        check_siblings(include_bytes!("../../decode/tests/vp9-refs.ivf"));
        check_siblings(include_bytes!("../../decode/tests/av1-ref.ivf"));
    }
    fn check_siblings(bytes: &'static [u8]) {
        let session =
            Arc::new(analyzer_inputs::Inputs::from_bytes("refs.ivf", bytes.into(), None).unwrap());
        let frame_id = FrameId(1);
        let actions = || session.presentation().actions_for_record(frame_id);
        let visible = actions().find(|a| a.display.is_some()).unwrap();
        let hidden_action = actions()
            .find(|a| {
                matches!(a.kind, analyzer_core::presentation::ActionKind::Reconstruct(id)
                if session.presentation().picture(id).is_some_and(|p|
                    p.output == analyzer_core::presentation::PictureOutput::Hidden))
            })
            .unwrap();
        let key = DecodeKey {
            session_id: SessionId(1),
            frame_id,
            selection: VideoSelection::Action(visible.id),
            decode_gen: DecodeGen(1),
            mode: DecodeMode::Video(ChannelView::Rgb),
        };
        let hidden = DecodeKey {
            selection: VideoSelection::Action(hidden_action.id),
            ..key
        };
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        let ready = finish_video(&mut queue, done);
        assert!(ready.bgra.is_some());
        queue.enqueue(hidden, session.clone(), Some(ready.picture.clone()));
        let job = queue.next_job(key.session_id).unwrap();
        assert!(job.request.cached.is_none());
        let unavailable = finish_video(&mut queue, job.run());
        assert!(unavailable.bgra.is_none());
        let DecodeState::Undecodable { missing_prereq, .. } = &*unavailable.picture.state else {
            panic!("hidden action unexpectedly returned a picture");
        };
        assert_eq!(missing_prereq.stage(), "select");
        assert_eq!(
            yams_diagnostics::DiagnosticReport::capture(missing_prereq).code(),
            "video.selection.hidden"
        );
        queue.enqueue(key, session.clone(), None);
        let late = queue.next_job(key.session_id).unwrap().run();
        queue.enqueue(hidden, session, None);
        assert!(queue.finish(late).is_none());
    }
    #[test]
    fn analysis_retains_measurements_without_allocating_a_display_image() {
        let (session, key) = fixture();
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run_analysis();
        let measured = finish_video(&mut queue, done);
        assert!(measured.picture.state.frame().is_some());
        assert!(measured.picture.histogram.is_some());
        assert!(measured.bgra.is_none());

        queue.enqueue(key, session, Some(measured.picture.clone()));
        let done = queue.next_job(key.session_id).unwrap().run();
        let displayed = finish_video(&mut queue, done);
        assert!(Arc::ptr_eq(
            &measured.picture.state,
            &displayed.picture.state
        ));
        assert!(displayed.bgra.is_some());
    }

    #[test]
    fn stale_result_waiting_for_delivery_is_discarded_and_seeks_coalesce() {
        let (session, mut key) = fixture();
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        for generation in 2..=100 {
            key.decode_gen = DecodeGen(generation);
            queue.enqueue(key, session.clone(), None);
        }
        assert_eq!(queue.pending.len(), 1);
        assert!(queue.next_job(key.session_id).is_none());
        assert!(queue.finish(done).is_none());
        let done = queue.next_job(key.session_id).unwrap().run();
        let rendered = finish_video(&mut queue, done);
        assert_eq!(rendered.key, key);
        assert!(rendered.picture.histogram.is_some());
        assert!(rendered.bgra.is_some());
        key.mode = DecodeMode::Video(ChannelView::LumaY);
        queue.enqueue(key, session, Some(rendered.picture.clone()));
        let done = queue.next_job(key.session_id).unwrap().run();
        let gray = finish_video(&mut queue, done);
        assert!(Arc::ptr_eq(&rendered.picture.state, &gray.picture.state));
        assert_ne!(rendered.bgra, gray.bgra);
        queue.close(key.session_id);
        assert!(queue.idle.is_empty());
    }

    #[test]
    fn audio_analysis_is_session_local_and_superseded_by_video() {
        let (session, mut video) = fixture();
        let audio = DecodeKey {
            mode: DecodeMode::Audio,
            frame_id: session
                .frames
                .iter()
                .find(|frame| frame.kind == FrameKind::Audio)
                .unwrap()
                .id,
            ..video
        };
        let other = DecodeKey {
            session_id: SessionId(2),
            ..audio
        };
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(audio, session.clone(), None);
        queue.enqueue(other, session.clone(), None);
        let stale = queue.next_job(audio.session_id).unwrap().run();
        let current = queue.next_job(other.session_id).unwrap().run();
        video.decode_gen = audio.decode_gen.next();
        queue.enqueue(video, session.clone(), None);
        assert!(queue.finish(stale).is_none());
        let Some(DecodeOutput::Audio(result)) = queue.finish(current) else {
            panic!("expected audio for the other session");
        };
        assert_eq!(result.key, other);
        let analysis = result.analysis.unwrap();
        assert_eq!(analysis.sample_rate, 48_000);
        assert_eq!(analysis.channels.len(), 2);
        assert_eq!(analysis.samples_per_channel, 1024);
        assert!(analysis.channels.iter().all(|c| c.peak > 0.0));
        let done = queue.next_job(video.session_id).unwrap().run();
        assert_eq!(finish_video(&mut queue, done).key, video);

        // The second session can reuse its decoder until it closes.
        queue.enqueue(
            DecodeKey {
                decode_gen: other.decode_gen.next(),
                ..other
            },
            session,
            None,
        );
        assert!(queue.idle.contains_key(&other.session_id));
        let job = queue.next_job(other.session_id).unwrap();
        queue.close(other.session_id);
        assert!(queue.finish(job.run()).is_none());
        assert!(!queue.idle.contains_key(&other.session_id));
    }

    #[test]
    fn changing_playback_providers_invalidates_cached_planes_and_probes() {
        let (session, key) = fixture();
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        let picture = finish_video(&mut queue, done).picture;
        assert!(matches!(&*picture.state, DecodeState::Ready(_)));
        let empty = Playback::default();
        assert!(
            picture
                .trace_prediction_with(&mut empty.video(), &session, (0, 0), || false)
                .is_err()
        );
        let mut queue = DecodeQueue::new(empty);
        queue.enqueue(key, session, Some(picture));
        let job = queue.next_job(key.session_id).unwrap();
        assert!(job.request.cached.is_none());
        let unavailable = finish_video(&mut queue, job.run()).picture;
        assert!(matches!(
            &*unavailable.state,
            DecodeState::Undecodable { .. }
        ));
    }

    #[test]
    fn cached_planes_are_isolated_by_source_session_generation_and_frame() {
        let (session, key) = fixture();
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        let picture = finish_video(&mut queue, done).picture;
        let (other_source, _) = fixture();
        for (request, source) in [
            (key, other_source),
            (
                DecodeKey {
                    selection: VideoSelection::Action(analyzer_core::presentation::DecodeActionId(
                        1,
                    )),
                    ..key
                },
                session.clone(),
            ),
            (
                DecodeKey {
                    session_id: SessionId(2),
                    ..key
                },
                session.clone(),
            ),
            (
                DecodeKey {
                    decode_gen: DecodeGen(2),
                    ..key
                },
                session.clone(),
            ),
            (
                DecodeKey {
                    frame_id: FrameId(key.frame_id.0 + 1),
                    ..key
                },
                session.clone(),
            ),
        ] {
            queue.enqueue(request, source, Some(picture.clone()));
            let job = queue.next_job(request.session_id).unwrap();
            assert!(job.request.cached.is_none());
            queue.finish(job.run());
        }
    }

    fn render_annex_b(bytes: &'static [u8], format: InputFormat, picture: usize) -> DecodedPicture {
        let source = ByteSource::from_bytes("test", bytes.into());
        let session = analyzer_inputs::Inputs::from_source(source, format).unwrap();
        let frame_id = session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .nth(picture)
            .unwrap()
            .id;
        let key = DecodeKey {
            selection: Default::default(),
            session_id: SessionId(1),
            frame_id,
            decode_gen: DecodeGen(1),
            mode: DecodeMode::Video(ChannelView::Rgb),
        };
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(key, Arc::new(session), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        finish_video(&mut queue, done).picture
    }

    #[test]
    fn vvc_coding_units_measure_selected_slots_without_sample_projection() {
        let bytes = include_bytes!("../../inputs/tests/vtm.vvc");
        let inspected = render_annex_b(bytes, analyzer_inputs::formats::VVC_ANNEX_B, 1);
        let image = inspected.state.frame().unwrap();
        let map = image.blocks.as_ref().unwrap();
        let units = map.coding_units().unwrap();
        assert_eq!(units.at(0, 0).unwrap().qp_y, 45);
        assert!(!map.supports_sample_trace());
        assert!(inspected.histogram.is_some());
        assert!(inspected.prediction_stats.is_none());
        let usage = inspected.reference_usage.unwrap();
        assert_eq!(usage.slot(0, 0, 0).unwrap().used, 128 * 96);
    }

    #[test]
    fn vvc_delayed_display_measures_the_producers_actual_slice_lists() {
        use analyzer_core::presentation::{DisplayEventId, PictureId};
        let session = analyzer_inputs::Inputs::from_bytes(
            "cropped.vvc",
            include_bytes!("../../../codec/vvc/tests/vvenc-cu.vvc")
                .as_slice()
                .into(),
            None,
        )
        .unwrap();
        let key = DecodeKey {
            selection: VideoSelection::Display(DisplayEventId(0)),
            session_id: SessionId(7),
            frame_id: FrameId(12),
            decode_gen: DecodeGen(1),
            mode: DecodeMode::Video(ChannelView::Rgb),
        };
        assert_eq!(
            key.selection
                .producer(&session, key.frame_id)
                .unwrap()
                .record,
            FrameId(6)
        );
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        let session = Arc::new(session);
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        let inspected = finish_video(&mut queue, done).picture;
        let usage = inspected.reference_usage.unwrap();
        // VTM 24.0 D_BLOCK_STATISTICS_ALL at POC 0. Clip each RefIdxLX
        // rectangle to 188x90, retaining the partially visible last row.
        for (list, slot, area, cells) in [
            (0, 0, 6096, 394),
            (0, 1, 10688, 676),
            (1, 0, 8544, 544),
            (1, 1, 3600, 234),
        ] {
            let count = usage.slot(0, list, slot).unwrap();
            assert_eq!((count.used, count.used_cells), (area, cells));
            assert_eq!((count.total, count.total_cells), (16920, 1081));
        }
        // The same record reconstructs POC 4. VTM reports no L1[1] use
        // there, even though L0[0] selects that same target.
        let coded = DecodeKey {
            selection: VideoSelection::Picture(PictureId(5)),
            decode_gen: DecodeGen(2),
            ..key
        };
        assert!(coded.selection.belongs_to(&session, coded.frame_id));
        queue.enqueue(coded, session, None);
        let done = queue.next_job(key.session_id).unwrap().run();
        let usage = finish_video(&mut queue, done)
            .picture
            .reference_usage
            .unwrap();
        let unused = usage.slot(0, 1, 1).unwrap();
        assert_eq!((unused.used, unused.total), (0, 16920));
        assert_eq!(usage.slot(0, 0, 0).unwrap().used, 12824);
        assert_eq!(usage.target(FrameId(2)).unwrap().used, 12824);
    }

    #[test]
    fn prediction_replay_checks_source_and_cancellation_and_keeps_the_primary_cursor() {
        let bytes = include_bytes!("../../decode/tests/translation.h265");
        let session = || {
            let source = ByteSource::from_bytes("test.h265", bytes.as_slice().into());
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap()
        };
        let input = Arc::new(session());
        let mut primary = DecodeQueue::new(analyzer_decode::playback());
        let key = DecodeKey {
            selection: Default::default(),
            session_id: SessionId(1),
            frame_id: FrameId(4),
            decode_gen: DecodeGen(1),
            mode: DecodeMode::Video(ChannelView::Rgb),
        };
        primary.enqueue(key, input.clone(), None);
        let done = primary.next_job(key.session_id).unwrap().run();
        let picture = finish_video(&mut primary, done).picture;
        let point = (32, 32);
        assert!(
            picture
                .trace_prediction(&session(), point, || false)
                .is_err()
        );
        assert!(matches!(
            picture.probe_region(&session(), point, Component::Y, 0, || false),
            Err(PredictionError::Unavailable(
                "The source changed after this picture was decoded"
            ))
        ));
        assert!(matches!(
            picture.probe_region(&input, (u32::MAX, 0), Component::Y, 0, || false),
            Err(PredictionError::Unavailable(
                "Sample is outside the requested plane"
            ))
        ));
        assert!(picture.trace_prediction(&input, point, || true).is_err());
        let trace = picture.trace_prediction(&input, point, || false).unwrap();
        assert_eq!(trace.frame, key.frame_id);
        assert_eq!(trace.unit.motion[0].unwrap().dx, -16);
        let report = analyzer_app::project_prediction(&input, &trace).unwrap();
        assert_eq!(report.title, "HEVC · Skip · Merge");
        let reconstruction = analyzer_app::project_reconstruction(
            &trace.reconstruction,
            trace.coded,
            Default::default(),
        )
        .unwrap();
        assert_eq!(
            reconstruction.samples.stage,
            analyzer_app::MatrixStage::PreFilter
        );
        assert!(reconstruction.coefficients.is_err());
        let filters = analyzer_app::project_filters(&trace, Default::default()).unwrap();
        assert_eq!(filters.choices.len(), 3);
        assert_eq!(filters.changed, 0);
        assert_eq!(filters.adjacent_changes, None);
        assert_eq!(filters.selected, filters.locked);
        assert_eq!(filters.sample, "Coded Y (32, 32)");
        assert_eq!(filters.matrices[0].values, filters.matrices[1].values);
        assert!(filters.matrices[2].values.iter().all(|&v| v == 0));
        let cb = analyzer_app::ReconstructionSelection::default()
            .component(analyzer_playback::reconstruction::Component::Cb);
        let chroma = analyzer_app::project_filters(&trace, cb).unwrap();
        assert_eq!(chroma.sample, "Coded Cb (16, 16)");
        assert!(chroma.locked_settings.contains("SAO Off"));
        let mut missing = trace.clone();
        missing.filters = Err("Incomplete filter window");
        assert_eq!(
            analyzer_app::project_filters(&missing, cb).err().as_deref(),
            Some("Incomplete filter window")
        );
        assert!(analyzer_app::project_prediction(&input, &missing).is_some());
        assert!(reconstruction.samples.fields.iter().any(|field| field.stage
            == Some(analyzer_app::MatrixStage::Residual)
            && field.value == "+0"));
        let Some(analyzer_app::DecisionLink::Pair(slot, target)) =
            report.motion.unwrap().rows[0].link
        else {
            panic!("the selected vector should open a pair")
        };
        assert_eq!(
            slot,
            ReferenceSlot {
                slice: 0,
                list: 0,
                index: 0
            }
        );
        assert_eq!(target, FrameId(3));
        let merge = &report.groups[0].rows;
        assert_eq!(merge.iter().filter(|row| row.selected).count(), 1);
        assert!(merge.iter().all(|row| row.link.is_none()));
        assert!(!merge.iter().any(|row| row.label == "MVD"));
        let mut wrong_owner = trace;
        wrong_owner.block.slice_index += 1;
        assert!(analyzer_app::project_prediction(&input, &wrong_owner).is_none());
        assert!(primary.idle.contains_key(&key.session_id));
    }

    #[test]
    fn unused_temporal_inputs_can_open_their_owner_but_cannot_be_paired() {
        use analyzer_app::{DecisionLink, project_prediction};
        use analyzer_decode::VideoDecoder;

        let bytes = include_bytes!("../../decode/tests/tmvp.h265");
        let source = ByteSource::from_bytes("tmvp.h265", bytes.as_slice().into());
        let session =
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap();
        let current = FrameId(5);
        let state = analyzer_decode::playback()
            .video()
            .decode_frame(&session, current);
        let frame = state.frame().unwrap();
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, current, frame, (32, 32), || false)
            .unwrap();
        let report = project_prediction(&session, &trace).unwrap();
        let motion = report.motion.unwrap();
        assert_eq!(motion.rows.len(), 1);
        let slot = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 0,
        };
        assert_eq!(
            motion.rows[0].link,
            Some(DecisionLink::Pair(slot, FrameId(3)))
        );
        let sources: Vec<_> = report
            .groups
            .iter()
            .flat_map(|group| group.rows.iter().filter_map(|r| r.link))
            .collect();
        assert_eq!(sources, [DecisionLink::Collocated(FrameId(4)); 2]);
    }

    #[test]
    fn paired_replay_preserves_the_primary_cursor_and_projects_only_selected_motion() {
        let bytes = include_bytes!("../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("translation.h265", bytes.as_slice().into());
        let session = Arc::new(
            analyzer_inputs::Inputs::from_source(source, analyzer_inputs::formats::HEVC_ANNEX_B)
                .unwrap(),
        );
        let mut primary = DecodeQueue::new(analyzer_decode::playback());
        let mut replay = DecodeQueue::new(analyzer_decode::playback());
        let slot = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 0,
        };
        for (current, target) in [(4, 3), (5, 4)] {
            let key = DecodeKey {
                selection: Default::default(),
                session_id: SessionId(1),
                frame_id: FrameId(current),
                decode_gen: DecodeGen(u64::from(current)),
                mode: DecodeMode::Video(ChannelView::Rgb),
            };
            primary.enqueue(key, session.clone(), None);
            let done = primary.next_job(key.session_id).unwrap().run();
            let picture = finish_video(&mut primary, done).picture;
            let refs = session.picture_references(key.frame_id).unwrap();
            let frame_id = slot.target(refs).unwrap();
            assert_eq!(frame_id, FrameId(target));
            replay.enqueue(DecodeKey { frame_id, ..key }, session.clone(), None);
            let done = replay.next_reference_job().unwrap().run();
            let other = finish_video(&mut replay, done).picture;
            assert!(primary.idle.contains_key(&key.session_id));
            assert!(other.histogram.is_none() && other.reference_usage.is_none());
            let (DecodeState::Ready(a), DecodeState::Ready(b)) = (&*picture.state, &*other.state)
            else {
                panic!("expected verified previews for #{current} and #{target}");
            };
            let map = a.blocks.as_ref().unwrap();
            let cell = map.prediction_at(32, 32).unwrap();
            let point = slot.motion(cell).and_then(|mv| {
                project_reference_point(
                    (32, 32),
                    mv,
                    map.picture_geometry(),
                    b.blocks.as_ref().unwrap().picture_geometry(),
                )
            });
            if current == 4 {
                let point = point.unwrap();
                assert_eq!((point.x_quarters, point.y_quarters), (28 * 4, 30 * 4));
                assert_eq!(point.region, ReferenceRegion::Visible);
                assert_eq!(
                    a.planes.as_u8().unwrap()[0][32 * 64 + 32],
                    b.planes.as_u8().unwrap()[0][30 * 64 + 28]
                );
            } else {
                // #5 lists #4, but this cell uses L0[1] (#3).
                assert_eq!(ReferenceSlot::preferred(refs, cell).unwrap().index, 1);
                assert!(point.is_none());
            }
        }
    }

    #[test]
    fn serial_replay_waits_for_cancelled_tab_and_rejects_late_delivery() {
        let (session, key) = fixture();
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        queue.enqueue(key, session.clone(), None);
        let late = queue.next_reference_job().unwrap().run();
        queue.close(key.session_id);
        let other = DecodeKey {
            session_id: SessionId(2),
            ..key
        };
        queue.enqueue(other, session, None);
        assert!(queue.next_reference_job().is_none());
        assert!(queue.finish(late).is_none());
        let done = queue.next_reference_job().unwrap().run();
        assert_eq!(finish_video(&mut queue, done).key, other);
    }

    #[test]
    fn hevc_skip_uses_the_second_slot_across_the_entire_picture() {
        let bytes = include_bytes!("../../decode/tests/translation.h265");
        let picture = render_annex_b(bytes, analyzer_inputs::formats::HEVC_ANNEX_B, 2);
        let usage = picture.reference_usage.unwrap();
        for (slot, id, used) in [(0, FrameId(4), 0), (1, FrameId(3), 64 * 64)] {
            let coverage = usage.slot(0, 0, slot).unwrap();
            assert_eq!((coverage.used, coverage.total), (used, 64 * 64));
            let target = usage.target(id).unwrap();
            assert_eq!((target.used, target.total), (used, 64 * 64));
            let cells = if slot == 0 { 0 } else { 256 };
            assert_eq!((coverage.used_cells, coverage.total_cells), (cells, 256));
            assert_eq!(target, coverage);
        }
    }

    #[test]
    fn avc_coverage_distinguishes_unused_bipredicted_and_intra_slices() {
        let bytes = include_bytes!("../../decode/tests/avc_cabac.h264");
        let p = render_annex_b(bytes, analyzer_inputs::formats::AVC_ANNEX_B, 1);
        let coverage = p.reference_usage.unwrap().slot(0, 0, 0).unwrap();
        assert_eq!((coverage.used, coverage.total), (0, 62 * 46));

        // B-skip uses both lists, even with zero displacement. Ignore coded padding.
        let b = render_annex_b(bytes, analyzer_inputs::formats::AVC_ANNEX_B, 2);
        let usage = b.reference_usage.unwrap();
        for list in 0..2 {
            let coverage = usage.slot(0, list, 0).unwrap();
            assert_eq!((coverage.used, coverage.total), (62 * 46, 62 * 46));
            // Right and bottom cells are cropped to two visible samples.
            assert_eq!((coverage.used_cells, coverage.total_cells), (192, 192));
        }

        let bytes = include_bytes!("../../decode/tests/avc_cavlc.h264");
        let multi = render_annex_b(bytes, analyzer_inputs::formats::AVC_ANNEX_B, 2);
        // This IDR has two independent slice owners and no reference slots.
        // The absence of reference-use counts must not hide its block map.
        let DecodeState::Ready(frame) = &*multi.state else {
            panic!("expected the multi-slice AVC picture");
        };
        let map = frame.blocks.as_ref().unwrap();
        let owners = [31, 32].map(|y| map.region_at(0, y).unwrap().unit.unwrap());
        assert_ne!(owners[0], owners[1]);
        for (slice, y) in [31, 32].into_iter().enumerate() {
            let cell = map.at(0, y).unwrap();
            assert_eq!(cell.slice_index, slice);
            assert_eq!(cell.motion, [None, None]);
        }
        assert!(multi.reference_usage.is_none());
        let stats = multi.prediction_stats.unwrap();
        assert_eq!(stats.referenced(), 0);
        assert!(stats.cells > 0 && stats.intra + stats.pcm == stats.cells);
    }

    #[test]
    fn cached_hevc_planes_follow_stable_appends_but_not_late_damage_replay() {
        let stream = include_bytes!("../../decode/tests/open_gop.h265");
        let source = ByteSource::from_bytes("live.h265", stream.as_slice().into());
        let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
        let mut builder = SessionBuilder::new(
            analyzer_inputs::formats::HEVC_ANNEX_B,
            SessionOrigin::LiveTransport,
        );
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        let mut render = |snapshot, channel, cached| {
            let key = DecodeKey {
                selection: Default::default(),
                session_id: SessionId(1),
                frame_id: FrameId(4),
                decode_gen: DecodeGen(1),
                mode: DecodeMode::Video(channel),
            };
            queue.enqueue(key, Arc::new(snapshot), cached);
            let done = queue.next_job(key.session_id).unwrap().run();
            finish_video(&mut queue, done)
        };
        let snapshot = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let mut picture = render(snapshot, ChannelView::Rgb, None).picture;
        assert!(matches!(&*picture.state, DecodeState::Ready(_)));
        let original = picture.state.clone();
        let usage = picture.reference_usage.clone().unwrap();
        for (index, height) in [32, 30].into_iter().enumerate() {
            let coverage = usage.slot(index, 0, 0).unwrap();
            assert_eq!((coverage.used, coverage.total), (94 * height, 94 * height));
        }
        let target = usage.target(FrameId(3)).unwrap();
        assert_eq!((target.used, target.total), (94 * 62, 94 * 62));
        for view in [ChannelView::LumaY, ChannelView::ChromaV] {
            // The decoder may not be polled at every publication.
            builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap();
            let snapshot = builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap();
            picture = render(snapshot, view, Some(picture)).picture;
            assert!(Arc::ptr_eq(&original, &picture.state));
            assert!(Arc::ptr_eq(
                &usage,
                picture.reference_usage.as_ref().unwrap()
            ));
        }

        // A late report damages the IDR referenced by the selected delta picture.
        draft.frames[3].is_corrupted = true;
        builder.reset_diagnostics();
        let repair = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let replay = builder.snapshot_appended(source, &mut draft).unwrap();
        assert!(replay.extends_revision(repair.revision));
        assert!(!replay.extends_revision(picture.revision));
        let damaged = render(replay, ChannelView::Rgb, Some(picture));
        assert!(!Arc::ptr_eq(&original, &damaged.picture.state));
        assert!(damaged.summary().corrupted);
        assert!(damaged.bgra.is_none());
        assert!(damaged.picture.histogram.is_none());
        assert!(damaged.picture.reference_usage.is_none());
    }

    #[test]
    fn global_limit_and_close_during_decode() {
        let (session, key) = fixture();
        let mut queue = DecodeQueue::new(analyzer_decode::playback());
        for id in 1..=3 {
            queue.enqueue(
                DecodeKey {
                    session_id: SessionId(id),
                    ..key
                },
                session.clone(),
                None,
            );
        }
        let a = queue.next_job(SessionId(3)).unwrap();
        let b = queue.next_job(SessionId(2)).unwrap();
        assert!(queue.next_job(SessionId(1)).is_none());
        queue.close(SessionId(3));
        assert!(queue.finish(a.run()).is_none());
        assert_eq!(
            finish_video(&mut queue, b.run()).key.session_id,
            SessionId(2)
        );
        assert!(queue.next_job(SessionId(1)).is_some());
    }
}
