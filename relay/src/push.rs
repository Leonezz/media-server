use media_core::MediaFrame;
use rtmp_client::client::RtmpClient;
use stream_center::{
    events::{SubscribeRequest, Subscription},
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use tokio::{
    sync::mpsc,
    time::{timeout, timeout_at},
};
use tokio_util::sync::CancellationToken;

use crate::{
    Push, RelayError, SessionEnd, SessionReport,
    session::{Attempt, DRAIN},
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
        let subscribe = async {
            if follow {
                Ok::<_, RelayError>(center.subscribe_when_published(request).await?)
            } else {
                Ok(timeout_at(attempt.deadline, center.subscribe(request))
                    .await
                    .map_err(|_| RelayError::MediaTimeout)??)
            }
        };
        let mut subscription = tokio::select! {
            biased;
            _ = stop.cancelled() => return Ok(attempt.finish(SessionEnd::Stopped)),
            result = subscribe => result?,
        };
        attempt.connecting();
        attempt.bound(subscription.publication().id);
        let result = tokio::select! {
            biased;
            _ = stop.cancelled() => Ok(SessionEnd::Stopped),
            result = self.transfer(&mut subscription, attempt) => result,
        };
        attempt.release(result, subscription.close()).await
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
                timeout(DRAIN, client).await.map_err(|_| RelayError::DrainTimeout)??;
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
        let permit = timeout_at(attempt.deadline, tx.reserve())
            .await
            .map_err(|_| RelayError::MediaTimeout)?;
        let Ok(permit) = permit else {
            // The transport future owns the error. Its completion is joined by transfer().
            return Ok(());
        };
        let Some(frame) = timeout_at(attempt.deadline, subscription.recv())
            .await
            .map_err(|_| RelayError::MediaTimeout)??
        else {
            return Ok(());
        };
        if Attempt::sample(&frame) {
            attempt.accepted();
        }
        permit.send(frame);
    }
}
