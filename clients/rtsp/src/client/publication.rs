//! Discover ANNOUNCE tracks while retaining the initial frames for RECORD.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, OpusConfig},
    video::{VideoCodecCommon, VideoConfig, Vp8VideoConfig, Vp9VideoConfig},
};
use media_core::MediaFrame;
use tokio::{sync::mpsc, time::timeout};

use super::session::{Media, MediaProgress};
use crate::{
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

    async fn progress(&mut self) -> RtspClientResult<MediaProgress> {
        let next = match self.staged.pop_front() {
            Some(frame) => Some(frame),
            None => self.input.recv().await,
        };
        Ok(next.map_or(MediaProgress::End, |frame| {
            MediaProgress::Frame(Box::new(frame))
        }))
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
        let total = Instant::now() + Duration::from_secs(5);
        let mut deadline = total;
        let mut staged_bytes = 0usize;
        loop {
            if Instant::now() >= deadline {
                break;
            }
            let Ok(Some(frame)) = timeout(
                deadline.saturating_duration_since(Instant::now()),
                frames_rx.recv(),
            )
            .await
            else {
                break;
            };
            staged_bytes = staged_bytes.saturating_add(frame.retained_bytes());
            if staged_bytes > 8 * 1024 * 1024 || staged.len() >= 256 {
                return Err(RtspClientError::NoSupportedMediaTracks);
            }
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
            if !tracks.is_empty() && deadline == total {
                if probe_timeout.is_zero() {
                    break;
                }
                deadline = Instant::now()
                    .checked_add(probe_timeout)
                    .map_or(total, |d| total.min(d));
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::RtspClient;
    use client_utils::{errors::ClientUtilsError, sink::ClientControl};

    #[tokio::test]
    async fn stop_interrupts_an_empty_publication_probe() {
        let (_frames, mut rx) = mpsc::channel(1);
        let (tx, mut control) = mpsc::channel(1);
        tx.send(ClientControl::Stop).await.unwrap();
        let result = timeout(
            Duration::from_millis(200),
            RtspClient::default().push("rtsp://127.0.0.1/live/empty", &mut rx, Some(&mut control)),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(RtspClientError::ClientUtils(ClientUtilsError::Cancelled))
        ));
    }

    #[tokio::test]
    async fn continuous_invalid_frames_are_bounded_before_connection() {
        let (tx, mut rx) = mpsc::channel(300);
        let frame = MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Default::default(),
        };
        for _ in 0..300 {
            tx.try_send(frame.clone()).unwrap();
        }
        let result = timeout(
            Duration::from_secs(1),
            Publication::probe(&mut rx, Duration::from_secs(2)),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(RtspClientError::NoSupportedMediaTracks)
        ));
        assert!(!rx.is_empty());
    }

    #[tokio::test]
    async fn overflowing_probe_timeout_clamps_to_total_budget_without_panicking() {
        let (tx, mut rx) = mpsc::channel(4);
        tx.send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
            layer_id: None,
        })
        .await
        .unwrap();
        drop(tx);
        let pub_tracks = Publication::probe(&mut rx, Duration::MAX).await.unwrap();
        assert!(pub_tracks.tracks.video.is_some());
    }

    #[tokio::test]
    async fn invalid_connect_timeout_fails_before_probing_frames() {
        use crate::client::RtspClientConfig;

        for bad in [Duration::ZERO, Duration::MAX] {
            let (tx, mut rx) = mpsc::channel(4);
            tx.send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
                layer_id: None,
            })
            .await
            .unwrap();
            // Keep `tx` alive so an unvalidated `Publication::probe` would consume the frame and wait.
            let client = RtspClient::new(RtspClientConfig {
                connect_timeout: bad,
                ..Default::default()
            });
            let err = timeout(
                Duration::from_millis(100),
                client.push("rtsp://127.0.0.1/live/bad-timeout", &mut rx, None),
            )
            .await
            .expect("invalid connect_timeout must fail immediately without waiting for probe")
            .unwrap_err();
            assert!(
                matches!(
                    err,
                    RtspClientError::ClientUtils(ClientUtilsError::InvalidTimeout)
                ),
                "{err:?}"
            );
            assert_eq!(rx.len(), 1, "frame must not be consumed before rejection");
        }
    }
}
