//! Discover ANNOUNCE tracks while retaining the initial frames for RECORD.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use client_utils::tap::WireTap;
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, OpusConfig},
    video::{VideoCodecCommon, VideoConfig, Vp8VideoConfig, Vp9VideoConfig},
};
use media_core::MediaFrame;
use tokio::{sync::mpsc, time::timeout};

use super::session::Media;
use crate::{
    engine::RtspClientEngine,
    errors::{RtspClientError, RtspClientResult},
    sdp::RtspPublishTracks,
};

pub(super) struct Publication<'a> {
    tracks: RtspPublishTracks,
    staged: VecDeque<MediaFrame>,
    input: &'a mut mpsc::Receiver<MediaFrame>,
}

impl Media for Publication<'_> {
    fn tracks(&self) -> Option<&RtspPublishTracks> {
        Some(&self.tracks)
    }

    fn start_recording<T: WireTap>(
        &mut self,
        engine: &mut RtspClientEngine,
        tap: &mut T,
    ) -> RtspClientResult<()> {
        let now = Instant::now();
        for frame in self.staged.drain(..) {
            engine.push_media_frame(now, frame, tap)?;
        }
        Ok(())
    }

    async fn next_frame(&mut self) -> Option<MediaFrame> {
        self.input.recv().await
    }
}

impl<'a> Publication<'a> {
    pub(super) fn new(
        input: &'a mut mpsc::Receiver<MediaFrame>,
        tracks: RtspPublishTracks,
    ) -> Self {
        Self {
            tracks,
            staged: VecDeque::new(),
            input,
        }
    }

    pub(super) async fn probe(
        frames_rx: &'a mut mpsc::Receiver<MediaFrame>,
        probe_timeout: Duration,
    ) -> RtspClientResult<Self> {
        let mut staged = VecDeque::new();
        let mut tracks = RtspPublishTracks::default();
        let mut expected_video: Option<bool> = None;
        let mut expected_audio: Option<bool> = None;
        let mut probe_deadline: Option<Instant> = None;

        loop {
            let recv_fut = async {
                match probe_deadline {
                    Some(dl) => timeout(
                        dl.saturating_duration_since(Instant::now()),
                        frames_rx.recv(),
                    )
                    .await
                    .ok(),
                    None => Some(frames_rx.recv().await),
                }
            };

            let Some(maybe_frame) = recv_fut.await else {
                break;
            };
            let Some(frame) = maybe_frame else {
                break;
            };

            match &frame {
                MediaFrame::Metadata { metadata, .. } => {
                    expected_video = Some(metadata.video_codec.is_some());
                    expected_audio = Some(metadata.audio_codec.is_some());
                }
                MediaFrame::VideoConfig { config, .. } => {
                    if tracks.video.is_none() {
                        tracks.video = Some((**config).clone());
                    }
                }
                MediaFrame::AudioConfig { config, .. } => {
                    if tracks.audio.is_none() {
                        tracks.audio = Some((**config).clone());
                    }
                }
                MediaFrame::Video { frame_info, .. } => {
                    if tracks.video.is_none() {
                        match frame_info.codec_id {
                            VideoCodecCommon::VP8 => {
                                tracks.video = Some(VideoConfig::Vp8(Vp8VideoConfig::default()));
                            }
                            VideoCodecCommon::VP9 => {
                                tracks.video = Some(VideoConfig::Vp9(Vp9VideoConfig::default()));
                            }
                            _ => {}
                        }
                    }
                }
                MediaFrame::Audio { frame_info, .. } => {
                    if tracks.audio.is_none() && frame_info.codec_id == AudioCodecCommon::OPUS {
                        tracks.audio = Some(AudioConfig::Opus(OpusConfig::default()));
                    }
                }
            }

            staged.push_back(frame);

            if tracks.video.is_some() && tracks.audio.is_some() {
                break;
            }
            let video_satisfied =
                expected_video.is_some_and(|want| !want || tracks.video.is_some());
            let audio_satisfied =
                expected_audio.is_some_and(|want| !want || tracks.audio.is_some());
            if video_satisfied && audio_satisfied && !tracks.is_empty() {
                break;
            }
            if !tracks.is_empty() && probe_deadline.is_none() {
                if probe_timeout.is_zero() {
                    break;
                }
                probe_deadline = Some(Instant::now() + probe_timeout);
            }
        }

        if tracks.is_empty() {
            return Err(RtspClientError::NoSupportedMediaTracks);
        }

        Ok(Self {
            tracks,
            staged,
            input: frames_rx,
        })
    }
}
