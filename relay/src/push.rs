use client_utils::{
    http::{DefaultHttpBackend, HttpMethod},
    sink::ClientControl,
};
use cmaf_client::client::{CmafClient, CmafClientConfig};
use media_core::MediaFrame;
use rtmp_client::client::RtmpClient;
use stream_center::{
    control::StreamControl,
    events::{PrimaryCodecs, SubscribeRequest, Subscription},
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use stream_types::TrackSelection;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    CmafMethod, Direction, Push, RelayError, SessionEnd, SessionReport,
    endpoint::Destination,
    session::{Attempt, Claim, drive, media_by},
};

// A missing codec alone cannot distinguish an absent track from an unknown
// one. Capture both facts from the subscription bound to this attempt.
struct SourceTracks {
    codecs: PrimaryCodecs,
    has_video: bool,
    has_audio: bool,
}

impl Push {
    /// Subscribe before dialing. Each call has exactly one destination.
    pub async fn run(
        &self,
        center: &StreamCenterHandle,
        stop: CancellationToken,
    ) -> Result<SessionReport, RelayError> {
        self.run_once(center, &stop, &mut Attempt::new(), false)
            .await
    }

    pub(crate) async fn run_once(
        &self,
        center: &StreamCenterHandle,
        stop: &CancellationToken,
        attempt: &mut Attempt,
        follow: bool,
    ) -> Result<SessionReport, RelayError> {
        let mut request = SubscribeRequest::current(
            PlayProtocol::Relay(attempt.session(self.protocol())),
            self.local.clone(),
            self.playback.clone(),
        );
        request.endpoint = attempt.endpoint();
        let mut claim = Claim::Empty;
        let transfer = async {
            // The claim remains live after cancellation. Once bound, the client
            // driver handles stop itself so it can finish protocol teardown.
            let bind = async {
                if follow {
                    Ok::<_, RelayError>(
                        claim
                            .acquire(center.subscribe_when_published(request, stop))
                            .await?,
                    )
                } else {
                    Ok(media_by(
                        attempt.deadline,
                        "subscribe",
                        claim.acquire(async { center.subscribe(request).await.map(Some) }),
                    )
                    .await??)
                }
            };
            let subscription = tokio::select! {
                biased;
                _ = stop.cancelled() => return Ok(SessionEnd::Stopped),
                result = bind => result?,
            };
            let Some(subscription) = subscription else {
                return Ok(SessionEnd::Stopped);
            };
            attempt.connecting();
            attempt.bound(subscription.publication().id, None);
            // Probe-driven clients must not interpret an empty generation as
            // incompatible media. RTMP needs only the stream name to start.
            let initial = if matches!(
                self.remote,
                Destination::Rtsp(_) | Destination::Cmaf(..) | Destination::Whip(_)
            ) {
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => return Ok(SessionEnd::Stopped),
                    ready = media_by(attempt.deadline, "source_start", first_media(subscription, &self.remote)) => {
                        let Some(input) = ready?? else { return Ok(SessionEnd::SourceEnded) };
                        Some(input)
                    }
                }
            } else {
                None
            };
            let (tx, rx) = mpsc::channel(1);
            let (commands, controls) = mpsc::channel(1);
            let (feedback, requests) = mpsc::channel(1);
            drive(
                Direction::Push,
                attempt.id,
                stop,
                commands,
                self.send(
                    rx,
                    controls,
                    feedback,
                    SourceTracks {
                        codecs: subscription.snapshot().primary_codecs(),
                        has_video: subscription.has_video(),
                        has_audio: subscription.has_audio(),
                    },
                ),
                feed(subscription, initial, self, tx, requests, attempt),
            )
            .await
        };
        let result = transfer.await;
        attempt
            .release(
                result,
                claim.close(|subscription| async move {
                    match subscription {
                        Some(owner) => owner.close().await,
                        None => Ok(()), // cancelled while waiting for the source
                    }
                }),
            )
            .await
    }

    async fn send(
        &self,
        mut rx: mpsc::Receiver<MediaFrame>,
        mut controls: mpsc::Receiver<ClientControl>,
        feedback: mpsc::Sender<Option<String>>,
        source: SourceTracks,
    ) -> Result<(), RelayError> {
        match &self.remote {
            Destination::Moq(endpoint) => {
                let client = endpoint.client();
                Box::pin(client.push_target(
                    endpoint.target.clone(),
                    rx,
                    Some(controls),
                    Some(feedback),
                ))
                .await?;
            }
            Destination::Whip(url) => {
                let client = crate::endpoint::webrtc_client(Default::default());
                let tracks = self.playback.tracks();
                let probe = webrtc_client::client::WhipProbe {
                    audio: source.codecs.audio.filter(|_| tracks.audio()),
                    video: source.codecs.video.filter(|_| tracks.video()),
                    keyframe_request_tx: Some(feedback),
                    ..Default::default()
                };
                Box::pin(client.push_with_probe(url.as_str(), rx, Some(controls), probe)).await?;
            }
            Destination::Cmaf(url, method) => {
                let ingest_method = match method {
                    CmafMethod::Post => HttpMethod::Post,
                    CmafMethod::Put => HttpMethod::Put,
                };
                let mut config = CmafClientConfig {
                    ingest_method,
                    ..Default::default()
                };
                // Keep waiting for unknown companion tracks, but never for a
                // track excluded by playback or by an exhaustive source init.
                let tracks = self.playback.tracks();
                config.mux.expect_video = tracks.video() && source.has_video;
                config.mux.expect_audio = tracks.audio() && source.has_audio;
                CmafClient::<DefaultHttpBackend>::new(config)
                    .push(url, &mut rx, Some(&mut controls))
                    .await?;
            }
            Destination::Rtmp(target) => {
                RtmpClient::default()
                    .push_target(target.clone(), &mut rx, Some(&mut controls))
                    .await?;
            }
            Destination::Rtsp(target) => {
                target
                    .client()
                    .push_target(
                        target.target.clone(),
                        &mut rx,
                        Some(&mut controls),
                        Some(feedback),
                    )
                    .await?;
            }
            Destination::Srt(target) => {
                let mut push = srt_client::SrtPushSession::connect(
                    target.clone(),
                    srt_client::SrtClientConfig::default(),
                )
                .await?;
                loop {
                    tokio::select! {
                        cmd = controls.recv() => {
                            if matches!(cmd, Some(ClientControl::Stop) | None) {
                                break;
                            }
                        }
                        maybe = rx.recv() => {
                            let Some(frame) = maybe else { break; };
                            push.send_frame(&frame).await?;
                        }
                        ready = push.wait_io() => {
                            ready?;
                            push.drain_incoming().await?;
                        }
                    }
                }
                push.finish().await?;
            }
            Destination::Rist(target) => {
                let mut push = rist_client::RistPushSession::connect(
                    target.clone(),
                    rist_client::RistClientConfig::default(),
                )
                .await?;
                loop {
                    tokio::select! {
                        cmd = controls.recv() => {
                            if matches!(cmd, Some(ClientControl::Stop) | None) {
                                break;
                            }
                        }
                        maybe = rx.recv() => {
                            let Some(frame) = maybe else { break; };
                            push.send_frame(&frame).await?;
                        }
                        ready = push.wait_io() => {
                            ready?;
                            push.drain_incoming().await?;
                        }
                    }
                }
                push.finish().await?;
            }
        }
        Ok(())
    }
}

