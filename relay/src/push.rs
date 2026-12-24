use media_core::MediaFrame;
use rtmp_client::client::RtmpClient;
use stream_center::{
    events::{SubscribeRequest, Subscription},
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use tokio::{sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{ResultExt, frame};

use crate::{
    Push, RelayError, SessionEnd, SessionReport,
    session::{Attempt, Claim, DRAIN, media_by},
};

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
            PlayProtocol::Custom("relay-rtmp".into()),
            self.local.clone(),
            self.playback.clone(),
        );
        request.endpoint = attempt.endpoint();
        let mut claim = Claim::Empty;
        let transfer = async {
            let subscription = if follow {
                claim
                    .acquire(center.subscribe_when_published(request, stop))
                    .await?
            } else {
                media_by(
                    attempt.deadline,
                    "subscribe",
                    claim.acquire(async { center.subscribe(request).await.map(Some) }),
                )
                .await??
            };
            let Some(subscription) = subscription else {
                return Ok(SessionEnd::Stopped);
            };
            attempt.connecting();
            attempt.bound(subscription.publication().id);
            self.transfer(subscription, attempt).await
        };
        let result = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(SessionEnd::Stopped),
            result = transfer => result,
        };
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

    async fn transfer(
        &self,
        subscription: &mut Subscription,
        attempt: &mut Attempt,
    ) -> Result<SessionEnd, RelayError> {
        let (tx, mut rx) = mpsc::channel(1);
        let client = RtmpClient::default().push_target(self.remote.clone(), &mut rx, None);
        tokio::pin!(client);
        tokio::select! {
            result = &mut client => {
                result?;
                Ok(SessionEnd::DestinationEnded)
            }
            result = feed(subscription, tx, attempt) => {
                result?;
                // The sender was dropped. Let the RTMP owner write its tail
                // and deleteStream, bounded even if the destination stalls.
                timeout(DRAIN, client).await.ctx(RelayError::DrainTimeout, |_| frame!("relay.drain",timeout_ms = DRAIN.as_millis() as u64))??;
                Ok(SessionEnd::SourceEnded)
            }
        }
    }
}

async fn feed(
    subscription: &mut Subscription,
    tx: mpsc::Sender<MediaFrame>,
    attempt: &mut Attempt,
) -> Result<(), RelayError> {
    loop {
        let permit = media_by(attempt.deadline, "client_queue", tx.reserve()).await?;
        let Ok(permit) = permit else {
            // The transport future owns the error. Its completion is joined by transfer().
            return Ok(());
        };
        let Some(frame) = media_by(attempt.deadline, "source", subscription.recv()).await?? else {
            return Ok(());
        };
        if Attempt::sample(&frame) {
            attempt.accepted();
        }
        permit.send(frame);
    }
}
