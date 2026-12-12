use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use analyzer_app::{
    AppCommand, AppEffect, AppEvent, DecodeGen, DecodeSummary, FrontendCapabilities, ScrollRequest,
    SessionId, SessionState, TaskId, WorkspaceEngine,
};
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, InputFormat, export_doctor_json, export_doctor_markdown,
    export_sample_bytes,
};
use analyzer_decode::{ChannelView, DecodeState, HybridVideoDecoder, VideoDecoder};
use analyzer_live::LiveCaptureHandle;
use gpui::{Context, PathPromptOptions, RenderImage, Window};
use image::{Frame as ImageFrame, RgbaImage, imageops::FilterType};
use smallvec::SmallVec;

/// GPUI runtime adapter owning [`WorkspaceEngine`] plus platform effect caches & workers.
pub struct EngineStore {
    pub engine: WorkspaceEngine,
    decoders: HashMap<SessionId, HybridVideoDecoder>,
    decode_states: HashMap<SessionId, (DecodeGen, DecodeState)>,
    render_images: HashMap<SessionId, (DecodeGen, Arc<RenderImage>)>,
    thumbnails: HashMap<(SessionId, FrameId), Arc<RenderImage>>,
    thumbnails_requested: HashSet<SessionId>,
    live_handles: HashMap<SessionId, Arc<LiveCaptureHandle>>,
    live_poller_running: bool,
    pub last_scroll: Option<ScrollRequest>,
}

impl EngineStore {
    pub fn new(
        initial_sessions: Vec<(String, Option<PathBuf>, AnalysisSession)>,
        channel_view: ChannelView,
    ) -> Self {
        let (engine, init_effects) =
            WorkspaceEngine::new(initial_sessions, FrontendCapabilities::gpui());
        let mut store = Self {
            engine,
            decoders: HashMap::new(),
            decode_states: HashMap::new(),
            render_images: HashMap::new(),
            thumbnails: HashMap::new(),
            thumbnails_requested: HashSet::new(),
            live_handles: HashMap::new(),
            live_poller_running: false,
            last_scroll: None,
        };
        for effect in init_effects {
            store.exec_sync_effect(effect, channel_view, None);
        }
        store
    }

    #[inline]
    pub fn active_tab(&self) -> &SessionState {
        self.engine.active_tab()
    }

    #[inline]
    pub fn active_decode_state(&self) -> Option<&DecodeState> {
        let sid = self.engine.active_tab().id;
        self.decode_states.get(&sid).map(|(_, st)| st)
    }

    #[inline]
    pub fn active_render_image(&self) -> Option<Arc<RenderImage>> {
        let sid = self.engine.active_tab().id;
        self.render_images.get(&sid).map(|(_, img)| img.clone())
    }

    #[inline]
    pub fn thumbnail(&self, session_id: SessionId, frame_id: FrameId) -> Option<Arc<RenderImage>> {
        self.thumbnails.get(&(session_id, frame_id)).cloned()
    }