// One snapshot of each header and the first sample, bounded independently
// of how often an idle source refreshes metadata or decoder configuration.
struct InitialMedia {
    metadata: Option<MediaFrame>,
    video: Option<MediaFrame>,
    audio: Option<MediaFrame>,
    sample: MediaFrame,
}

impl InitialMedia {
    fn frames(self) -> impl Iterator<Item = MediaFrame> {
        [self.metadata, self.video, self.audio, Some(self.sample)]
            .into_iter()
            .flatten()
    }
}

async fn first_media(
    subscription: &mut Subscription,
    destination: &Destination,
) -> Result<Option<InitialMedia>, RelayError> {
    let (mut metadata, mut video, mut audio) = (None, None, None);
    while let Some(frame) = subscription.recv().await? {
        match frame {
            MediaFrame::Metadata { .. } => metadata = Some(frame),
            MediaFrame::VideoConfig { .. } => video = Some(frame),
            MediaFrame::AudioConfig { .. } => audio = Some(frame),
            // Without a sample entry the CMAF muxer would ignore this input,
            // turning a short-lived publication into a zero-byte HTTP upload.
            MediaFrame::Video { .. }
                if matches!(destination, Destination::Cmaf(..))
                    && (!frame.is_video_key_frame()
                        || video
                            .as_ref()
                            .is_none_or(|v| v.video_layer() != frame.video_layer())) =>
            {
                continue;
            }
            MediaFrame::Audio { .. }
                if matches!(destination, Destination::Cmaf(..)) && audio.is_none() =>
            {
                continue;
            }
            sample @ (MediaFrame::Video { .. } | MediaFrame::Audio { .. }) => {
                return Ok(Some(InitialMedia {
                    metadata,
                    video,
                    audio,
                    sample,
                }));
            }
        }
    }
    Ok(None)
}

