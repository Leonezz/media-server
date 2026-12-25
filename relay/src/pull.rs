use client_utils::{
    http::DefaultHttpBackend,
    sink::{ClientControl, FrameSink, SequencedMediaFrame, frame_channel},
};
use dash_client::client::DashClient;
use futures::{StreamExt, channel::mpsc::Receiver};
use hls_client::client::HlsClient;
use httpflv_client::client::HttpFlvClient;
use httpfmp4_client::client::HttpFmp4Client;
use rtmp_client::client::RtmpClient;
use stream_center::{
    control::StreamControl,
    errors::StreamCenterError,
    events::{Publication, PublishRequest},
    stream_center::StreamCenterHandle,
    stream_source::PublishProtocol,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    Direction, Pull, RelayError, SessionEnd, SessionReport,
    endpoint::Source,
    session::{Attempt, Claim, drive, media_by},
};

impl Pull {
    /// Open one upstream playback session. Only a successful first delivery
    /// can claim the local name. Wait for release before returning.
    pub async fn run(
        &self,
        center: &StreamCenterHandle,
        stop: CancellationToken,
    ) -> Result<SessionReport, RelayError> {
        self.run_once(center, &stop, &mut Attempt::new()).await
    }

    pub(crate) async fn run_once(
        &self,
        center: &StreamCenterHandle,
        stop: &CancellationToken,
        attempt: &mut Attempt,
    ) -> Result<SessionReport, RelayError> {
        attempt.connecting();
        let mut publication = Claim::Empty;
        let result = self.transfer(center, &mut publication, attempt, stop).await;
        attempt
            .release(result, publication.close(Publication::close))
            .await
    }

    async fn transfer<'a>(
        &self,
        center: &'a StreamCenterHandle,
        owner: &mut Claim<'a, Publication>,
        attempt: &mut Attempt,
        stop: &CancellationToken,
    ) -> Result<SessionEnd, RelayError> {
        // futures mpsc reserves one slot per sender even at buffer size zero.
        // The sole sender belongs to the client future and drops at EOF.
        let (tx, mut frames) = frame_channel(0);
        let (commands, controls) = mpsc::channel(2);
        let feedback = commands.clone();
        let client = self.receive(tx, controls);
        let session_id = attempt.id;
        let publish = async {
            let Some(first) = media_by(attempt.deadline, "first_frame", frames.next()).await?
            else {
                return Err(RelayError::EmptySource);
            };
            let mut request = PublishRequest::new(
                PublishProtocol::Custom(format!("relay-{}", self.protocol().as_str())),
                self.local.clone(),
            );
            request.endpoint = attempt.endpoint();
            attempt.claiming();
            let publication = media_by(
                attempt.deadline,
                "publish",
                owner.acquire(center.publish(request)),
            )
            .await??;
            attempt.bound(publication.id());
            let supports_feedback = matches!(
                self.remote,
                Source::Rtsp(_) | Source::Whep(..) | Source::Moq(_)
            );
            if !supports_feedback {
                publication.ignore_control();
            }
            forward(
                first,
                &mut frames,
                publication,
                attempt,
                feedback,
                supports_feedback,
            )
            .await
        };
        drive(Direction::Pull, session_id, stop, commands, client, publish).await
    }

    async fn receive(
        &self,
        mut sink: impl FrameSink,
        mut controls: mpsc::Receiver<ClientControl>,
    ) -> Result<(), RelayError> {
        match &self.remote {
            Source::Rtmp(target) => {
                RtmpClient::default()
                    .pull_target(target.clone(), &mut sink, Some(&mut controls))
                    .await?;
            }
            Source::Rtsp(target) => {
                target
                    .client()
                    .pull_target(target.target.clone(), &mut sink, Some(&mut controls))
                    .await?;
            }
            Source::Moq(endpoint) => {
                let client = endpoint.client();
                Box::pin(client.pull_target(endpoint.target.clone(), sink, Some(controls))).await?;
            }
            Source::Whep(url, mode) => {
                let client = crate::endpoint::webrtc_client(url, *mode);
                Box::pin(client.pull_into_sink(url.as_str(), &mut sink, Some(controls))).await?;
            }
            Source::HttpFlv(url) => {
                HttpFlvClient::<DefaultHttpBackend>::default()
                    .pull(url, &mut sink, Some(&mut controls))
                    .await?;
            }
            Source::HttpFmp4(url) => {
                HttpFmp4Client::<DefaultHttpBackend>::default()
                    .pull(url, &mut sink, Some(&mut controls))
                    .await?;
            }
            Source::Hls(url) => {
                HlsClient::<DefaultHttpBackend>::default()
                    .pull(url, &mut sink, Some(&mut controls))
                    .await?;
            }
            Source::Dash(url) => {
                DashClient::<DefaultHttpBackend>::default()
                    .pull(url, &mut sink, Some(&mut controls))
                    .await?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FirstSample {
    Missing,
    Queued,
    Confirmed,
}

async fn forward(
    first: SequencedMediaFrame,
    frames: &mut Receiver<SequencedMediaFrame>,
    publication: &mut Publication,
    attempt: &mut Attempt,
    feedback: mpsc::Sender<ClientControl>,
    mut supports_feedback: bool,
) -> Result<(), RelayError> {
    let mut next = Some(first);
    let mut codecs = publication.observe_codecs();
    let mut first_audio = FirstSample::Missing;
    let mut first_key = FirstSample::Missing;
    while let Some(item) = next {
        let sample = Attempt::sample(&item.frame);
        let audio = item.frame.is_audio();
        let key = item.frame.is_video_key_frame();
        media_by(attempt.deadline, "ingress", publication.send(item.frame)).await??;
        if sample {
            attempt.accepted();
            if audio && first_audio == FirstSample::Missing {
                first_audio = FirstSample::Queued;
            }
            if key && first_key == FirstSample::Missing {
                first_key = FirstSample::Queued;
            }
        }
        let next_frame = async {
            loop {
                // Keep driving the sender and feedback while the center
                // applies the first samples. No watch reads in steady state.
                let audio = first_audio == FirstSample::Queued;
                let video = first_key == FirstSample::Queued;
                tokio::select! {
                    item = frames.next() => break Ok::<_, StreamCenterError>(item),
                    observed = codecs.wait_for(|c| (audio && c.audio.is_some()) || (video && c.video.is_some())), if audio || video => {
                        let observed = observed.ok_or(StreamCenterError::Closed)?;
                        let confirmed_audio = audio && observed.audio.is_some();
                        let confirmed_key = video && observed.video.is_some();
                        if confirmed_audio { first_audio = FirstSample::Confirmed; }
                        if confirmed_key { first_key = FirstSample::Confirmed; }
                        attempt.confirm_tracks(confirmed_audio, confirmed_key);
                    }
                    control = publication.recv_control(), if supports_feedback => {
                        match control {
                            Some(StreamControl::RequestKeyFrame | StreamControl::RequestLayerKeyFrame { .. }) => {
                                // Coalesce feedback and keep a reserved slot for Stop.
                                if feedback.capacity() > 1 && feedback.try_send(ClientControl::RequestKeyFrame).is_err() {
                                    supports_feedback = false;
                                }
                            }
                            None => supports_feedback = false,
                        }
                    }
                }
            }
        };
        next = media_by(attempt.deadline, "upstream", next_frame).await??;
    }
    if attempt.samples == 0 {
        return Err(RelayError::EmptySource);
    }
    Ok(())
}
