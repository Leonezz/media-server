use std::{collections::VecDeque, time::Duration};

use tokio_util::sync::CancellationToken;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use server_utils::auth::Grant;
use stream_center::{errors::StreamCenterError, events::Subscription, gop::MediaFrame};

pub(crate) const DEFAULT_LOOKAHEAD_MAX_FRAMES: usize = 32;
pub(crate) const DEFAULT_LOOKAHEAD_MAX_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const COMPANION_LOOKAHEAD_TIMEOUT: Duration = Duration::from_millis(200);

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

#[derive(Debug)]
pub(crate) enum InitialCodecLookaheadError {
    StreamCenter(StreamCenterError),
    EmptyEof,
    InitTimeout,
    RequestTooLarge,
    Forbidden,
    Cancelled,
}

impl From<StreamCenterError> for InitialCodecLookaheadError {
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

/// Two-phase codec lookahead for formats with an immutable track list (`moov`/`mvex`, CMAF init):
/// 1. When requested tracks are still `TrackState::Unknown` and no primary requested track codec
///    is known yet, wait up to `init_timeout` for the first requested track's codec/frame.
///    - Clean EOF (`Ok(None)`) before any requested track codec is observed returns `EmptyEof`.
///    - Expiration of `init_timeout` before any requested track codec is observed returns `InitTimeout`.
/// 2. Once at least one primary requested track codec is known, bound any remaining companion
///    `TrackState::Unknown` track wait to `companion_timeout` (capped by the initial deadline).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_initial_and_companion_codecs(
    subscription: &mut Subscription,
    want_audio: bool,
    want_video: bool,
    require_video: bool,
    audio: &mut Option<AudioCodecCommon>,
    video: &mut Option<VideoCodecCommon>,
    init_timeout: Duration,
    companion_timeout: Duration,
    max_frames: usize,
    max_bytes: usize,
    stop: Option<&CancellationToken>,
    grant: Option<&Grant>,
) -> Result<VecDeque<MediaFrame>, InitialCodecLookaheadError> {
    if grant.is_some_and(Grant::is_expired) {
        return Err(InitialCodecLookaheadError::Forbidden);
    }
    if (!want_audio && !want_video) || (require_video && !want_video) {
        return Ok(VecDeque::new());
    }

    let primary_known = |a: Option<AudioCodecCommon>, v: Option<VideoCodecCommon>| -> bool {
        if require_video {
            want_video && v.is_some()
        } else {
            (want_audio && a.is_some()) || (want_video && v.is_some())
        }
    };
    let any_unknown = |a: Option<AudioCodecCommon>, v: Option<VideoCodecCommon>| -> bool {
        (want_audio && a.is_none()) || (want_video && v.is_none())
    };

    let mut pending = VecDeque::new();
    let mut pending_bytes = 0usize;
    let now = tokio::time::Instant::now();
    let init_deadline = now.checked_add(init_timeout);
    let mut companion_deadline = primary_known(*audio, *video).then(|| {
        let dl = now.checked_add(companion_timeout);
        match (dl, init_deadline) {
            (Some(c), Some(i)) => Some(c.min(i)),
            (c, i) => c.or(i),
        }
    });

    while any_unknown(*audio, *video) {
        if pending.len() >= max_frames {
            if primary_known(*audio, *video) {
                break;
            }
            return Err(InitialCodecLookaheadError::RequestTooLarge);
        }

        let active_deadline = match companion_deadline {
            Some(dl) => dl,
            None => init_deadline,
        };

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
            match active_deadline {
                Some(dl) => tokio::time::timeout_at(dl, subscription.recv()).await,
                None => Ok(subscription.recv().await),
            }
        };
        let next = tokio::select! {
            biased;
            _ = stop_cancelled => return Err(InitialCodecLookaheadError::Cancelled),
            _ = grant_expired => return Err(InitialCodecLookaheadError::Forbidden),
            res = recv_fut => res,
        };

        let Ok(received) = next else {
            if primary_known(*audio, *video) {
                break;
            }
            return Err(InitialCodecLookaheadError::InitTimeout);
        };
        let Some(frame) = received? else {
            if primary_known(*audio, *video) {
                break;
            }
            return Err(InitialCodecLookaheadError::EmptyEof);
        };

        match &frame {
            MediaFrame::AudioConfig { config, .. } => *audio = Some(config.as_ref().into()),
            MediaFrame::Audio { frame_info, .. } => *audio = Some(frame_info.codec_id),
            MediaFrame::VideoConfig { config, .. } => *video = Some(config.as_ref().into()),
            MediaFrame::Video { frame_info, .. } => *video = Some(frame_info.codec_id),
            MediaFrame::Metadata { .. } => {}
        }
        pending_bytes += frame.retained_bytes();
        if pending_bytes > max_bytes {
            return Err(InitialCodecLookaheadError::RequestTooLarge);
        }
        pending.push_back(frame);

        if companion_deadline.is_none() && primary_known(*audio, *video) {
            let dl = tokio::time::Instant::now().checked_add(companion_timeout);
            companion_deadline = Some(match (dl, init_deadline) {
                (Some(c), Some(i)) => Some(c.min(i)),
                (c, i) => c.or(i),
            });
        }
    }

    if grant.is_some_and(Grant::is_expired) {
        return Err(InitialCodecLookaheadError::Forbidden);
    }
    Ok(pending)
}
