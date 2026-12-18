mod prediction;
mod scan;

pub(crate) use prediction::{PredictionView, TracePage};

use std::{
    cell::OnceCell,
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use analyzer_app::{
    AppCommand, AppEffect, AppEvent, FrontendCapabilities, ReferenceSlot, ReferenceUsage,
    ScrollRequest, SessionId, SessionState, StageDataKind, TaskId, WorkspaceEngine,
};
use analyzer_core::{AnalysisSession, FrameId, InputFormat, SourceId};
use analyzer_decode::{AudioAnalysis, ChannelView, DecodeState, HybridVideoDecoder, YuvHistogram};
use analyzer_live::{LiveCaptureHandle, LiveProtocol, LiveStatus};
use analyzer_runtime::{
    Export, OpenedSession,
    decode::{
        AnalyzedAudio, DecodeKey, DecodeMode, DecodeOutput, DecodeQueue, DecodedPicture,
        RenderedPicture,
    },
};
use gpui::{Context, PathPromptOptions, RenderImage, Window};
use image::{Frame as ImageFrame, RgbaImage};
use smallvec::SmallVec;

use super::viewport::BlockOverlay;
use crate::panels::export_dialog;

struct DisplayFrame {
    key: DecodeKey,
    picture: DecodedPicture,
    image: Option<Arc<RenderImage>>,
    overviews: [OnceCell<Arc<RenderImage>>; 3],
}

impl DisplayFrame {
    fn new(result: RenderedPicture) -> Self {
        Self {
            key: result.key,
            picture: result.picture,
            image: result.bgra.map(render_image),
            overviews: Default::default(),
        }
    }

    fn images(self) -> impl Iterator<Item = Arc<RenderImage>> {
        self.image
            .into_iter()
            .chain(self.overviews.into_iter().filter_map(OnceCell::into_inner))
    }
}

/// A slot is a presentation choice. Two slots can share one replay target.
struct ReferencePair {
    primary: DecodeKey,
    source: SourceId,
    revision: u64,
    slot: ReferenceSlot,
    target: FrameId,
    frame: Option<DisplayFrame>,
}

impl ReferencePair {
    fn current(&self, tab: &SessionState, channel: ChannelView) -> bool {
        self.primary.mode == DecodeMode::Video(channel)
            && matches_target(tab, self.primary)
            && self.source == tab.session.source_id
            && (self.revision == tab.session.revision
                || tab.session.extends_revision(self.revision))
    }

    fn key(&self) -> DecodeKey {
        DecodeKey {
            frame_id: self.target,
            ..self.primary
        }
    }
}

pub(crate) struct ReferenceView<'a> {
    pub slot: ReferenceSlot,
    pub target: FrameId,
    pub state: Option<&'a DecodeState>,
    pub image: Option<&'a Arc<RenderImage>>,
}

#[derive(Default)]
struct SessionCache {
    channel: ChannelView,
    terminal_status: Option<LiveStatus>,
    frame: Option<DisplayFrame>,
    audio: Option<AnalyzedAudio>,
    thumbnails: Option<HashMap<FrameId, Arc<RenderImage>>>,
}

pub(super) fn render_image(bgra: RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new(SmallVec::from_buf([ImageFrame::new(
        bgra,
    )])))
}

/// Platform adapter. Pure decoding, pixel conversion, indexing and file work
/// are dispatched to analyzer-runtime via the GPUI background executor.
pub struct EngineStore {
    pub engine: WorkspaceEngine,
    initial_effects: Vec<AppEffect>,
    decode: DecodeQueue,
    reference_decode: DecodeQueue,
    reference: Option<ReferencePair>,
    scan: scan::ScanState,
    prediction: Option<PredictionView>,
    // One parked pre-picture DPB for this workbench, never one per tab.
    prediction_replay: Option<(DecodeKey, HybridVideoDecoder)>,
    caches: HashMap<SessionId, SessionCache>,
    thumbnail_job: Option<(SessionId, Arc<AtomicBool>)>,
    live_handles: HashMap<SessionId, Arc<LiveCaptureHandle>>,
    pub last_scroll: Option<ScrollRequest>,
}

impl EngineStore {
    pub fn new(initial_sessions: Vec<OpenedSession>) -> Self {
        let (engine, initial_effects) =
            WorkspaceEngine::from_prepared(initial_sessions, FrontendCapabilities::gpui());
        Self {
            engine,
            initial_effects,
            decode: DecodeQueue::default(),
            reference_decode: DecodeQueue::default(),
            reference: None,
            scan: Default::default(),
            prediction: None,
            prediction_replay: None,
            caches: HashMap::new(),
            thumbnail_job: None,
            live_handles: HashMap::new(),
            last_scroll: None,
        }
    }

