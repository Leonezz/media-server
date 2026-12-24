use client_utils::{
    http::DefaultHttpBackend,
    sink::{ClientControl, FrameSink, SequencedMediaFrame, frame_channel},
};
use futures::{StreamExt, channel::mpsc::Receiver};
use httpflv_client::client::HttpFlvClient;
use rtmp_client::client::RtmpClient;
use rtsp_client::client::RtspClient;
use stream_center::{
    control::StreamControl,
    events::{Publication, PublishRequest},
    stream_center::StreamCenterHandle,
    stream_source::PublishProtocol,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::{
    Pull, RelayError, SessionEnd, SessionReport,
    endpoint::Source,
    session::{Attempt, Claim, media_by},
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
        let result = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(SessionEnd::Stopped),
            result = self.transfer(center, &mut publication, attempt) => result,
        };
        attempt
            .release(result, publication.close(Publication::close))
            .await
    }

    async fn transfer<'a>(
        &self,
        center: &'a StreamCenterHandle,
        owner: &mut Claim<'a, Publication>,
        attempt: &mut Attempt,
    ) -> Result<SessionEnd, RelayError> {
        // futures mpsc reserves one slot per sender even at buffer size zero.
        // The sole sender belongs to the client future and drops at EOF.
        let (tx, mut frames) = frame_channel(0);
        let (feedback, controls) = mpsc::channel(1);
        let client = self.receive(tx, controls);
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
            let publication = media_by(
                attempt.deadline,
                "publish",
                owner.acquire(center.publish(request)),
            )
            .await??;
            attempt.bound(publication.id());
            let supports_feedback = matches!(self.remote, Source::Rtsp(_));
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
        tokio::try_join!(client, publish)?;
        Ok(SessionEnd::SourceEnded)
    }

    async fn receive(
        &self,
        mut sink: impl FrameSink,
        mut controls: mpsc::Receiver<ClientControl>,
    ) -> Result<(), RelayError> {
        match &self.remote {
            Source::Rtmp(target) => {
                RtmpClient::default()
                    .pull_target(target.clone(), &mut sink, None)
                    .await?;
            }
            Source::Rtsp(target) => {
                RtspClient::default()
                    .pull_target(target.clone(), &mut sink, Some(&mut controls))
                    .await?;
            }
            Source::HttpFlv(url) => {
                HttpFlvClient::<DefaultHttpBackend>::default()
                    .pull(url, &mut sink, None)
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
        media_by(attempt.deadline, "ingress", publication.send(item.frame)).await??;
        if sample {
            attempt.accepted();
        }
        let next_frame = async {
            loop {
                tokio::select! {
                    item = frames.next() => break item,
                    control = publication.recv_control(), if supports_feedback => {
                        match control {
                            Some(StreamControl::RequestKeyFrame | StreamControl::RequestLayerKeyFrame { .. }) => {
                                // One outstanding PLI covers all consumers of this layer.
                                match feedback.try_send(ClientControl::RequestKeyFrame) {
                                    Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                    Err(mpsc::error::TrySendError::Closed(_)) => supports_feedback = false,
                                }
                            }
                            None => supports_feedback = false,
                        }
                    }
                }
            }
        };
        next = media_by(attempt.deadline, "upstream", next_frame).await?;
    }
    if attempt.samples == 0 {
        return Err(RelayError::EmptySource);
    }
    Ok(())
}
