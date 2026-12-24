use client_utils::{
    http::{DefaultHttpBackend, HttpMethod},
    sink::ClientControl,
};
use cmaf_client::client::{CmafClient, CmafClientConfig};
use media_core::MediaFrame;
use rtmp_client::client::RtmpClient;
use stream_center::{
    events::{SubscribeRequest, Subscription},
    stream_center::StreamCenterHandle,
    stream_source::PlayProtocol,
};
use tokio::{sync::mpsc, time::timeout_at};
use tokio_util::sync::CancellationToken;

use crate::{
    CmafMethod, Push, RelayError, SessionEnd, SessionReport,
    endpoint::Destination,
    session::{Attempt, Direction, drive},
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
            PlayProtocol::Custom(format!("relay-{}", self.protocol())),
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
        let (tx, rx) = mpsc::channel(1);
        let (commands, controls) = mpsc::channel(1);
        let result = drive(
            Direction::Push,
            stop,
            commands,
            self.send(rx, controls),
            feed(&mut subscription, tx, attempt),
        )
        .await;
        attempt.release(result, subscription.close()).await
    }

    async fn send(
        &self,
        mut rx: mpsc::Receiver<MediaFrame>,
        mut controls: mpsc::Receiver<ClientControl>,
    ) -> Result<(), RelayError> {
        match &self.remote {
            Destination::Cmaf(url, method) => {
                let ingest_method = match method {
                    CmafMethod::Post => HttpMethod::Post,
                    CmafMethod::Put => HttpMethod::Put,
                };
                CmafClient::<DefaultHttpBackend>::new(CmafClientConfig {
                    ingest_method,
                    ..Default::default()
                })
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
                    .push_target(target.target.clone(), &mut rx, Some(&mut controls))
                    .await?;
            }
        }
        Ok(())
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