    pub fn start_background_tasks(&mut self, cx: &mut Context<Self>) {
        let effects = std::mem::take(&mut self.initial_effects);
        self.run_effects(effects, None, cx);
    }

    pub fn active_tab(&self) -> &SessionState {
        self.engine.active_tab()
    }

    pub fn active_channel_view(&self) -> ChannelView {
        self.caches
            .get(&self.engine.active_tab)
            .map(|c| c.channel)
            .unwrap_or_default()
    }

    fn frame_for(&self, tab: &SessionState) -> Option<&DisplayFrame> {
        let cache = self.caches.get(&tab.id)?;
        let frame = cache.frame.as_ref()?;
        (frame.key.mode == DecodeMode::Video(cache.channel) && matches_target(tab, frame.key))
            .then_some(frame)
    }

    pub fn active_decode_state(&self) -> Option<&DecodeState> {
        self.frame_for(self.active_tab())
            .map(|frame| &*frame.picture.state)
    }

    pub fn active_audio_analysis(&self) -> Option<Result<&AudioAnalysis, &str>> {
        let tab = self.active_tab();
        let audio = self.caches.get(&tab.id)?.audio.as_ref()?;
        matches_target(tab, audio.key).then(|| audio.analysis.as_ref().map_err(String::as_str))
    }

    pub fn active_histogram(&self) -> Option<&YuvHistogram> {
        self.frame_for(self.active_tab())?
            .picture
            .histogram
            .as_deref()
    }

    pub fn active_reference_usage(&self) -> Option<&ReferenceUsage> {
        self.frame_for(self.active_tab())?
            .picture
            .reference_usage
            .as_deref()
    }