// Center metadata describes the entire publication, including unselected
// tracks. Advertising one here would make an automatic probe wait for it.
fn select_metadata(frame: &mut MediaFrame, tracks: TrackSelection) {
    if let MediaFrame::Metadata { metadata, .. } = frame {
        if !tracks.audio() {
            metadata.audio_codec = None;
            metadata.audio_sample_rate = None;
            metadata.audio_channels = None;
            metadata.audio_sample_size = None;
            metadata.audio_data_rate = None;
        }
        if !tracks.video() {
            metadata.video_codec = None;
            metadata.width = None;
            metadata.height = None;
            metadata.frame_rate = None;
            metadata.video_data_rate = None;
        }
    }
}

async fn feed(
    subscription: &mut Subscription,
    initial: Option<InitialMedia>,
    push: &Push,
    tx: mpsc::Sender<MediaFrame>,
    mut requests: mpsc::Receiver<Option<String>>,
    attempt: &mut Attempt,
) -> Result<(), RelayError> {
    let mut initial = initial.into_iter().flat_map(InitialMedia::frames);
    let mut warned = false;
    loop {
        // A feedback request never renews the deadline or consumes a frame.
        // Reserve capacity first, even when the publisher is idle.
        let next = async {
            let mut permit = None;
            loop {
                tokio::select! {
                    Some(rid) = requests.recv() => {
                        let control = match rid {
                            None => StreamControl::RequestKeyFrame,
                            Some(layer_id) => StreamControl::RequestLayerKeyFrame { layer_id },
                        };
                        if let Err(error) = subscription.try_control(control) && !warned {
                            yams_diagnostics::log_failure!(
                                DEBUG, "relay.keyframe", &error, error.reason(),
                                "source did not accept keyframe feedback",
                                session_id = tracing::field::display(attempt.id)
                            );
                            warned = true;
                        }
                    }
                    reserved = tx.reserve(), if permit.is_none() => {
                        // The transport future owns any client failure.
                        let Ok(slot) = reserved else { return Ok(None) };
                        if let Some(frame) = initial.next() {
                            return Ok(Some((slot,frame)));
                        }
                        permit = Some(slot);
                    }
                    frame = subscription.recv(), if permit.is_some() => {
                        return Ok::<_,RelayError>(frame?.map(|f| (permit.expect("reserved before reading"),f)));
                    }
                }
            }
        };
        let Some((permit, mut frame)) = media_by(attempt.deadline, "source", next).await?? else {
            return Ok(());
        };
        if Attempt::sample(&frame) {
            attempt.accepted();
        }
        select_metadata(&mut frame, push.playback.tracks());
        if matches!(push.remote, Destination::Cmaf(..)) && frame.video_layer().is_some() {
            // The center has already selected one video track, including
            // keyframe-gated switches. The muxer must not pin the first RID.
            // A changed sample entry still requires a new upload and init.
            frame = frame.with_video_layer(None);
        }
        permit.send(frame);
    }
}
