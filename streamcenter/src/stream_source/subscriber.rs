use std::{collections::HashMap, time::Instant};

use codec_common::video::VideoCodecCommon;
use tokio::sync::mpsc;

use crate::{
    events::{EndpointInfo, SubscriptionId},
    gop::MediaFrame,
    obs::{StreamSourceObs, play_protocol_label},
};

use super::{PlayProtocol, StreamIdentifier};

#[derive(Debug, Clone)]
pub struct PlayStat {
    pub joined_at: Instant,
    pub video_sh_sent: bool,
    pub audio_sh_sent: bool,
    pub first_key_frame_sent: bool,
    pub first_video_ms: Option<f64>,
    pub first_audio_ms: Option<f64>,
    pub video_frames_sent: u64,
    pub audio_frames_sent: u64,
    pub script_frames_sent: u64,

    pub video_frame_send_fail_cnt: u64,
    pub audio_frame_send_fail_cnt: u64,
    pub script_frame_send_fail_cnt: u64,
}

impl Default for PlayStat {
    fn default() -> Self {
        Self {
            joined_at: Instant::now(),
            video_sh_sent: false,
            audio_sh_sent: false,
            first_key_frame_sent: false,
            first_video_ms: None,
            first_audio_ms: None,
            video_frames_sent: 0,
            audio_frames_sent: 0,
            script_frames_sent: 0,
            video_frame_send_fail_cnt: 0,
            audio_frame_send_fail_cnt: 0,
            script_frame_send_fail_cnt: 0,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct SubscriberLayerState {
    /// `None` means `auto` (prefer highest active layer); `Some(rid)` pins `rid`.
    pub preferred_layer: Option<String>,
    /// Currently forwarded Simulcast `rid` layer (`None` for single-layer streams).
    pub active_layer: Option<String>,
    /// Target Simulcast `rid` awaiting its next IDR keyframe before switching cleanly.
    pub pending_layer: Option<String>,
    /// A layer switch must stay within the encoding selected at subscription.
    pub codec: Option<VideoCodecCommon>,
    /// Completed seamless layer switches for this subscriber.
    pub switch_count: u64,
}

#[derive(Debug)]
pub(crate) struct SubscribeHandler {
    // Source-side removal is the acknowledgement, including source shutdown
    // before a queued unsubscribe signal could be handled.
    pub(crate) _on_remove: tokio_util::sync::DropGuard,
    pub(crate) negotiation: Option<crate::events::NegotiationSnapshot>,
    pub id: SubscriptionId,
    pub endpoint: EndpointInfo,
    pub context: HashMap<String, String>,
    pub parsed_context: ParsedContext,
    pub data_sender: mpsc::Sender<MediaFrame>,
    pub stat: PlayStat,
    pub play_protocol: PlayProtocol,
    pub layer_state: SubscriberLayerState,
}

#[derive(Debug, Clone)]
pub struct ParsedContext {
    // videoOnly
    pub video_only: bool,
    // audioOnly
    pub audio_only: bool,
    /// Zero requests live media only. Missing or invalid values replay one GOP.
    pub backtrack_gop_cnt: usize,
    /// Optional Simulcast `rid` requested via `?layer=<rid>` (`None` for `"auto"` or absent).
    pub preferred_layer: Option<String>,
}

impl From<&HashMap<String, String>> for ParsedContext {
    fn from(value: &HashMap<String, String>) -> Self {
        let preferred_layer = value
            .get("layer")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
            .map(str::to_owned);
        Self {
            video_only: value.contains_key("videoOnly"),
            audio_only: value.contains_key("audioOnly"),
            backtrack_gop_cnt: value
                .get("backtraceGopCnt")
                .and_then(|s| s.parse().ok())
                .unwrap_or(1),
            preferred_layer,
        }
    }
}

impl SubscribeHandler {
    pub(super) fn deliver(
        &mut self,
        stream_key: &StreamIdentifier,
        frame: &MediaFrame,
        now: Instant,
    ) -> bool {
        // A new viewer cannot decode deltas, even if another viewer of the same
        // publication can. Evicting a cached GOP never resets a live decoder.
        if matches!(frame, MediaFrame::Video { .. })
            && !frame.is_video_key_frame()
            && !self.stat.first_key_frame_sent
        {
            return true;
        }
        let fail = self.data_sender.try_send(frame.clone()).is_err();
        if !fail {
            self.stat.first_key_frame_sent |= frame.is_video_key_frame();
            self.stat.video_sh_sent |= frame.is_video() && frame.is_sequence_header();
            self.stat.audio_sh_sent |= frame.is_audio() && frame.is_sequence_header();
        }
        let stat = &mut self.stat;
        let ep = &self.endpoint;
        let proto = &self.play_protocol;
        if fail {
            StreamSourceObs::on_subscriber_send_fail();
        }
        if frame.is_video() {
            stat.video_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
            stat.video_frames_sent += <bool as Into<u64>>::into(!fail);
            if !fail && !frame.is_sequence_header() && stat.first_video_ms.is_none() {
                let ms =
                    (now.saturating_duration_since(stat.joined_at).as_secs_f64() * 1000.0 * 10.0)
                        .round()
                        / 10.0;
                stat.first_video_ms = Some(ms);
                if let Some(ref sid) = ep.session_id {
                    observability::obs_event!(
                        info,
                        node = %sid,
                        stream = %stream_key,
                        domain = "media",
                        kind = "session.first_video_frame",
                        role = "play",
                        protocol = %play_protocol_label(proto),
                        elapsed_ms = ms,
                        keyframe = frame.is_video_key_frame(),
                    );
                }
            }
        } else if frame.is_audio() {
            stat.audio_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
            stat.audio_frames_sent += <bool as Into<u64>>::into(!fail);
            if !fail && !frame.is_sequence_header() && stat.first_audio_ms.is_none() {
                let ms =
                    (now.saturating_duration_since(stat.joined_at).as_secs_f64() * 1000.0 * 10.0)
                        .round()
                        / 10.0;
                stat.first_audio_ms = Some(ms);
                if let Some(ref sid) = ep.session_id {
                    observability::obs_event!(
                        info,
                        node = %sid,
                        stream = %stream_key,
                        domain = "media",
                        kind = "session.first_audio_frame",
                        role = "play",
                        protocol = %play_protocol_label(proto),
                        elapsed_ms = ms,
                    );
                }
            }
        } else {
            stat.script_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
            stat.script_frames_sent += <bool as Into<u64>>::into(!fail);
        }

        !fail
    }
}
