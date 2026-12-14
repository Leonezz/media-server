use std::{collections::VecDeque, time::Duration};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use stream_center::{errors::StreamCenterError, events::Subscription, gop::MediaFrame};
use tokio_util::sync::CancellationToken;

pub(crate) const DEFAULT_LOOKAHEAD_MAX_FRAMES: usize = 32;
pub(crate) const DEFAULT_LOOKAHEAD_MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum LookaheadError {
    StreamCenter(StreamCenterError),
    RequestTooLarge,
    Cancelled,
}

impl From<StreamCenterError> for LookaheadError {
    fn from(value: StreamCenterError) -> Self {
        Self::StreamCenter(value)
    }
}

/// Bounded initial-frame lookahead to resolve missing audio/video codecs before
/// emitting an immutable stream header (`FLV`, `moov`, CMAF init), preserving every read frame.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_codecs_lookahead(
    subscription: &mut Subscription,
    has_audio: bool,
    has_video: bool,
    audio: &mut Option<AudioCodecCommon>,
    video: &mut Option<VideoCodecCommon>,
    timeout: Duration,
    max_frames: usize,
    max_bytes: usize,
    stop: Option<&CancellationToken>,
) -> Result<VecDeque<MediaFrame>, LookaheadError> {
    let mut pending = VecDeque::new();
    let mut pending_bytes = 0usize;
    let deadline = tokio::time::Instant::now() + timeout;

    while pending.len() < max_frames
        && ((has_audio && audio.is_none()) || (has_video && video.is_none()))
    {
        let next = if let Some(tok) = stop {
            tokio::select! {
                biased;
                _ = tok.cancelled() => return Err(LookaheadError::Cancelled),
                res = tokio::time::timeout_at(deadline, subscription.recv()) => res,
            }
        } else {
            tokio::time::timeout_at(deadline, subscription.recv()).await
        };

        let Ok(received) = next else { break };
        let Some(frame) = received? else { break };
        match &frame {
            MediaFrame::AudioConfig { config, .. } => *audio = Some(config.as_ref().into()),
            MediaFrame::Audio { frame_info, .. } => *audio = Some(frame_info.codec_id),
            MediaFrame::VideoConfig { config, .. } => *video = Some(config.as_ref().into()),
            MediaFrame::Video { frame_info, .. } => *video = Some(frame_info.codec_id),
            MediaFrame::Metadata { .. } => {}
        }
        pending_bytes += frame.retained_bytes();
        if pending_bytes > max_bytes {
            return Err(LookaheadError::RequestTooLarge);
        }
        pending.push_back(frame);
    }

    Ok(pending)
}
