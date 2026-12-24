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
use tokio::{sync::mpsc, time::timeout_at};
use tokio_util::sync::CancellationToken;

use crate::{Pull, RelayError, SessionEnd, SessionReport, endpoint::Source, session::Attempt};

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
        let result = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(SessionEnd::Stopped),
            result = self.transfer(center, &mut publication, attempt) => result,
        };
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
    ) -> Result<SessionEnd, RelayError> {
        // futures mpsc reserves one slot per sender even at buffer size zero.
        // The sole sender belongs to the client future and drops at EOF.
        let (tx, mut frames) = frame_channel(0);
        let (feedback, controls) = mpsc::channel(1);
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
                            // One outstanding PLI covers all waiting consumers of this single layer.
                            match feedback.try_send(ClientControl::RequestKeyFrame) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => supports_feedback = false,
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
