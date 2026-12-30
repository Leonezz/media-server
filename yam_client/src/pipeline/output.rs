//! Reserve before fan-out, then commit to every output without another await.
//! Recording workers own the byte credit until they finish processing a frame.
use std::sync::Arc;

use client_utils::errors::{ClientUtilsError, ClientUtilsResult};
use media_core::{
    MediaFrame,
    delivery::{DeliveryError, DeliveryPolicy, QueueLimits},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore, mpsc},
    time::Instant,
};

use crate::errors::ClientResult;

/// A frame channel that reserves every applicable output budget before fan-out.
#[derive(Clone)]
pub struct MediaSinkSender(Channel);

#[derive(Clone)]
enum Channel {
    Direct(mpsc::Sender<MediaFrame>),
    Recording {
        tx: mpsc::Sender<QueuedFrame>,
        bytes: Arc<Semaphore>,
        limits: QueueLimits,
    },
}

impl From<mpsc::Sender<MediaFrame>> for MediaSinkSender {
    fn from(tx: mpsc::Sender<MediaFrame>) -> Self {
        Self(Channel::Direct(tx))
    }
}

fn recording_cost(frame: &MediaFrame, limits: QueueLimits) -> ClientUtilsResult<u32> {
    let size = frame.retained_bytes();
    if size > limits.max_bytes() {
        return Err(DeliveryError::FrameTooLarge.into());
    }
    u32::try_from(size).map_err(|_| DeliveryError::FrameTooLarge.into())
}

pub(super) fn check_recording_frame(frame: &MediaFrame) -> ClientUtilsResult<()> {
    recording_cost(frame, DeliveryPolicy::ordered().limits()).map(drop)
}

impl MediaSinkSender {
    pub async fn send(&self, frame: MediaFrame) -> ClientUtilsResult<()> {
        self.reserve(&frame).await?.send(frame);
        Ok(())
    }

    pub(super) async fn closed(&self) {
        match &self.0 {
            Channel::Direct(tx) => tx.closed().await,
            Channel::Recording { tx, .. } => tx.closed().await,
        }
    }

    pub(super) async fn reserve(&self, frame: &MediaFrame) -> ClientUtilsResult<FramePermit<'_>> {
        let (tx, bytes, limits) = match &self.0 {
            Channel::Direct(tx) => {
                return tx
                    .reserve()
                    .await
                    .map(FramePermit::Direct)
                    .map_err(|_| ClientUtilsError::SinkClosed);
            }
            Channel::Recording { tx, bytes, limits } => (tx, bytes, limits),
        };
        let count = recording_cost(frame, *limits)?;
        let reserve = async {
            let credit = bytes
                .clone()
                .acquire_many_owned(count)
                .await
                .map_err(|_| ClientUtilsError::SinkClosed)?;
            let slot = tx
                .reserve()
                .await
                .map_err(|_| ClientUtilsError::SinkClosed)?;
            Ok(FramePermit::Recording(slot, credit))
        };
        tokio::select! {
            _ = tx.closed() => Err(ClientUtilsError::SinkClosed),
            result = tokio::time::timeout(limits.max_age(), reserve) => result.map_err(|_| ClientUtilsError::DeliveryTimeout)?,
        }
    }
}

pub(super) enum FramePermit<'a> {
    Direct(mpsc::Permit<'a, MediaFrame>),
    Recording(mpsc::Permit<'a, QueuedFrame>, OwnedSemaphorePermit),
}

impl FramePermit<'_> {
    pub(super) fn send(self, frame: MediaFrame) {
        match self {
            Self::Direct(slot) => slot.send(frame),
            Self::Recording(slot, credit) => slot.send(QueuedFrame {
                frame,
                queued_at: Instant::now(),
                credit,
            }),
        }
    }
}

pub(super) struct QueuedFrame {
    frame: MediaFrame,
    queued_at: Instant,
    credit: OwnedSemaphorePermit,
}

pub(super) struct RecordingFrames {
    rx: mpsc::Receiver<QueuedFrame>,
    in_flight: Option<OwnedSemaphorePermit>,
    limits: QueueLimits,
}

pub(super) fn recording_channel() -> (MediaSinkSender, RecordingFrames) {
    recording_channel_with(DeliveryPolicy::ordered().limits())
}

