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
    events::{Publication, PublishRequest},
    stream_center::StreamCenterHandle,
    stream_source::PublishProtocol,
};
use tokio::{sync::mpsc, time::timeout_at};
use tokio_util::sync::CancellationToken;

use crate::{
    Pull, RelayError, SessionEnd, SessionReport,
    endpoint::Source,
    session::{Attempt, Direction, drive},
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
        let mut publication = None;
        let result = self.transfer(center, &mut publication, attempt, stop).await;
        match publication {
            Some(owner) => attempt.release(result, owner.close()).await,
            None => result.map(|end| attempt.finish(end)),
        }
    }

    async fn transfer(
        &self,
        center: &StreamCenterHandle,
        owner: &mut Option<Publication>,
        attempt: &mut Attempt,
        stop: &CancellationToken,
    ) -> Result<SessionEnd, RelayError> {
        // futures mpsc reserves one slot per sender even at buffer size zero.
        // The sole sender belongs to the client future and drops at EOF.
        let (tx, mut frames) = frame_channel(0);
        let (commands, controls) = mpsc::channel(2);
        let feedback = commands.clone();
        let client = self.receive(tx, controls);
        let publish = async {
            let Some(first) = timeout_at(attempt.deadline, frames.next())
                .await
                .map_err(|_| RelayError::MediaTimeout)?
            else {
                return Err(RelayError::EmptySource);
            };
            let mut request = PublishRequest::new(
                PublishProtocol::Custom(format!("relay-{}", self.protocol())),
                self.local.clone(),
            );
            request.endpoint = attempt.endpoint();
            let publication = owner.insert(
                timeout_at(attempt.deadline, center.publish(request))
                    .await
                    .map_err(|_| RelayError::MediaTimeout)??,
            );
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
        drive(Direction::Pull, stop, commands, client, publish).await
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

async fn forward(
    first: SequencedMediaFrame,
    frames: &mut Receiver<SequencedMediaFrame>,
    publication: &mut Publication,
    attempt: &mut Attempt,
    feedback: mpsc::Sender<ClientControl>,
    mut supports_feedback: bool,
) -> Result<(), RelayError> {
    let mut next = Some(first);
    while let Some(item) = next {
        let sample = Attempt::sample(&item.frame);
        timeout_at(attempt.deadline, publication.send(item.frame))
            .await
            .map_err(|_| RelayError::MediaTimeout)??;
        if sample {
            attempt.accepted();
        }
        next = loop {
            tokio::select! {
                _ = tokio::time::sleep_until(attempt.deadline) => return Err(RelayError::MediaTimeout),
                item = frames.next() => break item,
                control = publication.recv_control(), if supports_feedback => {
                    match control {
                        Some(StreamControl::RequestKeyFrame | StreamControl::RequestLayerKeyFrame { .. }) => {
                            // Coalesce requests and leave a second slot for Stop.
                            if feedback.capacity() > 1 {
                                match feedback.try_send(ClientControl::RequestKeyFrame) {
                                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                    Err(mpsc::error::TrySendError::Closed(_)) => supports_feedback = false,
                                }
                            }
                        }
                        None => supports_feedback = false,
                    }
                }
            }
        };
    }
    if attempt.samples == 0 {
        return Err(RelayError::EmptySource);
    }
    Ok(())
}