    /// No selected pair, or the selected target with a pending/decoded preview.
    /// Repainting and moving the probe never schedule work.
    pub(crate) fn active_reference(&self) -> Option<ReferenceView<'_>> {
        let pair = self.reference.as_ref()?;
        if self.engine.secondary_tab().is_some()
            || !pair.current(self.active_tab(), self.active_channel_view())
            || !matches!(self.active_decode_state(), Some(DecodeState::Ready(_)))
        {
            return None;
        }
        let frame = pair.frame.as_ref();
        Some(ReferenceView {
            slot: pair.slot,
            target: pair.target,
            state: frame.map(|f| &*f.picture.state),
            image: frame.and_then(|f| f.image.as_ref()),
        })
    }

    pub fn compare_reference(&mut self, slot: ReferenceSlot, cx: &mut Context<Self>) {
        if self.engine.secondary_tab().is_some() {
            return;
        }
        let Some(primary) = self.frame_for(self.active_tab()) else {
            return;
        };
        if matches!(&*primary.picture.state, DecodeState::Ready(_)) {
            self.request_reference(primary.key, slot, cx);
        }
    }

    fn take_reference(&mut self) -> Option<ReferencePair> {
        let pair = self.reference.take()?;
        self.reference_decode.close(pair.primary.session_id);
        Some(pair)
    }

    fn reference_is_stale(&self) -> bool {
        self.reference.as_ref().is_some_and(|pair| {
            self.engine.secondary_tab().is_some()
                || !pair.current(self.active_tab(), self.active_channel_view())
        })
    }

    pub fn clear_reference(&mut self, cx: &mut Context<Self>) {
        if let Some(pair) = self.take_reference() {
            for image in pair.frame.into_iter().flat_map(DisplayFrame::images) {
                cx.drop_image(image, None);
            }
            cx.notify();
        }
    }

    fn request_reference(
        &mut self,
        primary: DecodeKey,
        slot: ReferenceSlot,
        cx: &mut Context<Self>,
    ) {
        for image in self
            .queue_reference(primary, slot)
            .into_iter()
            .flat_map(DisplayFrame::images)
        {
            cx.drop_image(image, None);
        }
        self.start_reference(cx);
        cx.notify();
    }

    fn queue_reference(&mut self, primary: DecodeKey, slot: ReferenceSlot) -> Option<DisplayFrame> {
        if self.engine.secondary_tab().is_some() {
            return None;
        }
        let tab = self.engine.active_tab();
        let target = slot.target(tab.session.picture_references(primary.frame_id)?)?;
        let DecodeMode::Video(channel) = primary.mode else {
            return None;
        };
        if let Some(pair) = &mut self.reference
            && pair.current(tab, channel)
            && pair.target == target
        {
            pair.slot = slot;
            return None;
        }
        let pair = ReferencePair {
            primary,
            source: tab.session.source_id,
            revision: tab.session.revision,
            slot,
            target,
            frame: None,
        };
        let old = self.reference.take().and_then(|pair| pair.frame);
        self.reference_decode.enqueue(
            pair.key(),
            tab.session.clone(),
            old.as_ref().map(|frame| frame.picture.clone()),
        );
        self.reference = Some(pair);
        old
    }

    fn start_reference(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.reference_decode.next_reference_job() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_executor()
                .spawn(async move { job.run() })
                .await;
            let _ = this.update(cx, |store, cx| {
                if let Some(DecodeOutput::Video(result)) = store.reference_decode.finish(done)
                    && store.publish_reference(result)
                {
                    cx.notify();
                }
                store.start_reference(cx);
            });
        })
        .detach();
    }

    fn publish_reference(&mut self, result: RenderedPicture) -> bool {
        if self.engine.secondary_tab().is_some() {
            return false;
        }
        let channel = self.active_channel_view();
        let Some(pair) = &mut self.reference else {
            return false;
        };
        if pair.key() != result.key
            || !pair.current(self.engine.active_tab(), channel)
            || pair.frame.is_some()
        {
            return false;
        }
        // An auxiliary result must never acknowledge the primary decode or change selection.
        pair.frame = Some(DisplayFrame::new(result));
        true
    }

    pub fn active_render_image(&self) -> Option<Arc<RenderImage>> {
        self.frame_for(self.active_tab())?.image.clone()
    }

    /// Each sampled overlay is independent of the pointer and zoom. Evict
    /// all materialized textures together with their source picture.
    pub(crate) fn active_block_overview(
        &self,
        mode: BlockOverlay,
        build: impl FnOnce() -> RgbaImage,
    ) -> Option<Arc<RenderImage>> {
        let frame = self.frame_for(self.active_tab())?;
        let index = match mode {
            BlockOverlay::Qp => 0,
            BlockOverlay::References => 1,
            BlockOverlay::Prediction => 2,
            BlockOverlay::Off | BlockOverlay::Grid => return None,
        };
        Some(
            frame.overviews[index]
                .get_or_init(|| render_image(build()))
                .clone(),
        )
    }

    pub fn comparison_picture(
        &self,
        tab: &SessionState,
    ) -> Option<(ChannelView, &DecodeState, Option<Arc<RenderImage>>)> {
        let frame = self.frame_for(tab)?;
        Some((
            self.caches.get(&tab.id)?.channel,
            &frame.picture.state,
            frame.image.clone(),
        ))
    }

    pub fn thumbnail(&self, session_id: SessionId, frame_id: FrameId) -> Option<Arc<RenderImage>> {
        self.caches
            .get(&session_id)?
            .thumbnails
            .as_ref()?
            .get(&frame_id)
            .cloned()
    }

    pub fn active_live_protocol(&self) -> Option<LiveProtocol> {
        Some(self.live_handles.get(&self.engine.active_tab)?.protocol)
    }

    pub fn active_live_status(&self) -> Option<LiveStatus> {
        self.live_handles
            .get(&self.engine.active_tab)
            .map(|h| h.status())
            .or_else(|| {
                self.caches
                    .get(&self.engine.active_tab)?
                    .terminal_status
                    .clone()
            })
    }

    pub fn dispatch(
        &mut self,
        cmd: AppCommand,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let closing = match &cmd {
            AppCommand::CloseTab(sid) => Some(*sid),
            _ => None,
        };
        if matches!(cmd, AppCommand::ToggleLivePause)
            && let Some(handle) = self.live_handles.get(&self.engine.active_tab)
        {
            handle.set_paused(!self.active_tab().live.paused);
        }
        let effects = self.engine.reduce(cmd);
        if let Some(sid) = closing
            && self.engine.tab_by_id(sid).is_none()
        {
            self.close_session(sid, window.as_deref_mut(), cx);
        }
        self.run_effects(effects, window, cx);
        cx.notify();
    }

    fn close_session(
        &mut self,
        sid: SessionId,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.decode.close(sid);
        self.reference_decode.close(sid);
        if let Some(handle) = self.live_handles.remove(&sid) {
            handle.stop();
        }
        if let Some(cache) = self.caches.remove(&sid) {
            for img in cache.frame.into_iter().flat_map(DisplayFrame::images) {
                cx.drop_image(img, window.as_deref_mut());
            }
            if let Some(images) = cache.thumbnails {
                for img in images.into_values() {
                    cx.drop_image(img, window.as_deref_mut());
                }
            }
        }
        if self
            .last_scroll
            .as_ref()
            .is_some_and(|r| r.session_id == sid)
        {
            self.last_scroll = None;
        }
    }

    pub fn refresh_channel_view(
        &mut self,
        channel: ChannelView,
        _window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let tab = self.engine.active_tab();
        let cache = self.caches.entry(tab.id).or_default();
        if cache.channel == channel {
            return;
        }
        cache.channel = channel;
        if let StageDataKind::Video { frame_id, .. } = tab.stage_data {
            let key = DecodeKey {
                session_id: tab.id,
                frame_id,
                decode_gen: tab.decode_gen,
                mode: DecodeMode::Video(channel),
            };
            let cached = cache
                .frame
                .as_ref()
                .filter(|f| matches_target(tab, f.key))
                .map(|f| f.picture.clone());
            self.decode.enqueue(key, tab.session.clone(), cached);
            if self.engine.secondary_tab().is_none()
                && let Some(pair) = &self.reference
            {
                self.request_reference(key, pair.slot, cx);
            }
            self.start_decodes(cx);
        }
        cx.notify();
    }

    pub fn request_live_idr(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.live_handles.get(&self.engine.active_tab) {
            handle.request_keyframe();
            self.engine.set_status("Requested keyframe", false);
            cx.notify();
        }
    }

    fn run_effects(
        &mut self,
        effects: Vec<AppEffect>,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.scan.reconcile(
            self.engine.active_tab(),
            self.engine.secondary_tab().is_some(),
        );
        self.reconcile_prediction();
        if self.reference_is_stale() {
            self.clear_reference(cx);
        }
        self.decode.retain(|key| {
            self.engine
                .tab_by_id(key.session_id)
                .is_some_and(|tab| matches_target(tab, key))
        });
        for effect in effects {
            match effect {
                AppEffect::DecodeFrame {
                    session_id,
                    frame_id,
                    decode_gen,
                } => {
                    let Some(tab) = self.engine.tab_by_id(session_id) else {
                        continue;
                    };
                    let cache = self.caches.entry(session_id).or_default();
                    let mode = match tab.stage_data {
                        StageDataKind::Video { .. } => DecodeMode::Video(cache.channel),
                        StageDataKind::Audio { .. } => DecodeMode::Audio,
                        _ => continue,
                    };
                    let key = DecodeKey {
                        session_id,
                        frame_id,
                        decode_gen,
                        mode,
                    };
                    if matches_target(tab, key) {
                        self.decode.enqueue(key, tab.session.clone(), None);
                    }
                }
                AppEffect::Scroll(request) => self.last_scroll = Some(request),
                AppEffect::OpenFileDialog => {
                    let rx = cx.prompt_for_paths(PathPromptOptions {
                        files: true,
                        directories: false,
                        multiple: true,
                        prompt: Some("Open Media Stream or Capture".into()),
                    });
                    cx.spawn(async move |this, cx| {
                        if let Ok(Ok(Some(paths))) = rx.await {
                            let _ = this.update(cx, |store, cx| {
                                store.dispatch(AppCommand::OpenPaths(paths), None, cx);
                            });
                        }
                    })
                    .detach();
                }
                AppEffect::OpenFiles { task_id, paths } => {
                    self.engine
                        .set_status(format!("Opening {} file(s)…", paths.len()), false);
                    cx.spawn(async move |this, cx| {
                        let batch = cx
                            .background_executor()
                            .spawn(async move { analyzer_runtime::open_files(paths) })
                            .await;
                        let _ = this.update(cx, |store, cx| {
                            let effects = store.engine.apply_event(AppEvent::FilesOpened {
                                task_id,
                                sessions: batch.sessions,
                                errors: batch.errors,
                            });
                            store.run_effects(effects, None, cx);
                            cx.notify();
                        });
                    })
                    .detach();
                }
                AppEffect::StartLiveCapture {
                    task_id,
                    url,
                    strip_transport,
                } => self.start_live_capture(task_id, url, strip_transport, cx),
                AppEffect::StopLiveCapture { session_id } => {
                    if let Some(handle) = self.live_handles.get(&session_id) {
                        handle.stop();
                    }
                }
                AppEffect::ExportSlice {
                    task_id,
                    session_id,
                } => {
                    self.prompt_clip(task_id, session_id, window.as_deref_mut(), cx);
                }
                AppEffect::ExportReport {
                    task_id,
                    session_id,
                } => {
                    if let Some(tab) = self.engine.tab_by_id(session_id) {
                        self.prompt_export(
                            task_id,
                            session_id,
                            tab.session.clone(),
                            Export::Report,
                            cx,
                        );
                    }
                }
            }
        }
        self.start_decodes(cx);
        self.ensure_thumbnails(cx);
    }

    fn start_decodes(&mut self, cx: &mut Context<Self>) {
        while let Some(job) = self.decode.next_job(self.engine.active_tab) {
            cx.spawn(async move |this, cx| {
                let done = cx
                    .background_executor()
                    .spawn(async move { job.run() })
                    .await;
                let _ = this.update(cx, |store, cx| {
                    match store.decode.finish(done) {
                        Some(DecodeOutput::Video(frame)) => store.publish_picture(frame, cx),
                        Some(DecodeOutput::Audio(audio)) => {
                            if store.publish_audio(audio) {
                                cx.notify();
                            }
                        }
                        None => {}
                    }
                    store.start_decodes(cx);
                });
            })
            .detach();
        }
    }

    fn publish_audio(&mut self, audio: AnalyzedAudio) -> bool {
        let key = audio.key;
        let Some(tab) = self.engine.tab_by_id(key.session_id) else {
            return false;
        };
        if !matches_target(tab, key) || tab.pending_decode_frame != Some(key.frame_id) {
            return false;
        }
        self.engine.apply_event(AppEvent::AudioDecoded {
            session_id: key.session_id,
            frame_id: key.frame_id,
            decode_gen: key.decode_gen,
        });
        self.caches.entry(key.session_id).or_default().audio = Some(audio);
        true
    }

    fn publish_picture(&mut self, result: RenderedPicture, cx: &mut Context<Self>) {
        let key = result.key;
        let Some(tab) = self.engine.tab_by_id(key.session_id) else {
            return;
        };
        let Some(cache) = self.caches.get_mut(&key.session_id) else {
            return;
        };
        if DecodeMode::Video(cache.channel) != key.mode || !matches_target(tab, key) {
            return;
        }
        if tab.pending_decode_frame == Some(key.frame_id) {
            self.engine
                .apply_event(AppEvent::FrameDecoded(result.summary()));
        }
        let new_frame = DisplayFrame::new(result);
        for old in cache
            .frame
            .replace(new_frame)
            .into_iter()
            .flat_map(DisplayFrame::images)
        {
            cx.drop_image(old, None);
        }
        cx.notify();
    }

    /// Only the foreground tab gets a thumbnail pass. A superseded worker
    /// acknowledges cancellation before another one starts.
    fn ensure_thumbnails(&mut self, cx: &mut Context<Self>) {
        let tab = self.engine.active_tab();
        let sid = tab.id;
        if let Some((running, flag)) = &self.thumbnail_job {
            if *running != sid {
                flag.store(true, Ordering::Relaxed);
            }
            return;
        }
        if tab.live.is_live
            || self.live_handles.contains_key(&sid)
            || self.caches.entry(sid).or_default().thumbnails.is_some()
        {
            return;
        }
        let session = tab.session.clone();
        let stop = Arc::new(AtomicBool::new(false));
        self.thumbnail_job = Some((sid, stop.clone()));
        cx.spawn(async move |this, cx| {
            let images = cx
                .background_executor()
                .spawn(async move { analyzer_runtime::thumbnails::build(&session, &stop) })
                .await;
            let _ = this.update(cx, |store, cx| {
                let Some((_, cancelled)) = store.thumbnail_job.take() else {
                    return;
                };
                if !cancelled.load(Ordering::Relaxed)
                    && let Some(cache) = store.caches.get_mut(&sid)
                {
                    cache.thumbnails = Some(
                        images
                            .into_iter()
                            .map(|(id, img)| (id, render_image(img)))
                            .collect(),
                    );
                    cx.notify();
                }
                store.ensure_thumbnails(cx);
            });
        })
        .detach();
    }

    fn start_live_capture(
        &mut self,
        task_id: TaskId,
        url: String,
        strip_transport: bool,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result =
                cx.background_executor()
                    .spawn(async move {
                        analyzer_runtime::start_capture_with_options(url, strip_transport)
                    })
                    .await;
            let _ = this.update(cx, |store, cx| {
                match result {
                    Ok((handle, session)) => {
                        let Some(sid) = store.engine.pending_live_session(task_id) else {
                            handle.stop();
                            return;
                        };
                        let effects = store.engine.apply_event(AppEvent::LiveSessionStarted {
                            task_id,
                            title: handle.display_name().to_owned(),
                            session,
                        });
                        store.live_handles.insert(sid, handle.clone());
                        store.run_effects(effects, None, cx);
                        store.poll_capture(sid, handle, cx);
                    }
                    Err(message) => {
                        store
                            .engine
                            .apply_event(AppEvent::LiveCaptureError { task_id, message });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn poll_capture(&self, sid: SessionId, handle: Arc<LiveCaptureHandle>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut status = LiveStatus::Connecting;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                // Use the last delivered revision, which may lag behind the collector
                // if the user paused while a previous update was in flight.
                let Ok(Some(base)) = this.update(cx, |store, _| {
                    store
                        .engine
                        .tab_by_id(sid)
                        .map(SessionState::live_snapshot_base)
                }) else {
                    break;
                };
                let worker = handle.clone();
                let (next, snapshot) = cx
                    .background_executor()
                    .spawn(async move {
                        // Read status first to guarantee one final snapshot after the collector exits.
                        let status = worker.status();
                        let update =
                            analyzer_runtime::poll_capture(&worker, base, status.is_terminal());
                        (status, update)
                    })
                    .await;
                let keep_polling = this
                    .update(cx, |store, cx| {
                        if !store
                            .live_handles
                            .get(&sid)
                            .is_some_and(|h| Arc::ptr_eq(h, &handle))
                        {
                            return false;
                        }
                        let paused = store
                            .engine
                            .tab_by_id(sid)
                            .is_some_and(|tab| tab.live.paused);
                        let changed = next != status;
                        status = next;
                        if let Some(session) = snapshot
                            && (!paused || status.is_terminal())
                        {
                            let event = if status.is_terminal() {
                                // Keep only the status for the toolbar. The collector and its
                                // mutable buffers may be released after this last update.
                                store.live_handles.remove(&sid);
                                store.caches.entry(sid).or_default().terminal_status =
                                    Some(status.clone());
                                AppEvent::LiveEnded {
                                    session_id: sid,
                                    session,
                                }
                            } else {
                                AppEvent::LiveSnapshot {
                                    session_id: sid,
                                    session,
                                }
                            };
                            let effects = store.engine.apply_event(event);
                            store.run_effects(effects, None, cx);
                            cx.notify();
                        } else if changed {
                            cx.notify();
                        }
                        !status.is_terminal()
                    })
                    .unwrap_or(false);
                if !keep_polling {
                    break;
                }
            }
        })
        .detach();
    }

    fn prompt_clip(
        &mut self,
        task_id: TaskId,
        sid: SessionId,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.engine.tab_by_id(sid) else {
            return;
        };
        if !export_dialog::available(tab) {
            self.finish_export(
                task_id,
                "No exportable media in this session".into(),
                true,
                cx,
            );
            return;
        }
        let Some(window) = window else {
            self.finish_export(task_id, "No window for export".into(), true, cx);
            return;
        };
        // Preview and save the same snapshot even if a live capture appends frames
        // or another tab finishes loading while the dialog is open.
        let session = tab.session.clone();
        let store = cx.weak_entity();
        export_dialog::open(tab, window, cx, move |result, cx| {
            let _ = store.update(cx, |store, cx| {
                if let Some(range) = result {
                    store.prompt_export(task_id, sid, session, Export::Slice(range), cx);
                } else {
                    store.finish_export(task_id, "Export cancelled".into(), false, cx);
                }
            });
        });
    }

    pub(super) fn export_audio(
        &mut self,
        context: Arc<analyzer_decode::AudioContext>,
        samples: std::ops::Range<usize>,
        cx: &mut Context<Self>,
    ) {
        let task_id = self.engine.begin_export();
        let tab = self.active_tab();
        self.prompt_export(
            task_id,
            tab.id,
            tab.session.clone(),
            Export::Audio { context, samples },
            cx,
        );
    }

    fn prompt_export(
        &mut self,
        task_id: TaskId,
        sid: SessionId,
        session: Arc<AnalysisSession>,
        export: Export,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.engine.tab_by_id(sid) else {
            return;
        };
        let suggested = match &export {
            Export::Slice(range) => {
                let ext = match session.format {
                    InputFormat::Flv => "flv",
                    InputFormat::AnnexBH264 => "h264",
                    InputFormat::AnnexBHevc => "h265",
                    InputFormat::Av1Obu => "obu",
                    InputFormat::Ivf => "ivf",
                    InputFormat::AacAdts => "aac",
                    _ => {
                        self.finish_export(task_id, "Unsupported media format".into(), true, cx);
                        return;
                    }
                };
                format!("slice_{}_{}.{}", range.start_frame, range.end_frame, ext)
            }
            Export::Report => format!("{}_doctor.md", tab.title.replace([' ', '/', ':'], "_")),
            Export::Dependencies(graph) => {
                let (x, y) = graph.locked_visible_luma;
                format!(
                    "dependencies_{}_{:?}_{x}_{y}.json",
                    graph.nodes[0].address.frame.0, graph.component
                )
            }
            Export::Audio { context, samples } => {
                let millis = |n: usize| {
                    (context.start_us as f64 / 1000.
                        + n as f64 * 1000. / f64::from(context.pcm.sample_rate))
                    .round() as i64
                };
                format!(
                    "audio_{}-{}ms.wav",
                    millis(samples.start),
                    millis(samples.end)
                )
            }
        };
        let default_dir = tab
            .source_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));
        cx.spawn(async move |this, cx| {
            let path = rx.await;
            let Ok(Some(open_recordings)) = this.update(cx, |store, _| {
                store.engine.tab_by_id(sid)?;
                Some(
                    store
                        .engine
                        .tabs
                        .iter()
                        .filter_map(|tab| tab.source_path.clone())
                        .collect::<Vec<_>>(),
                )
            }) else {
                return;
            };
            let (message, failed) = match path {
                Ok(Ok(Some(path))) => {
                    cx.background_executor()
                        .spawn(async move {
                            match export.write(&session, &path, &open_recordings) {
                                Ok(()) => (format!("Saved {}", path.display()), false),
                                Err(err) => (format!("Export failed: {err}"), true),
                            }
                        })
                        .await
                }
                Ok(Ok(None)) | Err(_) => ("Export cancelled".to_owned(), false),
                Ok(Err(err)) => (format!("Save dialog failed: {err}"), true),
            };
            let _ = this.update(cx, |store, cx| {
                store.finish_export(task_id, message, failed, cx)
            });
        })
        .detach();
    }

    fn finish_export(
        &mut self,
        task_id: TaskId,
        message: String,
        is_error: bool,
        cx: &mut Context<Self>,
    ) {
        self.engine.apply_event(AppEvent::ExportFinished {
            task_id,
            message,
            is_error,
        });
        cx.notify();
    }
}

