//! Background CMAF segmenter task driver and cleanup guard.

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use mp4_adapter::cmaf::{CmafEvent, CmafSegmenter};
use mp4_formats::{boxes::EventMessageBox, header::FullBoxHeader};
use observability::ObservabilityHub;
use server_utils::playback::{Playback, SourceLease};
use stream_center::{
    errors::StreamCenterError, events::SubscribeRequest, stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::{EndpointInfo, PlaybackOptions, TrackSelection};

use crate::sessions::{
    lookahead::{
        Fmp4Profile, InitialCodecError, InitialTracks, LookaheadError, resolve_fmp4_tracks,
    },
    vod::{VodArchiveManager, VodRecordingWriter},
};

use super::{
    handle::{CmafPackagerHandle, PackagerExit, TerminalReason},
    obs::CmafPackagerObs,
    registry::{ManagedPackager, PackagerRegistry},
};

const KEYFRAME_RECOVERY_PART_THRESHOLD: usize = 16;
const KEYFRAME_RECOVERY_COOLDOWN: Duration = Duration::from_secs(2);

struct PackagerLoopGuard {
    registry: Arc<RwLock<PackagerRegistry>>,
    entry: Arc<ManagedPackager>,
    obs: CmafPackagerObs,
    exit: PackagerExit,
}

impl Drop for PackagerLoopGuard {
    fn drop(&mut self) {
        let cursor = self.entry.handle.set_closed();
        let mut reg = self.registry.write().unwrap_or_else(|e| e.into_inner());
        reg.remove_finished_instance(&self.entry.key, &self.entry.handle);
        drop(reg);
        self.obs.close(cursor, self.exit, &self.entry.archive);
    }
}

pub(super) struct PackagerInputs {
    pub(super) playback: Playback,
    pub(super) source: Option<Arc<SourceLease>>,
    pub(super) vod_archive: Option<Arc<VodArchiveManager>>,
}

pub(super) async fn run_packager_loop(
    entry: Arc<ManagedPackager>,
    options: PlaybackOptions,
    center: StreamCenterHandle,
    hub: ObservabilityHub,
    registry: Arc<RwLock<PackagerRegistry>>,
    inputs: PackagerInputs,
) {
    let PackagerInputs {
        playback,
        source,
        vod_archive,
    } = inputs;
    let obs = CmafPackagerObs::register(&hub, &entry.handle, &entry.publication, &options);
    drop(hub);
    let mut guard = PackagerLoopGuard {
        registry,
        entry,
        obs,
        exit: PackagerExit::Failed("aborted"),
    };
    let handle = &guard.entry.handle;
    let stop = &guard.entry.stop;
    let mut request = SubscribeRequest::same_publication(
        PlayProtocol::CmafPackager,
        guard.entry.publication.clone(),
        options.clone(),
    );
    request.endpoint = EndpointInfo::new(Some(handle.instance_id().to_owned()), None);
    let subscribe_res = tokio::select! {
        biased;
        _ = stop.cancelled() => {
            handle.set_failed(TerminalReason::Closed);
            guard.exit = PackagerExit::Closed("shutdown");
            return;
        }
        res = tokio::time::timeout(
            crate::sessions::STREAM_CENTER_CONTROL_TIMEOUT,
            playback.register(&center, request),
        ) => res,
    };
    drop(playback);
    let mut subscription = match subscribe_res {
        Ok(Ok(sub)) => sub,
        Ok(Err(err)) => {
            let close_reason = match &err {
                StreamCenterError::StreamNotFound(_) | StreamCenterError::PublicationChanged => {
                    "stream_not_found"
                }
                StreamCenterError::TrackUnavailable => "track_unavailable",
                StreamCenterError::InvalidLayer(_) => "invalid_layer",
                _ => "subscribe_failed",
            };
            handle.set_failed(TerminalReason::from_stream_center(err, "subscribe"));
            guard.exit = PackagerExit::Failed(close_reason);
            return;
        }
        Err(elapsed) => {
            handle.set_failed(TerminalReason::from_subscribe_timeout(elapsed));
            guard.exit = PackagerExit::Failed("subscribe_timeout");
            return;
        }
    };

    guard.obs.on_subscribed(&subscription);
    let idle_timeout = handle.config().idle_timeout();
    let init_deadline = handle.init_deadline();
    let idle_deadline = tokio::time::Instant::now() + idle_timeout;
    let InitialTracks {
        has_audio,
        has_video,
        check_late_video,
        pending,
    } = match resolve_fmp4_tracks(
        &mut subscription,
        &options,
        Fmp4Profile::Cmaf,
        init_deadline.min(idle_deadline),
        stop.cancelled(),
    )
    .await
    {
        Ok(tracks) if !stop.is_cancelled() => tracks,
        Ok(_) | Err(InitialCodecError::Probe(LookaheadError::Interrupted)) => {
            handle.set_failed(TerminalReason::Closed);
            guard.exit = PackagerExit::Closed("shutdown");
            return;
        }
        Err(InitialCodecError::EmptyEof) => {
            handle.set_failed(TerminalReason::StreamNotFound);
            guard.exit = PackagerExit::Failed("stream_not_found");
            return;
        }
        Err(InitialCodecError::InitTimeout) => {
            handle.set_failed(TerminalReason::InitTimeout);
            guard.exit = PackagerExit::Failed(if idle_deadline < init_deadline {
                "idle_timeout"
            } else {
                "init_timeout"
            });
            return;
        }
        Err(InitialCodecError::Probe(LookaheadError::StreamCenter(err))) => {
            handle.set_failed(TerminalReason::from_stream_center(err, "lookahead"));
            guard.exit = PackagerExit::Failed("stream_error");
            return;
        }
        Err(InitialCodecError::Probe(LookaheadError::Overflow(limit))) => {
            handle.set_failed(TerminalReason::from_lookahead(limit));
            guard.exit = PackagerExit::Failed("lookahead_overflow");
            return;
        }
        Err(InitialCodecError::NoCompatibleTracks) => {
            handle.set_failed(TerminalReason::NoCompatibleTracks);
            guard.exit = PackagerExit::Failed("no_compatible_tracks");
            return;
        }
    };

    let mut seg_cfg = handle.config().segmenter();
    seg_cfg.expect_video = has_video;
    seg_cfg.expect_audio = has_audio;

    let mut segmenter =
        match CmafSegmenter::new(seg_cfg).and_then(|s| match handle.config().cenc() {
            Some(cenc) => s.with_cenc(cenc.clone()),
            None => Ok(s),
        }) {
            Ok(s) => s,
            Err(err) => {
                handle.set_failed(TerminalReason::from_mp4_adapter(err, "initialize"));
                guard.exit = PackagerExit::Failed("segmenter_init_failed");
                return;
            }
        };

    let mut vod_recorder = if let Some(manager) = vod_archive.filter(|v| {
        v.config().record_live_cmaf()
            && options.preferred_layer().is_none()
            && options.tracks() == TrackSelection::Auto
    }) {
        match manager
            .begin_recording(&guard.entry.publication.stream_id)
            .await
        {
            Ok(writer) => Some(LiveVodRecorder {
                stream: guard.entry.publication.stream_id.clone(),
                writer,
                init_bytes: None,
                codecs: None,
                mime_type: "video/mp4",
                key_uri: handle.config().key_uri().map(str::to_owned),
                disabled: false,
            }),
            Err(err) => {
                tracing::warn!(
                    operation = "vod.begin",
                    app = guard.entry.publication.stream_id.app(),
                    stream = guard.entry.publication.stream_id.stream_name(),
                    error_kind = ?err.kind(),
                    "VOD recording disabled for this stream"
                );
                None
            }
        }
    } else {
        None
    };

    guard.obs.on_connected(has_video, has_audio);

    // Once the companion wait expires, the muxer ignores the missing track.
    // Still reject a late profile conflict if the viewer requested it.
    let check_late_audio = !has_audio && options.tracks().audio();
    let mut last_keyframe_req = tokio::time::Instant::now();

    for frame in pending {
        if handle_timed_metadata(handle, &mut segmenter, &frame) {
            continue;
        }
        match segmenter.push_frame(&frame) {
            Ok(events) => {
                if let Some(rec) = vod_recorder.as_mut() {
                    rec.observe(&events).await;
                }
                let _ = apply_events(handle, &guard.obs, events);
            }
            Err(err) => {
                handle.set_failed(TerminalReason::from_mp4_adapter(err, "lookahead"));
                guard.exit = PackagerExit::Failed("mux_error");
                return;
            }
        }
    }

    handle.touch();
    let tick_period = (idle_timeout / 2).clamp(Duration::from_millis(20), Duration::from_secs(1));
    let mut idle_tick = tokio::time::interval(tick_period);
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut keep_after_eos = false;

    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                handle.set_failed(TerminalReason::Closed);
                guard.exit = PackagerExit::Closed("shutdown");
                break;
            }
            _ = idle_tick.tick() => {
                if handle.last_accessed_age() >= idle_timeout {
                    guard.exit = PackagerExit::Closed("idle_timeout");
                    break;
                }
            }
            msg = subscription.recv() => {
                match msg {
                    Ok(Some(frame)) if (check_late_video && Fmp4Profile::rejects_video_frame(&frame))
                        || (check_late_audio && Fmp4Profile::Cmaf.rejects_audio_frame(&frame)) => {
                        handle.set_failed(TerminalReason::NoCompatibleTracks);
                        guard.exit = PackagerExit::Failed("no_compatible_tracks");
                        break;
                    }
                    Ok(Some(frame)) => {
                        if handle_timed_metadata(handle, &mut segmenter, &frame) {
                            continue;
                        }
                        match segmenter.push_frame(&frame) {
                            Ok(events) => {
                                if let Some(rec) = vod_recorder.as_mut() {
                                    rec.observe(&events).await;
                                }
                                let active_parts = apply_events(handle, &guard.obs, events);
                                if has_video
                                    && active_parts >= KEYFRAME_RECOVERY_PART_THRESHOLD
                                    && last_keyframe_req.elapsed() >= KEYFRAME_RECOVERY_COOLDOWN
                                {
                                    last_keyframe_req = tokio::time::Instant::now();
                                    if let Err(error) = subscription.request_keyframe() {
                                        yams_diagnostics::log_failure!(DEBUG, "cmaf.request_keyframe", &error,
                                            error.reason(), "CMAF keyframe request was not delivered",
                                            instance_id = handle.instance_id(), active_parts = active_parts);
                                    }
                                }
                            }
                            Err(err) => {
                                handle.set_failed(TerminalReason::from_mp4_adapter(err, "live"));
                                guard.exit = PackagerExit::Failed("mux_error");
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        match segmenter.finish() {
                            Ok(events) => {
                                let (update, next, has_media_output) = {
                                    let mut win = handle
                                        .window()
                                        .write()
                                        .unwrap_or_else(|e| e.into_inner());
                                    let update = (!events.is_empty())
                                        .then(|| win.apply(events.clone()));
                                    win.mark_ended();
                                    (update, win.cursor, win.cursor.media_ready())
                                };
                                if let Some(update) = &update {
                                    guard.obs.on_output(update);
                                }
                                guard.exit = PackagerExit::Closed("eos");
                                guard.obs.on_ended(next);
                                // Notify live EOS before flushing/finalizing the VOD archive on disk.
                                handle.notify_cursor(next);
                                if let Some(mut rec) = vod_recorder.take() {
                                    rec.observe(&events).await;
                                    rec.finalize().await;
                                }
                                keep_after_eos = has_media_output
                                    && !handle.config().eos_grace().is_zero();
                            }
                            Err(err) => {
                                handle.set_failed(TerminalReason::from_mp4_adapter(err, "eof"));
                                guard.exit = PackagerExit::Failed("mux_eos_error");
                            }
                        }
                        break;
                    }
                    Err(err) => {
                        handle.set_failed(TerminalReason::from_stream_center(err, "receive"));
                        guard.exit = PackagerExit::Failed("stream_error");
                        break;
                    }
                }
            }
        }
    }

    drop(subscription);
    // Cached segments can outlive the worker's need for live media.
    drop(source);

    if keep_after_eos {
        let eos_grace = handle.config().eos_grace();
        tokio::select! {
            _ = stop.cancelled() => { guard.exit = PackagerExit::Closed("shutdown"); }
            _ = tokio::time::sleep(eos_grace) => {}
        }
    }
}

