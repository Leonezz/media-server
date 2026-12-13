//! Own loopback tasks through shutdown, including when the test unwinds.
use std::{fmt::Debug, time::Duration};

use stream_center::stream_center::StreamCenter;
use tokio::{task::JoinSet, time::timeout};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
pub struct ServiceTasks {
    stop: CancellationToken,
    servers: JoinSet<()>,
    center_stop: CancellationToken,
    center: JoinSet<()>,
}

impl ServiceTasks {
    pub fn new(mut center: StreamCenter) -> Self {
        let mut owner = Self::default();
        let stop = owner.center_stop.clone();
        owner
            .center
            .spawn(async move { center.run_until(stop.cancelled()).await.unwrap() });
        owner
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.stop
    }

    pub fn start<E: Debug, F: Future<Output = Result<(), E>> + Send + 'static>(
        &mut self,
        run: impl FnOnce(CancellationToken) -> F,
    ) {
        let task = run(self.cancellation().child_token());
        self.servers.spawn(async move { task.await.unwrap() });
    }

    pub async fn shutdown(mut self) {
        timeout(Duration::from_secs(5), async {
            self.stop.cancel();
            while let Some(exit) = self.servers.join_next().await {
                exit.unwrap();
            }
            // Protocol shutdown still needs the center to close publications and subscriptions.
            self.center_stop.cancel();
            while let Some(exit) = self.center.join_next().await {
                exit.unwrap();
            }
        })
        .await
        .expect("loopback service shutdown stalled");
    }
}