    /// Spawn a background worker to decode & downscale up to 48 video thumbnails for the active
    /// tab once, populating the timeline Filmstrip cache without stalling the UI thread.
    pub fn ensure_thumbnails_for_active(&mut self, cx: &mut Context<Self>) {
        let tab = self.engine.active_tab();
        let sid = tab.id;
        if tab.is_live || !self.thumbnails_requested.insert(sid) {
            return;
        }
        let target_ids = select_thumbnail_frame_ids(&tab.session, 48);
        if target_ids.is_empty() {
            return;
        }
        let session = tab.session.clone();

        cx.spawn(async move |this, cx| {
            let decoded_thumbs = cx
                .background_executor()
                .spawn(async move {
                    let mut dec = HybridVideoDecoder::new();
                    let mut out = Vec::with_capacity(target_ids.len());
                    for fid in target_ids {
                        let state = dec.decode_frame(&session, fid);
                        let frame_opt = match state {
                            DecodeState::Ready(f) => Some(f),
                            DecodeState::CorruptedBestEffort { frame, .. } => Some(frame),
                            DecodeState::Undecodable { .. } => None,
                        };
                        if let Some(frame) = frame_opt
                            && let Some((tw, th, bgra)) = downscale_frame_bgra(&frame, 96, 54)
                        {
                            out.push((fid, tw, th, bgra));
                        }
                    }
                    out
                })
                .await;

            let _ = this.update(cx, |store, cx| {
                if store.engine.tab_by_id(sid).is_none() {
                    return;
                }
                for (fid, tw, th, bgra) in decoded_thumbs {
                    if let Some(rgba_img) = RgbaImage::from_raw(tw, th, bgra) {
                        let img =
                            Arc::new(RenderImage::new(SmallVec::from_buf([ImageFrame::new(
                                rgba_img,
                            )])));
                        store.thumbnails.insert((sid, fid), img);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn active_live_status(&self) -> Option<analyzer_live::LiveStatus> {
        self.live_handles
            .get(&self.engine.active_tab().id)
            .map(|h| h.status())
    }

    pub fn dispatch(
        &mut self,
        cmd: AppCommand,
        channel_view: ChannelView,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let should_ensure_thumbs = matches!(cmd, AppCommand::SwitchTab(_));
        let closed_tabs = matches!(cmd, AppCommand::CloseTab(_));
        if matches!(cmd, AppCommand::ToggleLivePause)
            && let Some(handle) = self.live_handles.get(&self.engine.active_tab().id)
        {
            handle.set_paused(!self.engine.active_tab().live_paused);
        }

        let effects = self.engine.reduce(cmd);
        self.run_effects(effects, channel_view, window, cx);
        if closed_tabs {
            let active_ids: HashSet<SessionId> = self.engine.tabs.iter().map(|t| t.id).collect();
            self.thumbnails
                .retain(|(sid, _), _| active_ids.contains(sid));
            self.thumbnails_requested
                .retain(|sid| active_ids.contains(sid));
        }
        if should_ensure_thumbs {
            self.ensure_thumbnails_for_active(cx);
        }
        cx.notify();
    }

    pub fn refresh_channel_view(
        &mut self,
        channel_view: ChannelView,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let sid = self.engine.active_tab().id;
        if let Some((gen_tok, old)) = self.render_images.remove(&sid)
            && let Some(w) = window
        {
            let _ = w.drop_image(old);
            let _ = gen_tok;
        }
        if let Some((gen_tok, state)) = self.decode_states.get(&sid)
            && let Some(img) = build_render_image(state, channel_view)
        {
            self.render_images.insert(sid, (*gen_tok, img));
        }
        cx.notify();
    }

    pub fn request_live_idr(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = self.live_handles.get(&self.engine.active_tab().id) {
            handle.request_keyframe();
            self.engine.set_status("Sent RequestKeyFrame", false);
            cx.notify();
        }
    }

    fn run_effects(
        &mut self,
        effects: Vec<AppEffect>,
        channel_view: ChannelView,
        mut window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        for effect in effects {
            match effect {
                AppEffect::DecodeFrame { .. } | AppEffect::Scroll(_) => {
                    self.exec_sync_effect(effect, channel_view, window.as_deref_mut());
                }
                AppEffect::OpenFileDialog => {
                    let rx = cx.prompt_for_paths(PathPromptOptions {
                        files: true,
                        directories: false,
                        multiple: true,
                        prompt: Some("Open Media Stream or Capture".into()),
                    });
                    cx.spawn(async move |this, cx| {
                        let Ok(Ok(Some(paths))) = rx.await else {
                            return;
                        };
                        let _ = this.update(cx, |store, cx| {
                            store.dispatch(AppCommand::OpenPaths(paths), channel_view, None, cx);
                        });
                    })
                    .detach();
                }
                AppEffect::OpenFiles { task_id, paths } => {
                    let mut sessions = Vec::new();
                    let mut errors = Vec::new();
                    for path in paths {
                        match AnalysisSession::open_file(&path) {
                            Ok(session) => {
                                let title = session.name.clone();
                                sessions.push((title, Some(path), session));
                            }
                            Err(err) => {
                                errors.push(format!("{}: {err}", path.display()));
                            }
                        }
                    }
                    let follow_up = self.engine.apply_event(AppEvent::FilesOpened {
                        task_id,
                        sessions,
                        errors,
                    });
                    self.run_effects(follow_up, channel_view, window.as_deref_mut(), cx);
                    self.ensure_thumbnails_for_active(cx);
                }
                AppEffect::StartLiveCapture { task_id, url } => {
                    self.start_live_capture(task_id, &url, channel_view, cx);
                }
                AppEffect::StopLiveCapture { session_id } => {
                    if let Some(handle) = self.live_handles.remove(&session_id) {
                        handle.stop();
                    }
                    self.decoders.remove(&session_id);
                    self.decode_states.remove(&session_id);
                    self.thumbnails.retain(|(sid, _), _| *sid != session_id);
                    self.thumbnails_requested.remove(&session_id);
                    if let Some((_, img)) = self.render_images.remove(&session_id)
                        && let Some(w) = window.as_deref_mut()
                    {
                        let _ = w.drop_image(img);
                    }
                }
                AppEffect::ExportSlice {
                    task_id,
                    session_id,
                } => {
                    self.prompt_export_slice(task_id, session_id, cx);
                }
                AppEffect::ExportReport {
                    task_id,
                    session_id,
                } => {
                    self.prompt_export_report(task_id, session_id, cx);
                }
            }
        }
    }

    fn exec_sync_effect(
        &mut self,
        effect: AppEffect,
        channel_view: ChannelView,
        window: Option<&mut Window>,
    ) {
        match effect {
            AppEffect::DecodeFrame {
                session_id,
                frame_id,
                decode_gen,
            } => {
                let Some(tab) = self.engine.tab_by_id(session_id) else {
                    return;
                };
                if tab.decode_gen != decode_gen {
                    return;
                }
                let session = tab.session.clone();
                let decoder = self.decoders.entry(session_id).or_default();
                let state = decoder.decode_frame(&session, frame_id);

                let summary = match &state {
                    DecodeState::Ready(frame) => DecodeSummary {
                        session_id,
                        frame_id,
                        decode_gen,
                        width: frame.width,
                        height: frame.height,
                        corrupted: false,
                        error: None,
                    },
                    DecodeState::CorruptedBestEffort { frame, .. } => DecodeSummary {
                        session_id,
                        frame_id,
                        decode_gen,
                        width: frame.width,
                        height: frame.height,
                        corrupted: true,
                        error: None,
                    },
                    DecodeState::Undecodable { missing_prereq, .. } => DecodeSummary {
                        session_id,
                        frame_id,
                        decode_gen,
                        width: 0,
                        height: 0,
                        corrupted: true,
                        error: Some(missing_prereq.clone()),
                    },
                };

                if let Some(w) = window
                    && let Some((_, old)) = self.render_images.remove(&session_id)
                {
                    let _ = w.drop_image(old);
                }
                if let Some(img) = build_render_image(&state, channel_view) {
                    self.render_images.insert(session_id, (decode_gen, img));
                }
                self.decode_states.insert(session_id, (decode_gen, state));
                self.engine.apply_event(AppEvent::FrameDecoded(summary));
            }
            AppEffect::Scroll(req) => {
                self.last_scroll = Some(req);
            }
            _ => {}
        }
    }

    fn start_live_capture(
        &mut self,
        task_id: TaskId,
        url: &str,
        channel_view: ChannelView,
        cx: &mut Context<Self>,
    ) {
        match LiveCaptureHandle::start(url) {
            Ok(handle) => {
                let initial = handle.snapshot();
                let follow_up = self.engine.apply_event(AppEvent::LiveSessionStarted {
                    task_id,
                    title: format!("LIVE: {url}"),
                    session: initial,
                });
                let sid = self.engine.active_tab().id;
                self.live_handles.insert(sid, handle);
                self.run_effects(follow_up, channel_view, None, cx);
                self.ensure_live_poller(cx);
            }
            Err(err) => {
                self.engine.apply_event(AppEvent::LiveCaptureError {
                    task_id,
                    message: format!("Live pull error: {err}"),
                });
            }
        }
    }

    fn ensure_live_poller(&mut self, cx: &mut Context<Self>) {
        if self.live_poller_running {
            return;
        }
        self.live_poller_running = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep_going = this
                    .update(cx, |store, cx| {
                        let pairs: Vec<(SessionId, Arc<LiveCaptureHandle>)> = store
                            .live_handles
                            .iter()
                            .map(|(sid, h)| (*sid, h.clone()))
                            .collect();
                        let mut any_active = false;
                        for (sid, handle) in pairs {
                            if !handle.status().is_terminal() {
                                any_active = true;
                            }
                            let snapshot = handle.snapshot();
                            let follow_up = store.engine.apply_event(AppEvent::LiveSnapshot {
                                session_id: sid,
                                session: snapshot,
                            });
                            store.run_effects(follow_up, ChannelView::Rgb, None, cx);
                        }
                        if !any_active {
                            store.live_poller_running = false;
                        }
                        cx.notify();
                        any_active
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    fn prompt_export_slice(
        &mut self,
        task_id: TaskId,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.engine.tab_by_id(session_id) else {
            return;
        };
        let Some(range) = tab.effective_export_range() else {
            self.engine.apply_event(AppEvent::ExportFinished {
                task_id,
                message: "No frame range available to export".to_owned(),
                is_error: true,
            });
            return;
        };
        let format = tab.session.format;
        let ext = match format {
            InputFormat::Flv => "flv",
            InputFormat::AnnexBH264 => "h264",
            InputFormat::AnnexBHevc => "h265",
            InputFormat::Av1Obu => "obu",
            InputFormat::Ivf => "ivf",
            InputFormat::AacAdts => "aac",
            other => {
                self.engine.apply_event(AppEvent::ExportFinished {
                    task_id,
                    message: format!("Sample export not supported for {}", other.short_label()),
                    is_error: true,
                });
                return;
            }
        };
        let default_dir = tab
            .source_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = format!("slice_{}_{}.{}", range.start_frame, range.end_frame, ext);
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |store, cx| {
                let res = store
                    .engine
                    .tab_by_id(session_id)
                    .ok_or_else(|| {
                        analyzer_core::AnalyzerError::InspectionUnavailable("session closed".into())
                    })
                    .and_then(|tab| export_sample_bytes(&tab.session, range))
                    .and_then(|bytes| std::fs::write(&dest, &bytes).map_err(Into::into));
                let (message, is_error) = match res {
                    Ok(()) => (format!("Exported GOP slice to {}", dest.display()), false),
                    Err(err) => (format!("Export failed: {err}"), true),
                };
                store.engine.apply_event(AppEvent::ExportFinished {
                    task_id,
                    message,
                    is_error,
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn prompt_export_report(
        &mut self,
        task_id: TaskId,
        session_id: SessionId,
        cx: &mut Context<Self>,
    ) {
        let Some(tab) = self.engine.tab_by_id(session_id) else {
            return;
        };
        let default_dir = tab
            .source_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = format!("{}_doctor.md", tab.title.replace(' ', "_"));
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |store, cx| {
                let content_res = store
                    .engine
                    .tab_by_id(session_id)
                    .ok_or_else(|| {
                        analyzer_core::AnalyzerError::InspectionUnavailable("session closed".into())
                    })
                    .and_then(|tab| {
                        if dest
                            .extension()
                            .and_then(|e| e.to_str())
                            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                        {
                            export_doctor_json(&tab.session)
                        } else {
                            Ok(export_doctor_markdown(&tab.session))
                        }
                    })
                    .and_then(|txt| std::fs::write(&dest, txt).map_err(Into::into));
                let (message, is_error) = match content_res {
                    Ok(()) => (
                        format!("Saved Stream Doctor report to {}", dest.display()),
                        false,
                    ),
                    Err(err) => (format!("Report save failed: {err}"), true),
                };
                store.engine.apply_event(AppEvent::ExportFinished {
                    task_id,
                    message,
                    is_error,
                });
                cx.notify();
            });
        })
        .detach();
    }
}

fn build_render_image(state: &DecodeState, channel_view: ChannelView) -> Option<Arc<RenderImage>> {
    let decoded = match state {
        DecodeState::Ready(f) => Some(f),
        DecodeState::CorruptedBestEffort { frame, .. } => Some(frame),
        DecodeState::Undecodable { .. } => None,
    }?;
    let bgra = decoded.to_bgra(channel_view);
    let rgba_img = RgbaImage::from_raw(decoded.width, decoded.height, bgra)?;
    let img_frame = ImageFrame::new(rgba_img);
    Some(Arc::new(RenderImage::new(SmallVec::from_buf([img_frame]))))
}

fn select_thumbnail_frame_ids(session: &AnalysisSession, max_count: usize) -> Vec<FrameId> {
    let clean_video: Vec<_> = session
        .frames
        .iter()
        .filter(|f| {
            matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta) && !f.is_corrupted
        })
        .collect();
    if clean_video.len() <= max_count {
        return clean_video.into_iter().map(|f| f.id).collect();
    }

    let mut chosen: HashSet<FrameId> = clean_video
        .iter()
        .filter(|f| f.kind == FrameKind::VideoKey)
        .take(max_count)
        .map(|f| f.id)
        .collect();

    if chosen.len() < max_count {
        let deltas: Vec<_> = clean_video
            .iter()
            .filter(|f| f.kind == FrameKind::VideoDelta)
            .collect();
        let remaining = max_count - chosen.len();
        let step = (deltas.len() as f32 / remaining.max(1) as f32).max(1.0);
        let mut cursor = 0.0f32;
        while chosen.len() < max_count && (cursor as usize) < deltas.len() {
            chosen.insert(deltas[cursor as usize].id);
            cursor += step;
        }
    }

    let mut ordered: Vec<FrameId> = chosen.into_iter().collect();
    ordered.sort_by_key(|id| id.0);
    ordered
}

fn downscale_frame_bgra(
    decoded: &analyzer_decode::DecodedVideoFrame,
    max_w: u32,
    max_h: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    if decoded.width == 0 || decoded.height == 0 {
        return None;
    }
    let bgra = decoded.to_bgra(ChannelView::Rgb);
    let src = RgbaImage::from_raw(decoded.width, decoded.height, bgra)?;
    let scale = (max_w as f32 / decoded.width as f32)
        .min(max_h as f32 / decoded.height as f32)
        .min(1.0);
    let tw = ((decoded.width as f32 * scale).round() as u32).max(1);
    let th = ((decoded.height as f32 * scale).round() as u32).max(1);
    // `imageops::resize` interpolates the 4 byte lanes independently, preserving BGRA channel order.
    let resized = image::imageops::resize(&src, tw, th, FilterType::Triangle);
    Some((tw, th, resized.into_raw()))
}
