use std::time::Instant;
use stream_types::{EndpointInfo, PlaybackOptions, StreamIdentifier};

use crate::{
    delivery::{MediaSender, SubscriberRetention},
    errors::StreamCenterError,
    events::SubscriptionId,
    gop::MediaFrame,
    obs::{StreamSourceObs, play_protocol_label},
};

use codec_common::video::VideoCodecCommon;

use super::PlayProtocol;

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
    pub(crate) events: observability::EventSink,
    // Source-side removal is the acknowledgement, including source shutdown
    // before a queued unsubscribe signal could be handled.
    pub(crate) owner: crate::events::ResourceOwner,
    pub(crate) sequence: u64,
    pub(crate) negotiation: Option<crate::events::NegotiationSnapshot>,
    pub id: SubscriptionId,
    pub endpoint: EndpointInfo,
    #[cfg(any(test, feature = "test-support"))]
    pub attributes: stream_types::PublicAttributes,
    pub options: PlaybackOptions,
    pub data_sender: MediaSender,
    pub stat: PlayStat,
    pub play_protocol: PlayProtocol,
    pub layer_state: SubscriberLayerState,
}

impl SubscribeHandler {
    pub(super) fn deliver(
        &mut self,
        stream_key: &StreamIdentifier,
        frame: &MediaFrame,
        now: Instant,
    ) -> SubscriberRetention {
        // A new viewer cannot decode deltas, even if another viewer of the same
        // publication can. Evicting a cached GOP never resets a live decoder.
        if matches!(frame, MediaFrame::Video { .. })
            && !frame.is_video_key_frame()
            && !self.stat.first_key_frame_sent
        {
            return SubscriberRetention::Keep;
        }
        match self.data_sender.offer(self.sequence, &[frame], now) {
            Ok(media_core::delivery::Offer::WaitingForKeyframe) => SubscriberRetention::Keep,
            Ok(_) => {
                self.record(stream_key, frame, now, false);
                SubscriberRetention::Keep
            }
            Err(StreamCenterError::Delivery(err)) => {
                self.record(stream_key, frame, now, true);
                SubscriberRetention::Evicted(err)
            }
            Err(_) => SubscriberRetention::Disconnected,
        }
    }

    pub(super) fn record(
        &mut self,
        stream_key: &StreamIdentifier,
        frame: &MediaFrame,
        now: Instant,
        fail: bool,
    ) {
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
                        self.events,
                        Info,
                        "media",
                        "session.first_video_frame",
                        session_id = (sid).to_string(),
                        stream = (stream_key).to_string(),
                        role = "play",
                        protocol = (play_protocol_label(proto)).to_string(),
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
                        self.events,
                        Info,
                        "media",
                        "session.first_audio_frame",
                        session_id = (sid).to_string(),
                        stream = (stream_key).to_string(),
                        role = "play",
                        protocol = (play_protocol_label(proto)).to_string(),
                        elapsed_ms = ms,
                    );
                }
            }
        } else {
            stat.script_frame_send_fail_cnt += <bool as Into<u64>>::into(fail);
            stat.script_frames_sent += <bool as Into<u64>>::into(!fail);
        }
    }
}
