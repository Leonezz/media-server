//! Discover ANNOUNCE tracks while retaining the initial frames for RECORD.
use std::{collections::VecDeque, time::Duration};

use codec_common::{
    audio::{AudioCodecCommon, AudioConfig, OpusConfig},
    video::{VideoCodecCommon, VideoConfig, VideoFrameUnit, Vp8VideoConfig, Vp9VideoConfig},
};
use media_core::MediaFrame;
use rtp_adapter::RtpEgressTrackEngine;
use rtp_formats::{codec::vvc::VvcSendMode, errors::RtpError, payload_types::RtpVideoCodec};
use rtp_session::srtp::SrtpProfile;
use sdp_formats::session::SDPMediaType;
use tokio::{
    sync::mpsc,
    time::{Instant, timeout_at},
};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::session::{Media, MediaProgress};
use crate::{
    engine::RtspClientEngineConfig,
    errors::{RtspClientError, RtspClientResult},
    sdp::{RtspPresentationPlan, RtspPublishTracks},
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

fn check_probe_limit(frames: usize, bytes: usize) -> RtspClientResult<()> {
    if bytes > 8 * 1024 * 1024 || frames > 256 {
        return Err(RtspClientError::PublicationProbeLimit { frames, bytes });
    }
    Ok(())
}

pub(super) struct Publication<'a> {
    pub(super) keyframe_requests: Option<mpsc::Sender<Option<String>>>,
    tracks: RtspPublishTracks,
    staged: VecDeque<MediaFrame>,
    probe_deadline: Instant,
    input: &'a mut mpsc::Receiver<MediaFrame>,
}

