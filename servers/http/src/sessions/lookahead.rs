//! Inspect the subscription once before writing an immutable track table.
//! Discovery owns every frame it reads until the selected muxer takes over.
use std::{collections::VecDeque, time::Duration};

use thiserror::Error;
use tokio::time::Instant;
use yams_diagnostics::{Diagnostic, Reason, SourceLocation, log_failure, reason};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use mp4_adapter::track::{
    supports_audio_codec, supports_cmaf_audio_codec, supports_http_fmp4_video_codec,
};
use stream_center::{
    errors::StreamCenterError,
    events::{Subscription, TryRecvError},
    gop::MediaFrame,
};
use stream_types::PlaybackOptions;

const MAX_FRAMES: usize = 32;
const MAX_BYTES: usize = 8 * 1024 * 1024;
const COMPANION_WAIT: Duration = Duration::from_millis(200);

#[derive(Debug, Error)]
pub(crate) enum LookaheadLimit {
    #[error("initial codec probe needs {bytes} bytes (limit {limit})")]
    Bytes {
        bytes: usize,
        limit: usize,
        at: SourceLocation,
    },
    #[error("initial codec probe incomplete after {frames} frames (limit {limit})")]
    Frames {
        frames: usize,
        limit: usize,
        at: SourceLocation,
    },
}

impl Diagnostic for LookaheadLimit {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Bytes { bytes, limit, at } => {
                reason!("http.lookahead_bytes", bytes = *bytes, byte_limit = *limit)
                    .with_origin(*at)
            }
            Self::Frames { frames, limit, at } => reason!(
                "http.lookahead_frames",
                frames = *frames,
                frame_limit = *limit
            )
            .with_origin(*at),
        })
    }
}

#[derive(Debug)]
pub(super) enum LookaheadError {
    StreamCenter(StreamCenterError),
    Overflow(LookaheadLimit),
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

    fn require_capacity(&self) -> Result<(), LookaheadError> {
        if self.pending.len() >= MAX_FRAMES {
            return Err(LookaheadError::Overflow(LookaheadLimit::Frames {
                frames: self.pending.len(),
                limit: MAX_FRAMES,
                at: SourceLocation::caller(),
            }));
        }
        Ok(())
    }

    fn push(&mut self, frame: MediaFrame) -> Result<(), LookaheadError> {
        let bytes = self.bytes.saturating_add(frame.retained_bytes());
        if bytes > MAX_BYTES {
            return Err(LookaheadError::Overflow(LookaheadLimit::Bytes {
                bytes,
                limit: MAX_BYTES,
                at: SourceLocation::caller(),
            }));
        }
        self.bytes = bytes;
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
    pub check_late_video: bool,
    pub pending: VecDeque<MediaFrame>,
}

pub(super) enum Fmp4Profile {
    Continuous,
    Cmaf,
}

impl Fmp4Profile {
    fn supports_video(&self, codec: VideoCodecCommon) -> bool {
        match self {
            Self::Continuous | Self::Cmaf => supports_http_fmp4_video_codec(codec),
        }
    }

    // Keep the legacy FLV fallback, but never silently downgrade an
    // unsupported coded video track to audio alone.
    fn requires_video_track(codec: VideoCodecCommon) -> bool {
        matches!(codec, VideoCodecCommon::VVC | VideoCodecCommon::AV2)
    }

    fn rejects_video(&self, codec: VideoCodecCommon) -> bool {
        Self::requires_video_track(codec) && !self.supports_video(codec)
    }

    // A requested, valid fMP4 track excluded by the selected profile must not
    // silently turn a mixed presentation into video-only playback.
    fn rejects_audio(&self, codec: AudioCodecCommon) -> bool {
        matches!(self, Self::Cmaf)
            && supports_audio_codec(codec)
            && !supports_cmaf_audio_codec(codec)
    }

    fn check_tracks(&self, probe: &CodecLookahead) -> Result<(), InitialCodecError> {
        if (probe.want_video && probe.video.is_some_and(|codec| self.rejects_video(codec)))
            || (probe.want_audio && probe.audio.is_some_and(|codec| self.rejects_audio(codec)))
        {
            return Err(InitialCodecError::NoCompatibleTracks);
        }
        Ok(())
    }

