//! Inspect the subscription once before writing an immutable track table.
//! Discovery owns every frame it reads until the selected muxer takes over.
use std::{collections::VecDeque, time::Duration};

use tokio::time::Instant;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use mp4_adapter::track::{supports_audio_codec, supports_video_codec};
use stream_center::{
    errors::StreamCenterError,
    events::{Subscription, TryRecvError},
    gop::MediaFrame,
};
use stream_types::PlaybackOptions;

const MAX_FRAMES: usize = 32;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const COMPANION_WAIT: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub(super) enum LookaheadError {
    StreamCenter(StreamCenterError),
    RequestTooLarge,
    Interrupted,
}

#[derive(Debug)]
pub(super) enum InitialCodecError {
    Probe(LookaheadError),
    EmptyEof,
    InitTimeout,
    NoCompatibleTracks,
}

pub(super) struct CodecLookahead {
    pub want_audio: bool,
    pub want_video: bool,
    pub audio: Option<AudioCodecCommon>,
    pub video: Option<VideoCodecCommon>,
    pub pending: VecDeque<MediaFrame>,
    bytes: usize,
}

impl CodecLookahead {
    pub fn new(subscription: &Subscription, options: &PlaybackOptions) -> Self {
        Self {
            want_audio: options.tracks().audio() && subscription.has_audio(),
            want_video: options.tracks().video() && subscription.has_video(),
            audio: subscription.snapshot().audio.codec(),
            video: subscription.snapshot().video.codec(),
            pending: VecDeque::new(),
            bytes: 0,
        }
    }

    fn unresolved(&self) -> bool {
        (self.want_audio && self.audio.is_none()) || (self.want_video && self.video.is_none())
    }

    fn primary_known(&self, require_video: bool) -> bool {
        (self.want_video && self.video.is_some())
            || (!require_video && self.want_audio && self.audio.is_some())
    }

    fn push(&mut self, frame: MediaFrame) -> Result<(), LookaheadError> {
        self.bytes = self.bytes.saturating_add(frame.retained_bytes());
        if self.bytes > MAX_BYTES {
            return Err(LookaheadError::RequestTooLarge);
        }
        match &frame {
            MediaFrame::AudioConfig { config, .. } => self.audio = Some(config.as_ref().into()),
            MediaFrame::Audio { frame_info, .. } => self.audio = Some(frame_info.codec_id),
            MediaFrame::VideoConfig { config, .. } => self.video = Some(config.as_ref().into()),
            MediaFrame::Video { frame_info, .. } => self.video = Some(frame_info.codec_id),
            MediaFrame::Metadata { .. } => {}
        }
        self.pending.push_back(frame);
        Ok(())
    }

    /// Standard FLV and the optional MP4 companion use a best-effort window.
    /// Without a window, still consume already queued tracks before committing.
    pub async fn complete(
        &mut self,
        subscription: &mut Subscription,
        until: Option<Instant>,
        interrupted: impl Future<Output = ()>,
    ) -> Result<(), LookaheadError> {
        tokio::pin!(interrupted);
        while self.pending.len() < MAX_FRAMES && self.unresolved() {
            let next = match until {
                Some(deadline) => tokio::select! {
                    biased;
                    _ = &mut interrupted => return Err(LookaheadError::Interrupted),
                    _ = tokio::time::sleep_until(deadline) => break,
                    frame = subscription.recv() => frame.map_err(LookaheadError::StreamCenter)?,
                },
                None => match subscription.try_recv() {
                    Ok(frame) => frame,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Failed(err)) => {
                        return Err(LookaheadError::StreamCenter(err));
                    }
                },
            };
            let Some(frame) = next else { break };
            self.push(frame)?;
        }
        Ok(())
    }
}

pub(super) struct InitialTracks {
    pub has_audio: bool,
    pub has_video: bool,
    pub pending: VecDeque<MediaFrame>,
}

/// CMAF and continuous fMP4 select the same tracks for the same publication.
/// Only the requested primary track can spend the entire initialization budget.
pub(super) async fn resolve_fmp4_tracks(
    subscription: &mut Subscription,
    options: &PlaybackOptions,
    deadline: Instant,
    interrupted: impl Future<Output = ()>,
) -> Result<InitialTracks, InitialCodecError> {
    use InitialCodecError::*;

    let mut probe = CodecLookahead::new(subscription, options);
    let require_video = options.preferred_layer().is_some();
    if (!probe.want_audio && !probe.want_video) || (require_video && !probe.want_video) {
        return Err(NoCompatibleTracks);
    }
    if probe.want_video
        && probe.video.is_none_or(supports_video_codec)
        && let Err(error) = subscription.request_keyframe()
    {
        tracing::debug!(%error, "fMP4 keyframe request was not delivered");
    }

    tokio::pin!(interrupted);
    while !probe.primary_known(require_video) {
        if probe.pending.len() == MAX_FRAMES {
            return Err(Probe(LookaheadError::RequestTooLarge));
        }
        let next = tokio::select! {
            biased;
            _ = &mut interrupted => return Err(Probe(LookaheadError::Interrupted)),
            _ = tokio::time::sleep_until(deadline) => return Err(InitTimeout),
            frame = subscription.recv() => frame.map_err(|e| Probe(LookaheadError::StreamCenter(e)))?,
        };
        probe.push(next.ok_or(EmptyEof)?).map_err(Probe)?;
    }

    // A clipped optional wait would race the playlist reader's timeout. If
    // there isn't a whole window left, use queued frames without blocking.
    let companion = Instant::now() + COMPANION_WAIT;
    probe
        .complete(
            subscription,
            (companion < deadline).then_some(companion),
            interrupted,
        )
        .await
        .map_err(Probe)?;
    let has_audio = probe.want_audio && probe.audio.is_some_and(supports_audio_codec);
    let has_video = probe.want_video && probe.video.is_some_and(supports_video_codec);
    options
        .negotiate(has_audio, has_video)
        .map_err(|_| NoCompatibleTracks)?;
    Ok(InitialTracks {
        has_audio,
        has_video,
        pending: probe.pending,
    })
}