fn handle_timed_metadata(
    handle: &CmafPackagerHandle,
    segmenter: &mut CmafSegmenter,
    frame: &stream_center::gop::MediaFrame,
) -> bool {
    let stream_center::gop::MediaFrame::Metadata {
        timestamp_nano,
        metadata,
    } = frame
    else {
        return false;
    };
    if metadata.timed_event.is_none() && metadata.subtitle.is_none() {
        return false;
    }
    if let Some(ref ev) = metadata.timed_event {
        let emsg = EventMessageBox {
            full_header: FullBoxHeader::new(1, 0),
            scheme_id_uri: ev.scheme_id_uri.clone(),
            value: ev.value.clone(),
            timescale: 1_000,
            presentation_time: *timestamp_nano / 1_000_000,
            event_duration: ev.duration_ns.map_or(u32::MAX, |ns| {
                (ns / 1_000_000).min(u64::from(u32::MAX)) as u32
            }),
            id: ev.id,
            message_data: ev.message_data.clone(),
        };
        segmenter.queue_emsg(emsg);
        handle
            .window()
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .record_scte35_event(*timestamp_nano, ev);
    }
    if let Some(ref sub) = metadata.subtitle {
        handle
            .window()
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .record_subtitle(*timestamp_nano, sub);
    }
    true
}

