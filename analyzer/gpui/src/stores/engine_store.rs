mod comparison;
mod export;
mod files;
mod prediction;
mod regions;
mod scan;
mod unit_syntax;

use comparison::FramePair;
pub(crate) use comparison::ReferenceWindow;
pub(crate) use prediction::{PredictionView, TracePage};
pub(crate) use scan::can_scan_references;

use std::{cell::OnceCell, collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use analyzer_app::{
    AppCommand, AppEffect, AppEvent, ReferenceSlot, ReferenceUsage, ScrollRequest, SessionId,
    SessionState, StageDataKind, TaskId, VideoComparison, WorkspaceEngine, messages::Notice,
};
use analyzer_core::{FrameId, SourceId};
use analyzer_live::{
    CaptureFailure, LiveCaptureError, LiveCaptureHandle, LiveProtocol, LiveStatus,
};
use analyzer_playback::{AudioAnalysis, ChannelView, DecodeError, DecodeState, YuvHistogram};
use analyzer_runtime::{
    Export, OpenedSession,
    decode::{
        AnalyzedAudio, DecodeKey, DecodeMode, DecodeOutput, DecodeQueue, DecodedPicture,
        RenderedPicture,
    },
};
use gpui::{Context, PathPromptOptions, RenderImage, Window};
use gpui_kit::component::WindowExt as _;
use image::{Frame as ImageFrame, RgbaImage};
use rust_i18n::t;
use smallvec::SmallVec;
use yams_diagnostics::{Diagnostic, log_failure, reason};

use super::viewport::BlockOverlay;

struct DisplayFrame {
    key: DecodeKey,
    picture: DecodedPicture,
    display_only: bool,
    image: Option<Arc<RenderImage>>,
    overviews: [OnceCell<Arc<RenderImage>>; 3],
}

impl DisplayFrame {
    fn new(result: RenderedPicture) -> Self {
        Self {
            key: result.key,
            display_only: result.display_only(),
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

#[derive(Default)]
struct SessionCache {
    channel: ChannelView,
    terminal_status: Option<LiveStatus>,
    frame: Option<DisplayFrame>,
    audio: Option<AnalyzedAudio>,
    retry: Option<export::SaveRequest>,
}

pub(crate) fn capture_reason(language: &str, issue: &analyzer_live::CaptureIssue) -> String {
    use analyzer_live::CaptureIssue;
    match issue {
        CaptureIssue::Indexing => t!("capture_indexing", locale = language),
        CaptureIssue::MissingInit => t!("capture_init", locale = language),
        CaptureIssue::MissingFragment => t!("capture_fragment", locale = language),
        CaptureIssue::HttpStatus(code) => {
            t!("capture_status", locale = language, status = code)
        }
        CaptureIssue::Timeout => t!("capture_timeout", locale = language),
        CaptureIssue::Refused => t!("capture_refused", locale = language),
        CaptureIssue::Authentication => t!("capture_auth", locale = language),
        CaptureIssue::Tls => t!("capture_tls", locale = language),
        CaptureIssue::MoqDatagramRequired => t!("capture_moq_datagram", locale = language),
        CaptureIssue::MoqResetStreamAtRequired => {
            t!("capture_moq_reset_stream_at", locale = language)
        }
        CaptureIssue::MoqWebTransportSettingRequired => {
            t!("capture_moq_webtransport_setting", locale = language)
        }
        CaptureIssue::Resolve => t!("capture_host", locale = language),
        CaptureIssue::Limit { .. } => t!("capture_limit", locale = language),
        CaptureIssue::Other => t!("capture_failed", locale = language),
    }
    .into_owned()
}

fn start_failure(error: &LiveCaptureError) -> Notice {
    match error {
        LiveCaptureError::Session(failure) => {
            Notice::new(|language| capture_reason(language, &failure.issue()))
        }
        LiveCaptureError::InvalidUrl(_)
        | LiveCaptureError::MissingHost
        | LiveCaptureError::UnsupportedScheme => {
            Notice::new(|locale| t!("live_invalid", locale = locale))
        }
        LiveCaptureError::Runtime(_) => {
            Notice::new(|locale| t!("capture_runtime", locale = locale))
        }
        LiveCaptureError::StripTransportUnsupported => {
            Notice::new(|locale| t!("capture_strip_unsupported", locale = locale))
        }
        LiveCaptureError::LiveDeliveryUnsupported { protocol } => {
            let label = protocol.label();
            Notice::new(|locale| {
                t!(
                    "capture_live_delivery_unsupported",
                    locale = locale,
                    protocol = label
                )
            })
        }
        LiveCaptureError::CertificatePinsUnsupported => {
            Notice::new(|locale| t!("capture_pins_unsupported", locale = locale))
        }
        LiveCaptureError::InvalidCertificatePin { .. } => {
            Notice::new(|locale| t!("capture_pin_invalid", locale = locale))
        }
        LiveCaptureError::IceServersUnsupported => {
            Notice::new(|locale| t!("capture_ice_unsupported", locale = locale))
        }
        LiveCaptureError::InvalidIceServer(_) => {
            Notice::new(|locale| t!("capture_ice_invalid", locale = locale))
        }
        LiveCaptureError::ControlFull(_) => {
            Notice::new(|locale| t!("capture_queue_full", locale = locale))
        }
        LiveCaptureError::ControlClosed(_) => {
            Notice::new(|locale| t!("capture_queue_closed", locale = locale))
        }
        LiveCaptureError::Indexing(_) => {
            Notice::new(|locale| t!("capture_indexing", locale = locale))
        }
        LiveCaptureError::InitialSnapshot => {
            Notice::new(|locale| t!("capture_snapshot", locale = locale))
        }
        LiveCaptureError::HeaderTooLarge { .. } => {
            Notice::new(|locale| t!("capture_limit", locale = locale))
        }
        LiveCaptureError::StopTimeout => {
            Notice::new(|locale| t!("capture_stop_timeout", locale = locale))
        }
        LiveCaptureError::ProtocolRequired => {
            Notice::new(|locale| t!("capture_protocol_required", locale = locale))
        }
        LiveCaptureError::ProtocolSchemeMismatch { protocol } => {
            let label = protocol.label();
            Notice::new(move |locale| {
                t!(
                    "capture_protocol_mismatch",
                    locale = locale,
                    protocol = label
                )
            })
        }
    }
}

pub(crate) fn render_image(bgra: RgbaImage) -> Arc<RenderImage> {
    Arc::new(RenderImage::new(SmallVec::from_buf([ImageFrame::new(
        bgra,
    )])))
}

/// Platform adapter. Pure decoding, pixel conversion, indexing and file work
/// are dispatched to analyzer-runtime via the GPUI background executor.
pub struct EngineStore {
    pub engine: WorkspaceEngine,
    pub(crate) files: std::collections::BTreeMap<TaskId, files::Opening>,
    // The foreground job owns retry options. Each worker gets an immutable copy.
    file_options: analyzer_inputs::InputOptions,
    initial_effects: Vec<AppEffect>,
    decode: DecodeQueue,
    pair_decode: DecodeQueue,
    pair: Option<FramePair>,
    scan: scan::ScanState,
    unit_running: bool,
    prediction: Option<PredictionView>,
    region: regions::Selection,
    // One parked pre-picture DPB for this workbench, never one per tab.
    prediction_replay: Option<(DecodeKey, analyzer_playback::VideoCursor)>,
    caches: HashMap<SessionId, SessionCache>,
    live_handles: HashMap<SessionId, Arc<LiveCaptureHandle>>,
    // Closing a tab invalidates callbacks but cannot cancel a disk write.
    active_exports: usize,
    pub last_scroll: Option<ScrollRequest>,
}

/// Explicit panel requests from evidence actions. Scrolling to a selection
/// alone must never change a user's saved layout.
pub(crate) struct RecordsRequested(pub SessionId);
impl gpui::EventEmitter<RecordsRequested> for EngineStore {}

/// Emitted even when the originating tab no longer accepts the export result.
pub(crate) struct ExportFinished {
    pub failed: bool,
}
impl gpui::EventEmitter<ExportFinished> for EngineStore {}

impl EngineStore {
    pub fn new(initial_sessions: Vec<OpenedSession>) -> Self {
        let (engine, initial_effects) = WorkspaceEngine::from_prepared(initial_sessions);
        Self {
            engine: engine.with_playback(crate::playback()),
            files: Default::default(),
            file_options: Default::default(),
            initial_effects,
            decode: DecodeQueue::new(crate::playback()),
            pair_decode: DecodeQueue::new(crate::playback()),
            pair: None,
            scan: Default::default(),
            unit_running: false,
            prediction: None,
            region: Default::default(),
            prediction_replay: None,
            caches: HashMap::new(),
            live_handles: HashMap::new(),
            active_exports: 0,
            last_scroll: None,
        }
    }

    pub fn can_restart(&self) -> bool {
        // Quitting cancels reads and stops captures. A disk write must finish
        // in this process before the platform can hand off to the new one.
        self.active_exports == 0
    }

    pub(crate) fn start_background_tasks(
        &mut self,
        launch: crate::Launch,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let effects = std::mem::take(&mut self.initial_effects);
        self.run_effects(effects, None, cx);
        if !launch.paths.is_empty() {
            self.file_options = launch.options;
            self.dispatch_inner(AppCommand::OpenPaths(launch.paths), Some(window), cx);
        }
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

    pub fn active_audio_analysis(&self) -> Option<Result<&AudioAnalysis, &DecodeError>> {
        self.audio_for(self.active_tab())
    }

    pub(crate) fn audio_for(
        &self,
        tab: &SessionState,
    ) -> Option<Result<&AudioAnalysis, &DecodeError>> {
        let audio = self.caches.get(&tab.id)?.audio.as_ref()?;
        matches_target(tab, audio.key).then_some(audio.analysis.as_ref())
    }

    pub fn active_histogram(&self) -> Option<&YuvHistogram> {
        self.frame_for(self.active_tab())?
            .picture
            .histogram
            .as_deref()
    }

    pub fn active_prediction_stats(&self) -> Option<analyzer_app::PredictionStats> {
        self.frame_for(self.active_tab())?.picture.prediction_stats
    }

    pub fn active_reference_usage(&self) -> Option<&ReferenceUsage> {
        self.frame_for(self.active_tab())?
            .picture
            .reference_usage
            .as_deref()
    }

    pub fn active_render_image(&self) -> Option<Arc<RenderImage>> {
        self.frame_for(self.active_tab())?.image.clone()
    }

    pub(crate) fn active_display_only(&self) -> bool {
        self.frame_for(self.active_tab())
            .is_some_and(|frame| frame.display_only)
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
            BlockOverlay::Off | BlockOverlay::Grid | BlockOverlay::Motion => return None,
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

    pub fn active_live_protocol(&self) -> Option<LiveProtocol> {
        Some(self.live_handles.get(&self.engine.active_tab)?.protocol)
    }

    pub fn active_capture_usage(&self) -> Option<analyzer_live::CaptureUsage> {
        self.live_handles
            .get(&self.engine.active_tab)
            .map(|h| h.usage())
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
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        if matches!(&cmd, AppCommand::OpenPaths(paths) if !paths.is_empty()) {
            self.file_options = Default::default();
        }
        self.dispatch_inner(cmd, window, cx);
    }

    fn dispatch_inner(
        &mut self,
        cmd: AppCommand,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        #[cfg(feature = "diagnostics")]
        let _dispatch = crate::diagnostics::command(&cmd, self.engine.active_tab);
        // Every entry point must check before reduce reserves a new task,
        // which would invalidate the range form already on screen.
        if matches!(
            cmd,
            AppCommand::RequestExportSlice | AppCommand::RequestExportReport
        ) && window
            .as_deref_mut()
            .is_some_and(|w| w.has_active_dialog(cx))
        {
            return;
        }
        let browse = match &cmd {
            AppCommand::BrowseRecords(list) => Some(*list),
            _ => None,
        };
        let closing = match &cmd {
            AppCommand::CloseTab(sid) => Some(*sid),
            _ => None,
        };
        if matches!(cmd, AppCommand::ToggleLivePause)
            && let Some(handle) = self.live_handles.get(&self.engine.active_tab)
        {
            handle.set_paused(!self.active_tab().live.paused);
        }
        if matches!(cmd, AppCommand::ClearStatus)
            && self.engine.status_message.is_none()
            && let Some(cache) = self.caches.get_mut(&self.engine.active_tab)
        {
            cache.retry = None;
        }
        let effects = {
            #[cfg(feature = "diagnostics")]
            let _reduce = tracing::trace_span!(target: "analyzer::perf", "Reduce").entered();
            self.engine.reduce(cmd)
        };
        if let Some(sid) = closing
            && self.engine.tab_by_id(sid).is_none()
        {
            self.close_session(sid, window.as_deref_mut(), cx);
        }
        self.run_effects(effects, window, cx);
        cx.notify();
        if let Some(list) = browse
            && self.engine.try_active_tab().is_some_and(|t| {
                t.analysis_view == analyzer_app::AnalysisView::Timing && t.list_tab == list
            })
        {
            cx.emit(RecordsRequested(self.engine.active_tab));
        }
    }

    fn close_session(
        &mut self,
        sid: SessionId,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.decode.close(sid);
        self.pair_decode.close(sid);
        if let Some(handle) = self.live_handles.remove(&sid) {
            handle.stop();
        }
        if let Some(cache) = self.caches.remove(&sid) {
            for img in cache.frame.into_iter().flat_map(DisplayFrame::images) {
                cx.drop_image(img, window.as_deref_mut());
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
                selection: tab.decode_selection,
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
                && let Some(pair) = &self.pair
            {
                self.request_pair(key, pair.comparison, cx);
            }
            self.start_decodes(cx);
        }
        cx.notify();
    }

    pub fn request_live_idr(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.live_handles.get(&self.engine.active_tab) {
            match handle.request_keyframe() {
                Ok(()) => self.engine.set_status(
                    Notice::new(|locale| t!("keyframe_queued", locale = locale)),
                    false,
                ),
                Err(error) => {
                    let message = match error {
                        LiveCaptureError::ControlFull(_) => {
                            Notice::new(|locale| t!("keyframe_full", locale = locale))
                        }
                        _ => Notice::new(|locale| t!("keyframe_stopped", locale = locale)),
                    };
                    self.engine.set_status(message, true);
                }
            }
            cx.notify();
        }
    }

    fn run_effects(
        &mut self,
        effects: Vec<AppEffect>,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.drive_unit_syntax(cx);
        if !self.engine.tabs.is_empty() {
            self.scan.reconcile(
                self.engine.active_tab(),
                self.engine.secondary_tab().is_some(),
            );
            self.reconcile_prediction();
            self.reconcile_pair(cx);
        } else {
            self.release_pair(cx);
            self.scan.clear_source();
            self.prediction_replay = None;
            self.region.clear();
            self.cancel_prediction();
        }
        self.decode.retain(|key| {
            self.engine
                .tab_by_id(key.session_id)
                .is_some_and(|tab| matches_target(tab, key))
        });
        for effect in effects {
            match effect {
                AppEffect::DecodeFrame {
                    selection,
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
                        selection,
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
                        prompt: Some(t!("open_file_prompt").into()),
                    });
                    cx.spawn(async move |this, cx| {
                        let result = rx.await;
                        let _ = this.update(cx, |store, cx| {
                            match result {
                                Ok(Ok(Some(paths))) => {
                                    return store.dispatch(AppCommand::OpenPaths(paths), None, cx);
                                }
                                Ok(Ok(None)) => return,
                                Ok(Err(error)) => {
                                    log_failure!(
                                        WARN,
                                        "analyzer.open_dialog",
                                        error.as_ref(),
                                        reason!("dialog.open"),
                                        "Could not show the file chooser"
                                    );
                                    store.engine.set_status(
                                        Notice::new(|locale| t!("open_failed", locale = locale)),
                                        true,
                                    );
                                }
                                Err(_) => {
                                    tracing::warn!(
                                        operation = "analyzer.open_dialog",
                                        code = "dialog.closed",
                                        "File chooser closed without a result"
                                    );
                                    store.engine.set_status(
                                        Notice::new(|locale| t!("open_closed", locale = locale)),
                                        true,
                                    );
                                }
                            }
                            cx.notify();
                        });
                    })
                    .detach();
                }
                AppEffect::OpenFiles { task_id, paths } => self.open_files(task_id, paths, cx),
                AppEffect::IndexTime { task_id, target } => {
                    if let Some(job) = self.files.get(&task_id) {
                        job.request.request_time(target);
                    }
                }
                AppEffect::CancelOpen(task_id) => {
                    if let Some(task) = self.files.remove(&task_id) {
                        task.request.cancel();
                    }
                }
                AppEffect::StartLiveCapture {
                    task_id,
                    url,
                    protocol,
                    strip_transport,
                } => self.start_live_capture(task_id, url, protocol, strip_transport, cx),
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
        #[cfg(feature = "diagnostics")]
        let publish = crate::diagnostics::publish(key, false);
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
        #[cfg(feature = "diagnostics")]
        publish.record("accepted", true);
        true
    }

    fn publish_picture(&mut self, result: RenderedPicture, cx: &mut Context<Self>) {
        let key = result.key;
        #[cfg(feature = "diagnostics")]
        let publish = crate::diagnostics::publish(key, false);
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
        if self.engine.active_tab == key.session_id {
            self.reconcile_pair(cx);
        }
        #[cfg(feature = "diagnostics")]
        publish.record("accepted", true);
        cx.notify();
    }

    fn start_live_capture(
        &mut self,
        task_id: TaskId,
        url: String,
        protocol: Option<LiveProtocol>,
        strip_transport: bool,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    analyzer_live::capture::start_capture_with_options(
                        url,
                        protocol,
                        strip_transport,
                    )
                    .map(|(handle, snapshot)| {
                        (handle, analyzer_app::PreparedSession::from_arc(snapshot))
                    })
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
                    Err(error) => {
                        if store.engine.pending_live_session(task_id).is_none() {
                            return;
                        }
                        log_failure!(
                            WARN,
                            "analyzer.start_capture",
                            &error,
                            error.diagnostic_or("capture.start"),
                            "Could not start capture",
                            task_id = task_id.0
                        );
                        store.engine.apply_event(AppEvent::LiveCaptureError {
                            task_id,
                            message: start_failure(&error),
                        });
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
                        let update = analyzer_runtime::poll_capture(
                            |rev| worker.snapshot_if_changed(rev),
                            base,
                            status.is_terminal(),
                        );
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
                        let (next, snapshot) = match snapshot {
                            Ok(update) => (next, update),
                            Err(error) => {
                                handle.stop();
                                log_failure!(
                                    ERROR,
                                    "analyzer.capture.index",
                                    &error,
                                    error.diagnostic_or("capture.indexing"),
                                    "Could not publish the capture index",
                                    session_id = sid.0
                                );
                                // End the tab on its last accepted revision. No failed
                                // candidate can replace the user's current selection.
                                let Some(tab) = store.engine.tab_by_id(sid) else {
                                    return false;
                                };
                                let accepted =
                                    tab.live_snapshot_base().prepare(tab.session.clone());
                                (
                                    LiveStatus::Failed(analyzer_live::CaptureIssue::Indexing),
                                    Some(accepted),
                                )
                            }
                        };
                        let changed = next != status;
                        status = next;
                        if let Some(session) = snapshot
                            && (!paused || status.is_terminal())
                        {
                            let event = if status.is_terminal() {
                                // Keep only the status for the toolbar. The collector and its
                                // mutable buffers may be released after this last update.
                                if let Some(error) = handle.failure() {
                                    match &*error {
                                        CaptureFailure::Limit { .. } => log_failure!(
                                            WARN,
                                            "analyzer.capture",
                                            error.as_ref(),
                                            error.diagnostic_or("capture.limit"),
                                            "Capture reached its retention limit",
                                            session_id = sid.0
                                        ),
                                        _ => log_failure!(
                                            ERROR,
                                            "analyzer.capture",
                                            error.as_ref(),
                                            error.diagnostic_or("capture.failed"),
                                            "Stream capture failed",
                                            session_id = sid.0
                                        ),
                                    }
                                }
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
}

fn matches_target(tab: &SessionState, key: DecodeKey) -> bool {
    tab.id == key.session_id
        && tab.decode_gen == key.decode_gen
        && tab.decode_selection == key.selection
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
        for job in self.files.values() {
            job.request.cancel();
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
    use analyzer_inputs::{
        ByteSource, EntityAnchor, FrameKind, SessionBuilder, SessionOrigin, demo, ingest,
    };

    #[test]
    fn unsupported_live_delivery_names_the_selected_protocol_in_both_locales() {
        let protocol = analyzer_inputs::protocols::HLS;
        let error = LiveCaptureError::LiveDeliveryUnsupported { protocol };
        let notice = start_failure(&error);
        assert_eq!(notice.text("en"), error.to_string());
        assert_ne!(notice.text("en"), notice.text("zh-CN"));
        for locale in ["en", "zh-CN"] {
            assert!(notice.text(locale).contains(protocol.label()));
        }
    }

    #[test]
    fn moq_handshake_hints_identify_the_capability_in_both_locales() {
        use analyzer_live::CaptureIssue;

        for (issue, capability) in [
            (CaptureIssue::MoqDatagramRequired, "QUIC DATAGRAM"),
            (
                CaptureIssue::MoqResetStreamAtRequired,
                "QUIC RESET_STREAM_AT",
            ),
            (CaptureIssue::MoqWebTransportSettingRequired, "WebTransport"),
        ] {
            let en = capture_reason("en", &issue);
            let zh = capture_reason("zh-CN", &issue);
            assert_eq!(en, issue.to_string());
            assert_ne!(zh, en);
            for hint in [en, zh] {
                assert!(hint.contains(capability), "{hint}");
            }
        }
    }

    #[test]
    fn display_only_cache_tracks_the_selected_record_and_leaves_probes_empty() {
        use analyzer_playback::{
            Playback,
            display::{DisplayBackend, DisplayBounds, DisplaySurface},
        };
        struct Renderer;
        impl DisplayBackend for Renderer {
            fn render(
                &mut self,
                _: &analyzer_core::AnalysisSession,
                id: FrameId,
                _: DisplayBounds,
                _: &mut dyn FnMut() -> bool,
            ) -> Option<DisplaySurface> {
                DisplaySurface::from_bgra(id, 1, 1, vec![0, 0, 0, 255])
            }
        }

        let bytes = include_bytes!("../../../decode/tests/vp8.ivf");
        let session =
            analyzer_inputs::Inputs::from_bytes("v.ivf", bytes.as_slice().into(), None).unwrap();
        let mut store =
            EngineStore::new(vec![("video".into(), None, PreparedSession::new(session))]);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(1))));
        let key = DecodeKey {
            selection: Default::default(),
            session_id: store.engine.active_tab,
            frame_id: FrameId(1),
            decode_gen: store.active_tab().decode_gen,
            mode: DecodeMode::Video(ChannelView::Rgb),
        };
        let mut queue = DecodeQueue::new(Playback::default().with_display(|| Box::new(Renderer)));
        queue.enqueue(key, store.active_tab().session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        let Some(DecodeOutput::Video(rendered)) = queue.finish(done) else {
            panic!()
        };
        store.caches.entry(key.session_id).or_default().frame = Some(DisplayFrame::new(rendered));
        assert!(store.active_display_only());
        store.engine.active_tab_mut().analysis_view = analyzer_app::AnalysisView::Video;
        let hint = crate::widgets::guide::GuideStrip::guide(&store, BlockOverlay::Off).unwrap();
        assert_eq!(hint.title, rust_i18n::t!("preview_display_only"));
        assert_eq!(hint.body, rust_i18n::t!("guide_display_only_help"));
        assert!(store.active_render_image().is_some());
        assert!(matches!(
            store.active_decode_state(),
            Some(DecodeState::Undecodable { .. })
        ));
        assert!(store.active_histogram().is_none());
        assert!(store.active_reference_usage().is_none());
        store.caches.get_mut(&key.session_id).unwrap().channel = ChannelView::LumaY;
        assert!(!store.active_display_only());
        assert!(store.active_render_image().is_none());
        store.caches.get_mut(&key.session_id).unwrap().channel = ChannelView::Rgb;
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(2))));
        assert!(!store.active_display_only());
        assert!(store.active_render_image().is_none());
    }

    #[test]
    fn comparing_tabs_discards_the_pair_and_cancels_its_in_flight_decode() {
        let open = || {
            let source = ByteSource::from_bytes(
                "test.h265",
                include_bytes!("../../../decode/tests/translation.h265")
                    .as_slice()
                    .into(),
            );
            let session = analyzer_inputs::Inputs::from_source(
                source,
                analyzer_inputs::formats::HEVC_ANNEX_B,
            )
            .unwrap();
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
            selection: Default::default(),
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
        store.queue_pair(key, VideoComparison::Reference(slot));
        let done = store.pair_decode.next_reference_job().unwrap().run();
        assert!(!store.pair_is_stale());
        store
            .engine
            .reduce(AppCommand::SetSecondaryTab(Some(other)));
        assert!(store.pair_is_stale());
        assert!(store.take_pair().is_some());
        assert!(store.pair_decode.finish(done).is_none());
        store.queue_pair(key, VideoComparison::Reference(slot));
        assert!(store.pair_decode.next_reference_job().is_none());
        store.engine.reduce(AppCommand::SetSecondaryTab(None));
        assert!(store.pair.is_none());
    }

    #[test]
    fn paired_replay_shares_a_target_across_slices_but_rejects_late_damage() {
        let bytes = include_bytes!("../../../decode/tests/open_gop.h265");
        let source = ByteSource::from_bytes("live.h265", bytes.as_slice().into());
        let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
        let mut builder = SessionBuilder::new(
            analyzer_inputs::formats::HEVC_ANNEX_B,
            SessionOrigin::LiveTransport,
        );
        let snapshot = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let mut store =
            EngineStore::new(vec![("live".into(), None, PreparedSession::new(snapshot))]);
        let frame_id = FrameId(4);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)));
        let key = DecodeKey {
            selection: Default::default(),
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
        assert!(
            store
                .queue_pair(key, VideoComparison::Reference(slot))
                .is_none()
        );
        let done = store.pair_decode.next_reference_job().unwrap().run();
        let second = ReferenceSlot { slice: 1, ..slot };
        assert!(
            store
                .queue_pair(key, VideoComparison::Reference(second))
                .is_none()
        );
        let waiting = store.active_pair().unwrap();
        assert_eq!(waiting.comparison, VideoComparison::Reference(second));
        assert_eq!(waiting.target, FrameId(3));
        assert!(waiting.state.is_none() && waiting.image.is_none());
        store.engine.active_tab_mut().session = Arc::new(
            builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap(),
        );
        let Some(DecodeOutput::Video(result)) = store.pair_decode.finish(done) else {
            panic!()
        };
        assert!(store.publish_pair(result));
        let ready = store.active_pair().unwrap();
        assert_eq!(ready.target, FrameId(3));
        assert!(matches!(ready.state, Some(DecodeState::Ready(_))));
        assert!(ready.image.is_some());
        assert!(store.pair_decode.next_reference_job().is_none());
        assert_eq!(store.active_tab().selection.selected_frame, Some(frame_id));
        assert_eq!(store.active_tab().pending_decode_frame, Some(frame_id));

        // A channel change reuses planes, but late damage to the same IDR must
        // invalidate even a result that was already waiting for delivery.
        let channel = ChannelView::LumaY;
        store.caches.get_mut(&key.session_id).unwrap().channel = channel;
        let old = store.queue_pair(
            DecodeKey {
                mode: DecodeMode::Video(channel),
                ..key
            },
            VideoComparison::Reference(second),
        );
        assert!(store.active_pair().is_none());
        let done = store.pair_decode.next_reference_job().unwrap().run();
        draft.frames[3].is_corrupted = true;
        builder.reset_diagnostics();
        builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        store.engine.active_tab_mut().session =
            Arc::new(builder.snapshot_appended(source, &mut draft).unwrap());
        let Some(DecodeOutput::Video(stale)) = store.pair_decode.finish(done) else {
            panic!()
        };
        assert!(Arc::ptr_eq(
            &stale.picture.state,
            &old.unwrap().picture.state
        ));
        assert!(!store.publish_pair(stale));
    }

    #[test]
    fn audio_errors_are_bound_to_the_current_tab_frame_and_request() {
        let open = |name: &str| {
            let session =
                analyzer_inputs::Inputs::from_bytes(name, demo::build_demo_flv_bytes(), None)
                    .unwrap();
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
            selection: Default::default(),
            session_id: store.engine.active_tab,
            frame_id: audio,
            decode_gen: store.active_tab().decode_gen,
            mode: DecodeMode::Audio,
        };
        let error = || AnalyzedAudio {
            key,
            analysis: Err(DecodeError::FrameNotFound(audio.0)),
        };
        assert!(store.active_audio_analysis().is_none());
        assert!(store.publish_audio(error()));
        assert!(matches!(
            store.active_audio_analysis(),
            Some(Err(DecodeError::FrameNotFound(id))) if *id == audio.0
        ));
        assert!(store.active_decode_state().is_none());
        assert!(store.active_tab().decode_summary.is_none());
        store
            .engine
            .reduce(AppCommand::SwitchTab(store.engine.tabs[1].id));
        store.engine.reduce(select(audio));
        assert!(store.active_audio_analysis().is_none());
        store.engine.reduce(AppCommand::SwitchTab(key.session_id));
        assert!(matches!(
            store.active_audio_analysis(),
            Some(Err(DecodeError::FrameNotFound(id))) if *id == audio.0
        ));
        store.engine.reduce(select(video));
        assert!(store.active_audio_analysis().is_none());
        store.engine.reduce(select(audio));
        assert!(!store.publish_audio(error()));
        assert!(store.active_audio_analysis().is_none());
    }
}