    fn video_matches(frame: &MediaFrame, matches: impl Fn(VideoCodecCommon) -> bool) -> bool {
        match frame {
            MediaFrame::VideoConfig { config, .. } => matches(config.as_ref().into()),
            MediaFrame::Video {
                frame_info,
                payload,
            } => matches(frame_info.codec_id) || matches(payload.codec_id()),
            _ => false,
        }
    }

    // Once an audio-only initialization was selected there is no video
    // description slot, even for an otherwise supported AV2 access point.
    pub(super) fn rejects_late_video(frame: &MediaFrame) -> bool {
        Self::video_matches(frame, Self::requires_video_track)
    }

    pub(super) fn rejects_audio_frame(&self, frame: &MediaFrame) -> bool {
        match frame {
            MediaFrame::AudioConfig { config, .. } => self.rejects_audio(config.as_ref().into()),
            MediaFrame::Audio { frame_info, .. } => self.rejects_audio(frame_info.codec_id),
            _ => false,
        }
    }
}

/// Only the requested primary track can spend the entire initialization budget.
pub(super) async fn resolve_fmp4_tracks(
    subscription: &mut Subscription,
    options: &PlaybackOptions,
    profile: Fmp4Profile,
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
        && probe
            .video
            .is_none_or(|codec| profile.supports_video(codec))
        && let Err(error) = subscription.request_keyframe()
    {
        log_failure!(
            DEBUG,
            "http.fmp4.keyframe",
            &error,
            error.reason(),
            "fMP4 keyframe request was not delivered",
            subscription_id = tracing::field::display(subscription.id())
        );
    }

    tokio::pin!(interrupted);
    loop {
        profile.check_tracks(&probe)?;
        if probe.primary_known(require_video) {
            break;
        }
        probe.require_capacity().map_err(Probe)?;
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
            &mut interrupted,
        )
        .await
        .map_err(Probe)?;
    profile.check_tracks(&probe)?;
    if probe.want_video
        && probe
            .pending
            .iter()
            .any(|frame| Fmp4Profile::video_matches(frame, |codec| profile.rejects_video(codec)))
    {
        return Err(NoCompatibleTracks);
    }
    // The AV2 sequence alone only describes a maximum canvas. The first
    // real sample must reach the HTTP muxer before response headers commit.
    if probe.want_video
        && probe.video == Some(VideoCodecCommon::AV2)
        && !probe.pending.iter().any(|f| f.video_codec_id().is_some())
    {
        loop {
            probe.require_capacity().map_err(Probe)?;
            // The playlist waiter and worker share this deadline. A late
            // first sample is an initialization timeout on either path.
            let next = tokio::select! {
                biased;
                _ = &mut interrupted => return Err(Probe(LookaheadError::Interrupted)),
                _ = tokio::time::sleep_until(deadline) => return Err(InitTimeout),
                frame = subscription.recv() => frame.map_err(|e| Probe(LookaheadError::StreamCenter(e)))?,
            };
            let frame = next.ok_or(NoCompatibleTracks)?;
            let sample = frame.video_codec_id().is_some();
            probe.push(frame).map_err(Probe)?;
            if probe.video != Some(VideoCodecCommon::AV2) {
                return Err(NoCompatibleTracks);
            }
            if sample {
                break;
            }
        }
    }
    let has_audio = probe.want_audio && probe.audio.is_some_and(supports_audio_codec);
    let has_video = probe.want_video
        && probe
            .video
            .is_some_and(|codec| profile.supports_video(codec));
    options
        .negotiate(has_audio, has_video)
        .map_err(|_| NoCompatibleTracks)?;
    Ok(InitialTracks {
        has_audio,
        has_video,
        check_late_video: probe.want_video && !has_video,
        pending: probe.pending,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse};
    use codec_common::{
        FrameType,
        audio::{AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };
    use observability::ObservabilityHub;
    use server_utils::{
        auth::{
            AdmissionService, AuthCredential, AuthProtocol, AuthorizedRequest, PlayIntent,
            RequestMeta, authorize,
        },
        params::FlvMode,
    };
    use stream_center::{
        control::StreamControl,
        events::{Publication, PublishRequest, SubscribeRequest},
        stream_center::StreamCenter,
        stream_source::{PlayProtocol, PublishProtocol},
    };
    use stream_types::StreamIdentifier;
    use tokio_util::bytes::Bytes;
    use yams_diagnostics::{DiagnosticReport, find_source, testing::LogBuffer};

    use crate::{
        errors::HttpServerError,
        sessions::{
            cmaf_packager::CmafPackagerManager,
            httpflv::{
                errors::HttpFlvSessionError,
                session::{HttpFlvSession, HttpFlvSessionConfig},
            },
            httpfmp4::{errors::HttpFmp4SessionError, session::HttpFmp4Session},
        },
    };

    fn capture() -> (LogBuffer, tracing::subscriber::DefaultGuard) {
        let logs = LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        (logs, yams_diagnostics::testing::set_default!(subscriber))
    }

    async fn request(
        protocol: AuthProtocol,
        id: &StreamIdentifier,
    ) -> AuthorizedRequest<PlayIntent> {
        authorize(
            &AdmissionService::local_development(),
            RequestMeta::new(protocol, Some("127.0.0.1:1234".parse().unwrap()), None),
            PlayIntent {
                stream: id.clone(),
                options: Default::default(),
            },
            &AuthCredential::None,
        )
        .await
        .unwrap()
    }

    async fn unavailable(error: HttpServerError) {
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn replay_bytes_reach_both_http_owners_without_fabricating_center_busy() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "PRIVATE_STREAM".into()).unwrap();
        let publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();
        // Replay is independent of the smaller live delivery queue. The
        // pending video companion keeps both probes reading the audio frame.
        let frame = MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from(vec![0x41; MAX_BYTES]),
        };
        let actual = frame.retained_bytes();
        publisher.send(frame).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while handle
                .describe(&id)
                .await
                .unwrap()
                .snapshot
                .audio
                .codec()
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let flv = HttpFlvSession::new(
            HttpFlvSessionConfig {
                mode: FlvMode::Standard,
                chunk_size: 4096,
            },
            handle.clone(),
            request(AuthProtocol::HttpFlv, &id).await,
        );
        let fmp4 = HttpFmp4Session::new(
            Default::default(),
            handle.clone(),
            request(AuthProtocol::HttpFmp4, &id).await,
        );
        let (logs, _guard) = capture();
        let Err(flv) = flv.into_body_stream().await else {
            panic!("oversized FLV probe accepted")
        };
        let Err(fmp4) = fmp4.into_body_stream().await else {
            panic!("oversized fMP4 probe accepted")
        };
        assert!(matches!(flv, HttpFlvSessionError::LookaheadOverflow(_)));
        assert!(matches!(fmp4, HttpFmp4SessionError::LookaheadOverflow(_)));
        assert!(!logs.contents().contains("http.respond"));
        for error in [HttpServerError::from(flv), HttpServerError::from(fmp4)] {
            assert!(find_source::<StreamCenterError>(&error).is_none());
            assert!(matches!(find_source::<LookaheadLimit>(&error),
                Some(LookaheadLimit::Bytes { bytes, limit: MAX_BYTES, .. }) if *bytes == actual));
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "http.lookahead_bytes");
            assert!(
                report
                    .reason()
                    .unwrap()
                    .origin()
                    .unwrap()
                    .file()
                    .ends_with("lookahead.rs")
            );
            assert!(report.frames()[0].location().file().ends_with("session.rs"));
            assert!(report.to_string().contains(&format!("bytes={actual}")));
            assert!(
                report
                    .to_string()
                    .contains(&format!("byte_limit={MAX_BYTES}"))
            );
            assert!(!format!("{error} {error:?} {report}").contains("PRIVATE"));
            unavailable(error).await;
        }
        let output = logs.contents();
        let reports: Vec<_> = output
            .lines()
            .filter(|line| line.contains("http.respond"))
            .collect();
        assert_eq!(reports.len(), 2, "{output}");
        assert!(
            reports
                .iter()
                .all(|line| line.contains("http.lookahead_bytes") && !line.contains("PRIVATE"))
        );
        assert!(handle.describe(&id).await.unwrap().subscribers.is_empty());
        publisher.close().await.unwrap();
        task.abort();
    }

