use std::{collections::VecDeque, time::Duration};

use tokio_util::sync::CancellationToken;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use server_utils::auth::Grant;
use stream_center::{errors::StreamCenterError, events::Subscription, gop::MediaFrame};

pub(crate) const DEFAULT_LOOKAHEAD_MAX_FRAMES: usize = 32;
pub(crate) const DEFAULT_LOOKAHEAD_MAX_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum LookaheadError {
    StreamCenter(StreamCenterError),
    RequestTooLarge,
    Forbidden,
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
    grant: Option<&Grant>,
) -> Result<VecDeque<MediaFrame>, LookaheadError> {
    if grant.is_some_and(Grant::is_expired) {
        return Err(LookaheadError::Forbidden);
    }
    let mut pending = VecDeque::new();
    let mut pending_bytes = 0usize;
    let deadline = tokio::time::Instant::now().checked_add(timeout);

    while pending.len() < max_frames
        && ((has_audio && audio.is_none()) || (has_video && video.is_none()))
    {
        let stop_cancelled = async {
            match stop {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let grant_expired = async {
            match grant {
                Some(g) => g.expired().await,
                None => std::future::pending().await,
            }
        };
        let recv_fut = async {
            match deadline {
                Some(dl) => tokio::time::timeout_at(dl, subscription.recv()).await,
                None => Ok(subscription.recv().await),
            }
        };
        let next = tokio::select! {
            biased;
            _ = stop_cancelled => return Err(LookaheadError::Cancelled),
            _ = grant_expired => return Err(LookaheadError::Forbidden),
            res = recv_fut => res,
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

    if grant.is_some_and(Grant::is_expired) {
        return Err(LookaheadError::Forbidden);
    }
    Ok(pending)
}