struct LiveVodRecorder {
    stream: stream_types::StreamIdentifier,
    writer: VodRecordingWriter,
    init_bytes: Option<tokio_util::bytes::Bytes>,
    codecs: Option<String>,
    mime_type: &'static str,
    key_uri: Option<String>,
    disabled: bool,
}

impl LiveVodRecorder {
    async fn observe(&mut self, events: &[CmafEvent]) {
        if self.disabled {
            return;
        }
        for event in events {
            match event {
                CmafEvent::Init(init) => {
                    self.init_bytes = Some(init.bytes.clone());
                    self.codecs = init.codecs_attr();
                    self.mime_type = if init.has_video {
                        "video/mp4"
                    } else {
                        "audio/mp4"
                    };
                }
                CmafEvent::Segment(seg) => {
                    if let Err(err) = self
                        .writer
                        .append_segment(
                            seg.start_ns,
                            seg.duration_ns,
                            seg.independent,
                            &seg.archive_bytes,
                        )
                        .await
                    {
                        tracing::warn!(
                            operation = "vod.append",
                            app = self.stream.app(),
                            stream = self.stream.stream_name(),
                            error_kind = ?err.kind(),
                            "stopping live-to-VOD recording after write failure"
                        );
                        self.disabled = true;
                        return;
                    }
                }
                CmafEvent::Part(_) => {}
            }
        }
    }

    async fn finalize(self) {
        if self.disabled || !self.writer.has_segments() {
            return;
        }
        let Some(init) = self.init_bytes else {
            return;
        };
        if let Err(err) = self
            .writer
            .finalize(
                &init,
                self.codecs.as_deref(),
                self.mime_type,
                self.key_uri.as_deref(),
            )
            .await
        {
            tracing::warn!(
                operation = "vod.finalize",
                app = self.stream.app(),
                stream = self.stream.stream_name(),
                error_kind = ?err.kind(),
                "failed to finalize live-to-VOD archive"
            );
        }
    }
}

fn apply_events(
    handle: &CmafPackagerHandle,
    obs: &CmafPackagerObs,
    events: Vec<CmafEvent>,
) -> usize {
    if events.is_empty() {
        return handle
            .window()
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .active_part_count();
    }
    let update = handle
        .window()
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .apply(events);
    obs.on_output(&update);
    handle.notify_cursor(update.cursor);
    update.active_parts
}