    async fn fill_metadata(publisher: &Publication) {
        for n in 0..MAX_FRAMES {
            publisher
                .send(MediaFrame::Metadata {
                    timestamp_nano: n as u64,
                    metadata: Box::default(),
                })
                .await
                .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cmaf_reports_the_primary_frame_limit_once_for_all_waiters() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "PRIVATE_STREAM".into()).unwrap();
        let mut publisher = handle
            .publish(PublishRequest::new(PublishProtocol::RTMP, id.clone()))
            .await
            .unwrap();
        let request = request(AuthProtocol::Hls, &id).await;
        let manager = CmafPackagerManager::default();
        let (logs, _guard) = capture();
        let packager = manager
            .get_or_start(&request, &handle, &ObservabilityHub::noop())
            .await
            .unwrap();
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(2), publisher.recv_control())
                .await
                .unwrap(),
            Some(StreamControl::RequestKeyFrame)
        ));
        fill_metadata(&publisher).await;
        let (first, second) = tokio::join!(
            packager.wait_ready(request.grant()),
            packager.wait_ready(request.grant())
        );
        let first = first.unwrap_err();
        let second = second.unwrap_err();
        let one = find_source::<LookaheadLimit>(&first).unwrap();
        let two = find_source::<LookaheadLimit>(&second).unwrap();
        assert!(std::ptr::eq(one, two));
        assert!(matches!(
            one,
            LookaheadLimit::Frames {
                frames: MAX_FRAMES,
                limit: MAX_FRAMES,
                ..
            }
        ));
        let report = DiagnosticReport::capture(&first);
        assert_eq!(report.code(), "http.lookahead_frames");
        assert!(
            report
                .reason()
                .unwrap()
                .origin()
                .unwrap()
                .file()
                .ends_with("lookahead.rs")
        );
        assert!(report.frames()[0].location().file().ends_with("worker.rs"));
        for error in [first, second] {
            unavailable(error.into()).await;
        }
        let output = logs.contents();
        let reports: Vec<_> = output
            .lines()
            .filter(|line| line.contains("http.lookahead_frames"))
            .collect();
        assert_eq!(reports.len(), 1, "{output}");
        for field in [
            "cmaf.lookahead",
            "frames=32",
            "frame_limit=32",
            packager.instance_id(),
        ] {
            assert!(reports[0].contains(field), "{output}");
        }
        assert!(!reports[0].contains("PRIVATE"));
        assert!(!output.contains("http.respond"));
        manager.shutdown_and_wait().await;
        publisher.close().await.unwrap();
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_optional_window_keeps_the_primary_and_reports_failed_feedback_safely() {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let task = tokio::spawn(async move { center.run().await.unwrap() });
        let id = StreamIdentifier::new("live".into(), "PRIVATE_STREAM".into()).unwrap();
        let mut publish = PublishRequest::new(PublishProtocol::RTMP, id.clone());
        publish.track_ids.announced_audio_codec = Some(AudioCodecCommon::AAC);
        let publisher = handle.publish(publish).await.unwrap();
        let options = PlaybackOptions::default();
        let mut subscription = handle
            .subscribe(SubscribeRequest::current(
                PlayProtocol::HTTPFMP4,
                id,
                options.clone(),
            ))
            .await
            .unwrap();
        subscription.restrict_tracks(true, false);
        fill_metadata(&publisher).await;
        let (logs, _guard) = capture();
        let tracks = resolve_fmp4_tracks(
            &mut subscription,
            &options,
            Fmp4Profile::Continuous,
            Instant::now() + Duration::from_secs(2),
            std::future::pending(),
        )
        .await
        .unwrap();
        assert!(tracks.has_audio && !tracks.has_video);
        assert_eq!(tracks.pending.len(), MAX_FRAMES);
        let output = logs.contents();
        let line = output
            .lines()
            .find(|l| l.contains("http.fmp4.keyframe"))
            .unwrap();
        assert!(line.contains("DEBUG") && line.contains("stream.track_unavailable"));
        assert!(line.contains(&subscription.id().to_string()));
        assert!(!line.contains("PRIVATE"));
        subscription.close().await.unwrap();
        publisher.close().await.unwrap();
        task.abort();
    }
}