fn recording_channel_with(limits: QueueLimits) -> (MediaSinkSender, RecordingFrames) {
    // Keep the existing frame ceiling for small samples.
    const MAX_RECORDING_FRAMES: usize = 128;
    let (tx, rx) = mpsc::channel(limits.max_frames().min(MAX_RECORDING_FRAMES));
    (
        MediaSinkSender(Channel::Recording {
            tx,
            bytes: Arc::new(Semaphore::new(limits.max_bytes())),
            limits,
        }),
        RecordingFrames {
            rx,
            in_flight: None,
            limits,
        },
    )
}

impl RecordingFrames {
    pub(super) async fn recv(&mut self) -> Option<ClientResult<MediaFrame>> {
        self.in_flight = None;
        let item = self.rx.recv().await?;
        Some(self.accept(item))
    }

    fn accept(&mut self, item: QueuedFrame) -> ClientResult<MediaFrame> {
        if item.queued_at.elapsed() >= self.limits.max_age() {
            return Err(ClientUtilsError::Delivery(DeliveryError::Overloaded).into());
        }
        self.in_flight = Some(item.credit);
        Ok(item.frame)
    }
}

impl Iterator for RecordingFrames {
    type Item = ClientResult<MediaFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        // The previous write returned. Releasing before recv also permits
        // two consecutive frames that each use the full byte budget.
        self.in_flight = None;
        let item = self.rx.blocking_recv()?;
        Some(self.accept(item))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use crate::errors::ClientError;

    use super::*;

    fn frame(timestamp_nano: u64) -> MediaFrame {
        MediaFrame::Metadata {
            timestamp_nano,
            metadata: Default::default(),
        }
    }

    fn limits(max_bytes: usize) -> QueueLimits {
        QueueLimits::new(4, max_bytes, Duration::from_secs(5)).unwrap()
    }

    #[tokio::test]
    async fn byte_credit_survives_dequeue_and_returns_after_each_write() {
        // Even with three free slots, a second metadata frame must wait.
        let (tx, mut rx) = recording_channel_with(limits(frame(0).retained_bytes()));
        tx.send(frame(1)).await.unwrap();
        let mut second = Box::pin(tx.send(frame(2)));
        assert!(futures::poll!(&mut second).is_pending());
        let mut rx = tokio::task::spawn_blocking(move || {
            let first = rx.next().unwrap().unwrap();
            assert_eq!(first.get_decode_timestamp_ns(), 1);
            rx
        })
        .await
        .unwrap();
        assert!(futures::poll!(&mut second).is_pending());

        let read = tokio::task::spawn_blocking(move || rx.next().unwrap().unwrap());
        second.await.unwrap();
        assert_eq!(read.await.unwrap().get_decode_timestamp_ns(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelled_reservations_release_credit_and_a_stalled_worker_times_out() {
        let (tx, rx) = recording_channel_with(limits(frame(0).retained_bytes()));
        drop(tx.reserve(&frame(1)).await.unwrap());
        tx.send(frame(1)).await.unwrap();
        assert!(matches!(
            tx.send(frame(2)).await,
            Err(ClientUtilsError::DeliveryTimeout)
        ));
        let mut next = Box::pin(tx.send(frame(3)));
        assert!(futures::poll!(&mut next).is_pending());
        drop(rx);
        assert!(matches!(next.await, Err(ClientUtilsError::SinkClosed)));
    }

    #[tokio::test(start_paused = true)]
    async fn oversize_and_expired_frames_are_explicit_failures() {
        let size = frame(0).retained_bytes();
        let (tx, _rx) = recording_channel_with(limits(size - 1));
        assert!(matches!(
            tx.send(frame(0)).await,
            Err(ClientUtilsError::Delivery(DeliveryError::FrameTooLarge))
        ));
        let (tx, mut rx) = recording_channel_with(limits(size));
        tx.send(frame(1)).await.unwrap();
        tokio::time::advance(rx.limits.max_age()).await;
        let item = tokio::task::spawn_blocking(move || rx.next())
            .await
            .unwrap();
        assert!(matches!(
            item,
            Some(Err(ClientError::ClientUtils(ClientUtilsError::Delivery(
                DeliveryError::Overloaded
            ))))
        ));
    }
}