fn matches_target(tab: &SessionState, key: DecodeKey) -> bool {
    tab.id == key.session_id
        && tab.decode_gen == key.decode_gen
        && match (&tab.stage_data, key.mode) {
            (StageDataKind::Video { frame_id, .. }, DecodeMode::Video(_))
            | (StageDataKind::Audio { frame_id, .. }, DecodeMode::Audio) => {
                *frame_id == key.frame_id
            }
            _ => false,
        }
}

impl Drop for EngineStore {
    fn drop(&mut self) {
        if let Some((_, flag)) = &self.thumbnail_job {
            flag.store(true, Ordering::Relaxed);
        }
        for handle in self.live_handles.values() {
            handle.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::PreparedSession;
    use analyzer_core::{
        ByteSource, EntityAnchor, FrameKind, SessionBuilder, SessionOrigin, demo, ingest,
    };

    #[test]
    fn comparing_tabs_discards_the_pair_and_cancels_its_in_flight_decode() {
        let open = || {
            let source = ByteSource::from_bytes(
                "test.h265",
                include_bytes!("../../../decode/tests/translation.h265")
                    .as_slice()
                    .into(),
            );
            let session = AnalysisSession::from_source(source, InputFormat::AnnexBHevc).unwrap();
            ("video".into(), None, PreparedSession::new(session))
        };
        let mut store = EngineStore::new(vec![open(), open()]);
        let frame_id = FrameId(4);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)));
        let other = store
            .engine
            .tabs
            .iter()
            .find(|t| t.id != store.engine.active_tab)
            .unwrap()
            .id;
        let key = DecodeKey {
            session_id: store.engine.active_tab,
            frame_id,
            decode_gen: store.active_tab().decode_gen,
            mode: DecodeMode::Video(store.active_channel_view()),
        };
        let slot = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 0,
        };
        store.queue_reference(key, slot);
        let done = store.reference_decode.next_reference_job().unwrap().run();
        assert!(!store.reference_is_stale());
        store
            .engine
            .reduce(AppCommand::SetSecondaryTab(Some(other)));
        assert!(store.reference_is_stale());
        assert!(store.take_reference().is_some());
        assert!(store.reference_decode.finish(done).is_none());
        store.queue_reference(key, slot);
        assert!(store.reference_decode.next_reference_job().is_none());
        store.engine.reduce(AppCommand::SetSecondaryTab(None));
        assert!(store.reference.is_none());
    }

    #[test]
    fn paired_replay_shares_a_target_across_slices_but_rejects_late_damage() {
        let bytes = include_bytes!("../../../decode/tests/open_gop.h265");
        let source = ByteSource::from_bytes("live.h265", bytes.as_slice().into());
        let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
        let mut builder =
            SessionBuilder::new(InputFormat::AnnexBHevc, SessionOrigin::LiveTransport);
        let snapshot = builder.snapshot_appended(source.clone(), &mut draft);
        let mut store =
            EngineStore::new(vec![("live".into(), None, PreparedSession::new(snapshot))]);
        let frame_id = FrameId(4);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)));
        let key = DecodeKey {
            session_id: store.engine.active_tab,
            frame_id,
            decode_gen: store.active_tab().decode_gen,
            mode: DecodeMode::Video(store.active_channel_view()),
        };
        store
            .decode
            .enqueue(key, store.active_tab().session.clone(), None);
        let done = store.decode.next_job(key.session_id).unwrap().run();
        let Some(DecodeOutput::Video(main)) = store.decode.finish(done) else {
            panic!()
        };
        store.caches.entry(key.session_id).or_default().frame = Some(DisplayFrame::new(main));
        let slot = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 0,
        };
        assert!(store.queue_reference(key, slot).is_none());
        let done = store.reference_decode.next_reference_job().unwrap().run();
        let second = ReferenceSlot { slice: 1, ..slot };
        assert!(store.queue_reference(key, second).is_none());
        let waiting = store.active_reference().unwrap();
        assert_eq!(waiting.slot, second);
        assert_eq!(waiting.target, FrameId(3));
        assert!(waiting.state.is_none() && waiting.image.is_none());
        store.engine.active_tab_mut().session =
            Arc::new(builder.snapshot_appended(source.clone(), &mut draft));
        let Some(DecodeOutput::Video(result)) = store.reference_decode.finish(done) else {
            panic!()
        };
        assert!(store.publish_reference(result));
        let ready = store.active_reference().unwrap();
        assert_eq!(ready.target, FrameId(3));
        assert!(matches!(ready.state, Some(DecodeState::Ready(_))));
        assert!(ready.image.is_some());
        assert!(store.reference_decode.next_reference_job().is_none());
        assert_eq!(store.active_tab().selection.selected_frame, Some(frame_id));
        assert_eq!(store.active_tab().pending_decode_frame, Some(frame_id));

        // A channel change reuses planes, but late damage to the same IDR must
        // invalidate even a result that was already waiting for delivery.
        let channel = ChannelView::LumaY;
        store.caches.get_mut(&key.session_id).unwrap().channel = channel;
        let old = store.queue_reference(
            DecodeKey {
                mode: DecodeMode::Video(channel),
                ..key
            },
            second,
        );
        assert!(store.active_reference().is_none());
        let done = store.reference_decode.next_reference_job().unwrap().run();
        draft.frames[3].is_corrupted = true;
        builder.reset_diagnostics();
        builder.snapshot_appended(source.clone(), &mut draft);
        store.engine.active_tab_mut().session =
            Arc::new(builder.snapshot_appended(source, &mut draft));
        let Some(DecodeOutput::Video(stale)) = store.reference_decode.finish(done) else {
            panic!()
        };
        assert!(Arc::ptr_eq(
            &stale.picture.state,
            &old.unwrap().picture.state
        ));
        assert!(!store.publish_reference(stale));
    }

    #[test]
    fn audio_errors_are_bound_to_the_current_tab_frame_and_request() {
        let open = |name: &str| {
            let session =
                AnalysisSession::from_bytes(name, demo::build_demo_flv_bytes(), None).unwrap();
            (name.to_owned(), None, PreparedSession::new(session))
        };
        let mut store = EngineStore::new(vec![open("a.flv"), open("b.flv")]);
        let tab = store.active_tab();
        let video = tab.selection.selected_frame.unwrap();
        let audio = tab
            .session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        let select = |id| AppCommand::SelectAnchor(EntityAnchor::Frame(id));
        store.engine.reduce(select(audio));
        let key = DecodeKey {
            session_id: store.engine.active_tab,
            frame_id: audio,
            decode_gen: store.active_tab().decode_gen,
            mode: DecodeMode::Audio,
        };
        let error = || AnalyzedAudio {
            key,
            analysis: Err("AAC error".into()),
        };
        assert!(store.active_audio_analysis().is_none());
        assert!(store.publish_audio(error()));
        assert_eq!(store.active_audio_analysis(), Some(Err("AAC error")));
        assert!(store.active_decode_state().is_none());
        assert!(store.active_tab().decode_summary.is_none());
        store
            .engine
            .reduce(AppCommand::SwitchTab(store.engine.tabs[1].id));
        store.engine.reduce(select(audio));
        assert!(store.active_audio_analysis().is_none());
        store.engine.reduce(AppCommand::SwitchTab(key.session_id));
        assert_eq!(store.active_audio_analysis(), Some(Err("AAC error")));
        store.engine.reduce(select(video));
        assert!(store.active_audio_analysis().is_none());
        store.engine.reduce(select(audio));
        assert!(!store.publish_audio(error()));
        assert!(store.active_audio_analysis().is_none());
    }
}
