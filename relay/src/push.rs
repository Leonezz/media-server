use client_utils::{
    http::{DefaultHttpBackend, HttpMethod},
    sink::ClientControl,
};
use cmaf_client::client::{CmafClient, CmafClientConfig};
use media_core::MediaFrame;
use rtmp_client::client::RtmpClient;
use stream_center::{
    control::StreamControl,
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
        let (feedback, requests) = mpsc::channel(1);
        let result = drive(
            Direction::Push,
            stop,
            commands,
            self.send(rx, controls, feedback),
            feed(&mut subscription, tx, requests, attempt),
        )
        .await;
        attempt.release(result, subscription.close()).await
    }

    async fn send(
        &self,
        mut rx: mpsc::Receiver<MediaFrame>,
        mut controls: mpsc::Receiver<ClientControl>,
        feedback: mpsc::Sender<Option<String>>,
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
                let client = crate::endpoint::webrtc_client(url, Default::default());
                Box::pin(client.push_with_keyframe_notify(
                    url.as_str(),
                    rx,
                    Some(controls),
                    Some(feedback),
                ))
                .await?;
            }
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
    mut requests: mpsc::Receiver<Option<String>>,
    attempt: &mut Attempt,
) -> Result<(), RelayError> {
    let mut warned = false;
    let mut permit = None;
    loop {
        // Honor feedback even while waiting for the encoder or a slow peer.
        // Feedback never renews the media deadline or consumes a frame.
        tokio::select! {
            _ = tokio::time::sleep_until(attempt.deadline) => return Err(RelayError::MediaTimeout),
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
                // The client future owns any transport error.
                let Ok(slot) = reserved else { return Ok(()) };
                permit = Some(slot);
            }
            frame = subscription.recv(), if permit.is_some() => {
                let Some(frame) = frame? else { return Ok(()) };
                if Attempt::sample(&frame) {
                    attempt.accepted();
                }
                permit.take().expect("reserved before reading").send(frame);
            }
        }
    }
}