impl Media for Publication<'_> {
    fn tracks(&self) -> Option<&RtspPublishTracks> {
        Some(&self.tracks)
    }

    async fn preflight_publish(
        &mut self,
        plan: &RtspPresentationPlan,
        config: &RtspClientEngineConfig,
    ) -> RtspClientResult<()> {
        if config.vvc_send_mode == VvcSendMode::IN_ORDER
            || !matches!(self.tracks.video, Some(VideoConfig::Vvc(_)))
        {
            return Ok(());
        }
        // A nonzero declaration promises an actual inversion. Exercise the
        // chosen track and first AU before dialing, retaining all frames for
        // RECORD under the original discovery deadline and memory budget.
        let (index, track) = plan
            .tracks
            .iter()
            .enumerate()
            .find(|(_, track)| track.media_type == SDPMediaType::Video)
            .ok_or(RtspClientError::NoSupportedMediaTracks)?;
        let protection = track
            .crypto
            .as_ref()
            .and_then(|c| SrtpProfile::from_sdes_suite(&c.suite));
        let mut sender = RtpEgressTrackEngine::from_sdp(
            config.base_local_ssrc.wrapping_add(index as u32),
            &track.rtpmap,
            track.fmtp.as_ref(),
            config.media_mtu(protection),
        )?;
        let mut bytes = 0usize;
        let mut index = 0;
        loop {
            if index == self.staged.len() {
                let Ok(Some(frame)) = timeout_at(self.probe_deadline, self.input.recv()).await
                else {
                    return Err(RtpError::VvcConfiguration(
                        "slice-first publication requires a first access unit",
                    )
                    .into());
                };
                check_probe_limit(index + 1, bytes.saturating_add(frame.retained_bytes()))?;
                self.staged.push_back(frame);
            }
            let frame = &self.staged[index];
            bytes = bytes.saturating_add(frame.retained_bytes());
            index += 1;
            if frame.is_video() {
                sender.begin_frame(frame.clone())?;
                if sender.has_pending() {
                    return Ok(());
                }
            }
        }
    }

    fn request_keyframe(&mut self) {
        if let Some(tx) = &self.keyframe_requests {
            match tx.try_send(None) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {} // An outstanding PLI is sufficient.
                Err(mpsc::error::TrySendError::Closed(_)) => self.keyframe_requests = None,
            }
        }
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
            keyframe_requests: None,
            staged: VecDeque::new(),
            probe_deadline: Instant::now() + PROBE_TIMEOUT,
            input,
        }
    }

    pub(super) async fn probe(
        frames_rx: &'a mut mpsc::Receiver<MediaFrame>,
        probe_timeout: Duration,
    ) -> RtspClientResult<Self> {
        let mut staged = VecDeque::new();
        let mut tracks = RtspPublishTracks::default();
        let mut expected_video = false;
        let mut expected_audio = false;
        let total = Instant::now() + PROBE_TIMEOUT;
        let mut deadline = total;
        let mut staged_bytes = 0usize;
        loop {
            if Instant::now() >= deadline {
                break;
            }
            let Ok(Some(frame)) = timeout_at(deadline, frames_rx.recv()).await else {
                break;
            };
            staged_bytes = staged_bytes.saturating_add(frame.retained_bytes());
            check_probe_limit(staged.len() + 1, staged_bytes)?;
            expected_video |= frame.is_video();
            expected_audio |= frame.is_audio();
            match &frame {
                MediaFrame::Metadata { metadata, .. } => {
                    // In fragmented MP4 the sample entry can identify an audio
                    // track before its first sample identifies the MPEG layer.
                    if let Some(codec) = metadata.video_codec {
                        RtpVideoCodec::try_from(codec)?;
                        expected_video = true;
                    }
                    expected_audio |= metadata.audio_codec.is_some()
                        || metadata.audio_sample_rate.is_some_and(|hz| hz > 0);
                }
                MediaFrame::VideoConfig { config, .. } => {
                    RtpVideoCodec::try_from(VideoCodecCommon::from(config.as_ref()))?;
                    if tracks.video.is_none() {
                        tracks.video = Some((**config).clone());
                    }
                }
                MediaFrame::AudioConfig { config, .. } => {
                    if tracks.audio.is_none() {
                        tracks.audio = Some((**config).clone());
                    }
                }
                MediaFrame::Video {
                    frame_info,
                    payload,
                } => {
                    rtp_adapter::video_payload_codec(frame_info.codec_id, payload)?;
                    if tracks.video.is_none() {
                        match payload {
                            VideoFrameUnit::Vvc { unit } => {
                                // An assembled AU owns its validated parameter sets,
                                // even if the source omitted a separate config frame.
                                tracks.video = Some(VideoConfig::from(unit.config().clone()));
                            }
                            VideoFrameUnit::Vp8 { .. } => {
                                tracks.video = Some(VideoConfig::Vp8(Vp8VideoConfig::default()));
                            }
                            VideoFrameUnit::Vp9 { .. } => {
                                tracks.video = Some(VideoConfig::Vp9(Vp9VideoConfig::default()));
                            }
                            _ => {}
                        }
                    }
                }
                MediaFrame::Audio {
                    frame_info,
                    payload,
                } if tracks.audio.is_none() => {
                    tracks.audio = match frame_info.codec_id {
                        AudioCodecCommon::OPUS => Some(AudioConfig::Opus(OpusConfig::default())),
                        codec @ (AudioCodecCommon::MP3 | AudioCodecCommon::AC3) => {
                            Some(AudioConfig::from_inband_frame(codec, payload.clone()).ctx(
                                RtspClientError::BuildSdp,
                                |e| {
                                    frame!(
                                        "rtsp.probe_audio",
                                        codec = codec.get_codec_name(),
                                        bytes = payload.len()
                                    )
                                    .with_reason(e.diagnostic())
                                },
                            )?)
                        }
                        _ => None,
                    };
                }
                MediaFrame::Audio { .. } => {}
            }

            staged.push_back(frame);

            if tracks.video.is_some() && tracks.audio.is_some() {
                break;
            }
            // A missing codec is unknown. Only apply the short discovery
            // window while no companion track has been positively identified.
            if (expected_video && tracks.video.is_none())
                || (expected_audio && tracks.audio.is_none())
            {
                deadline = total;
            } else if !tracks.is_empty() && deadline == total {
                deadline = Instant::now()
                    .checked_add(probe_timeout)
                    .map_or(total, |d| d.min(total));
            }
        }

        if expected_video && tracks.video.is_none() {
            return Err(RtspClientError::MissingTrackConfig { media: "video" });
        }
        if expected_audio && tracks.audio.is_none() {
            return Err(RtspClientError::MissingTrackConfig { media: "audio" });
        }
        if tracks.is_empty() {
            return Err(RtspClientError::NoSupportedMediaTracks);
        }

        Ok(Self {
            tracks,
            staged,
            probe_deadline: total,
            keyframe_requests: None,
            input: frames_rx,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::RtspClient;
    use client_utils::{errors::ClientUtilsError, sink::ClientControl};
    use tokio::time::timeout;

    fn initial_video(sample_rate: Option<u32>) -> [MediaFrame; 2] {
        [
            MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Box::new(media_core::StreamMetadata {
                    video_codec: Some(VideoCodecCommon::VP8),
                    audio_sample_rate: sample_rate,
                    ..Default::default()
                }),
            },
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
                layer_id: None,
            },
        ]
    }

    #[tokio::test(start_paused = true)]
    async fn missing_audio_codec_is_unknown_until_the_companion_window_expires() {
        let (tx, mut rx) = mpsc::channel(4);
        for f in initial_video(None) {
            tx.try_send(f).unwrap();
        }
        let wait = Duration::from_millis(60);
        let started = Instant::now();
        let publication = Publication::probe(&mut rx, wait).await.unwrap();
        assert!(started.elapsed() >= wait && started.elapsed() < Duration::from_secs(1));
        assert!(publication.tracks.video.is_some() && publication.tracks.audio.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn known_audio_without_configuration_fails_before_announce_on_eof_or_deadline() {
        for eof in [false, true] {
            let (tx, mut rx) = mpsc::channel(4);
            for f in initial_video(Some(48_000)) {
                tx.try_send(f).unwrap();
            }
            if eof {
                drop(tx);
            }
            let started = Instant::now();
            let result = Publication::probe(&mut rx, Duration::from_millis(60)).await;
            assert!(matches!(
                result,
                Err(RtspClientError::MissingTrackConfig { media: "audio" })
            ));
            assert_eq!(started.elapsed() >= Duration::from_secs(5), !eof);
        }
    }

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
            Err(RtspClientError::PublicationProbeLimit { frames: 257, .. })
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
