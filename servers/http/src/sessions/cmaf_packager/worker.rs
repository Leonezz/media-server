//! Background CMAF segmenter task driver and cleanup guard.

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use tokio_util::sync::CancellationToken;

use mp4_adapter::{
    cmaf::{CmafEvent, CmafSegmenter},
    track::{supports_audio_codec, supports_video_codec},
};
use stream_center::{
    errors::StreamCenterError,
    events::{PublicationKey, SubscribeRequest},
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::{EndpointInfo, PlaybackOptions};

use crate::sessions::lookahead::{
    DEFAULT_LOOKAHEAD_MAX_BYTES, DEFAULT_LOOKAHEAD_MAX_FRAMES, LookaheadError,
    resolve_codecs_lookahead,
};

use super::{
    handle::{CmafPackagerHandle, TerminalReason},
    manager::{MAX_RETAINED_SLOT_GENERATIONS, PackagerKey, PackagerRegistry},
    obs::CmafPackagerObs,
};

const KEYFRAME_RECOVERY_PART_THRESHOLD: usize = 16;
const KEYFRAME_RECOVERY_COOLDOWN: Duration = Duration::from_secs(2);

struct PackagerLoopGuard {
    registry: Arc<RwLock<PackagerRegistry>>,
    key: PackagerKey,
    stream_key: String,
    handle: Arc<CmafPackagerHandle>,
    obs: CmafPackagerObs,
    close_reason: &'static str,
}

impl Drop for PackagerLoopGuard {
    fn drop(&mut self) {
        self.handle.set_closed();
        let mut reg = self.registry.write().unwrap_or_else(|e| e.into_inner());
        reg.remove_finished_instance(&self.key, &self.handle, MAX_RETAINED_SLOT_GENERATIONS);
        drop(reg);
        self.obs.close(&self.stream_key, self.close_reason);
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_packager_loop(
    protocol: PlayProtocol,
    key: PackagerKey,
    pub_key: PublicationKey,
    options: PlaybackOptions,
    center: StreamCenterHandle,
    obs: CmafPackagerObs,
    handle: Arc<CmafPackagerHandle>,
    registry: Arc<RwLock<PackagerRegistry>>,
    stop: CancellationToken,
) {
    let stream_key = key.0.to_string();
    let mut guard = PackagerLoopGuard {
        registry,
        key,
        stream_key,
        handle,
        obs,
        close_reason: "aborted",
    };

    let mut request = SubscribeRequest::same_publication(protocol, pub_key, options.clone());
    request.endpoint = EndpointInfo::new(Some(guard.obs.session_id().to_owned()), None);
    request.attributes = Default::default();
    let subscribe_res = tokio::select! {
        biased;
        _ = stop.cancelled() => {
            guard.handle.set_failed(TerminalReason::Closed);
            guard.close_reason = "shutdown";
            return;
        }
        res = center.subscribe(request) => res,
    };
    let mut subscription = match subscribe_res {
        Ok(sub) => sub,
        Err(err) => {
            let close_reason = match &err {
                StreamCenterError::StreamNotFound(_) | StreamCenterError::PublicationChanged => {
                    "stream_not_found"
                }
                StreamCenterError::TrackUnavailable => "track_unavailable",
                StreamCenterError::InvalidLayer(_) => "invalid_layer",
                _ => "subscribe_failed",
            };
            guard
                .handle
                .set_failed(TerminalReason::from_stream_center(err));
            guard.close_reason = close_reason;
            return;
        }
    };

    let mut has_audio = options.tracks().audio() && subscription.has_audio();
    let mut has_video = options.tracks().video() && subscription.has_video();
    let mut audio = subscription.snapshot().audio.codec();
    let mut video = subscription.snapshot().video.codec();

    if has_video
        && video.is_none_or(supports_video_codec)
        && let Err(error) = subscription.request_keyframe()
    {
        tracing::debug!(%error, "CMAF packager keyframe request was not delivered");
    }

    let mut pending = match resolve_codecs_lookahead(
        &mut subscription,
        has_audio,
        has_video,
        &mut audio,
        &mut video,
        Duration::from_millis(200),
        DEFAULT_LOOKAHEAD_MAX_FRAMES,
        DEFAULT_LOOKAHEAD_MAX_BYTES,
        Some(&stop),
        None,
    )
    .await
    {
        Ok(frames) => frames,
        Err(LookaheadError::Cancelled | LookaheadError::Forbidden) => {
            guard.handle.set_failed(TerminalReason::Closed);
            guard.close_reason = "shutdown";
            return;
        }
        Err(LookaheadError::StreamCenter(err)) => {
            guard
                .handle
                .set_failed(TerminalReason::from_stream_center(err));
            guard.close_reason = "stream_error";
            return;
        }
        Err(LookaheadError::RequestTooLarge) => {
            guard.handle.set_failed(TerminalReason::LookaheadOverflow);
            guard.close_reason = "lookahead_overflow";
            return;
        }
    };

    has_audio &= audio.is_some_and(supports_audio_codec);
    has_video &= video.is_some_and(supports_video_codec);
    if options.negotiate(has_audio, has_video).is_err() {
        guard.handle.set_failed(TerminalReason::NoCompatibleTracks);
        guard.close_reason = "no_compatible_tracks";
        return;
    }

    let mut seg_cfg = guard.handle.config().segmenter();
    seg_cfg.expect_video = has_video;
    seg_cfg.expect_audio = has_audio;

    let mut segmenter = match CmafSegmenter::new(seg_cfg) {
        Ok(s) => s,
        Err(err) => {
            guard
                .handle
                .set_failed(TerminalReason::from_mp4_adapter(err));
            guard.close_reason = "segmenter_init_failed";
            return;
        }
    };

    guard
        .obs
        .on_connected(&guard.stream_key, subscription.id(), has_video, has_audio);

    let mut last_keyframe_req = tokio::time::Instant::now();

    for frame in pending.drain(..) {
        match segmenter.push_frame(&frame) {
            Ok(events) => {
                let _ = apply_events(&guard.handle, &guard.obs, events);
            }
            Err(err) => {
                guard
                    .handle
                    .set_failed(TerminalReason::from_mp4_adapter(err));
                guard.close_reason = "mux_error";
                return;
            }
        }
    }

    guard.handle.touch();
    let idle_timeout = guard.handle.config().idle_timeout();
    let tick_period = (idle_timeout / 2).clamp(Duration::from_millis(20), Duration::from_secs(1));
    let mut idle_tick = tokio::time::interval(tick_period);
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    guard.close_reason = "eos";
    let mut keep_after_eos = false;

    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                guard.handle.set_failed(TerminalReason::Closed);
                guard.close_reason = "shutdown";
                break;
            }
            _ = idle_tick.tick() => {
                if guard.handle.last_accessed_age() >= idle_timeout {
                    guard.close_reason = "idle_timeout";
                    break;
                }
            }
            msg = subscription.recv() => {
                match msg {
                    Ok(Some(frame)) => {
                        match segmenter.push_frame(&frame) {
                            Ok(events) => {
                                let active_parts = apply_events(&guard.handle, &guard.obs, events);
                                if has_video
                                    && active_parts >= KEYFRAME_RECOVERY_PART_THRESHOLD
                                    && last_keyframe_req.elapsed() >= KEYFRAME_RECOVERY_COOLDOWN
                                {
                                    last_keyframe_req = tokio::time::Instant::now();
                                    let _ = subscription.request_keyframe();
                                }
                            }
                            Err(err) => {
                                guard
                                    .handle
                                    .set_failed(TerminalReason::from_mp4_adapter(err));
                                guard.close_reason = "mux_error";
                                break;
                            }
                        }
                    }
                    Ok(None) => {
                        match segmenter.finish() {
                            Ok(events) => {
                                let _ = apply_events(&guard.handle, &guard.obs, events);
                                let (next, has_media_output) = {
                                    let mut win = guard
                                        .handle
                                        .window()
                                        .write()
                                        .unwrap_or_else(|e| e.into_inner());
                                    win.mark_ended();
                                    let has_media = win.cursor.init_ready
                                        && (win.cursor.latest_msn.is_some()
                                            || win.cursor.latest_part.is_some());
                                    (win.cursor, has_media)
                                };
                                guard.handle.notify_cursor(next);
                                keep_after_eos = has_media_output
                                    && !guard.handle.config().eos_grace().is_zero();
                            }
                            Err(err) => {
                                guard
                                    .handle
                                    .set_failed(TerminalReason::from_mp4_adapter(err));
                                guard.close_reason = "mux_eos_error";
                            }
                        }
                        break;
                    }
                    Err(err) => {
                        guard
                            .handle
                            .set_failed(TerminalReason::from_stream_center(err));
                        guard.close_reason = "stream_error";
                        break;
                    }
                }
            }
        }
    }

    drop(subscription);

    if keep_after_eos {
        let eos_grace = guard.handle.config().eos_grace();
        tokio::select! {
            _ = stop.cancelled() => { guard.close_reason = "shutdown"; }
            _ = tokio::time::sleep(eos_grace) => {}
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
            .current_parts
            .len();
    }
    let (next, active_parts) = {
        let mut win = handle.window().write().unwrap_or_else(|e| e.into_inner());
        for ev in events {
            match ev {
                CmafEvent::Init(init) => {
                    obs.on_init_ready(init.bytes.len());
                    win.set_init(init);
                }
                CmafEvent::Part(part) => {
                    obs.on_part_produced(part.bytes.len());
                    win.push_part(part);
                }
                CmafEvent::Segment(seg) => {
                    obs.on_segment_produced();
                    win.push_segment(seg);
                }
            }
        }
        (win.cursor, win.current_parts.len())
    };
    handle.notify_cursor(next);
    active_parts
}
