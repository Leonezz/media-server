//! Runtime-isolated media frame sinks and client session control commands.

use std::time::Instant;

use futures::{SinkExt, channel::mpsc as futures_mpsc};
use tokio::sync::mpsc as tokio_mpsc;

use stream_center::gop::MediaFrame;

use crate::errors::{ClientUtilsError, ClientUtilsResult};

/// Assembled [`MediaFrame`] tagged with its session-monotonic `frame_seq` (correlating 1:1 with
/// [`crate::tap::TapQosEvent::FrameLineage::frame_seq`]) and monotonic receipt timestamp.
#[derive(Debug, Clone)]
pub struct SequencedMediaFrame {
    pub frame_seq: u64,
    pub received_at: Instant,
    pub frame: MediaFrame,
}

/// Control commands sent to a running pull/push client session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientControl {
    /// Gracefully tear down the protocol session (`TEARDOWN`, `deleteStream`, HTTP `DELETE`, etc.).
    Stop,
    /// Request an immediate video keyframe from the upstream publisher (`PLI`, MoQ resubscribe, etc.).
    RequestKeyFrame,
    /// Switch active simulcast / spatial / rendition layer (`rid` or track name).
    SelectLayer(String),
}

/// Async media consumer abstraction allowing `clients/*` to push frames into either `yam_server`'s
/// Tokio `StreamCenter` or external/desktop runtimes (`analyzer-gpui`) without coupling to one channel type.
pub trait MediaSink: Send + 'static {
    fn send_frame(
        &mut self,
        item: SequencedMediaFrame,
    ) -> impl Future<Output = ClientUtilsResult<()>> + Send;
}

/// Direct bridge into `yam_server`'s `tokio::sync::mpsc::Sender<MediaFrame>` (`StreamCenter` ingress).
#[derive(Debug, Clone)]
pub struct TokioMpscMediaSink {
    tx: tokio_mpsc::Sender<MediaFrame>,
}

impl TokioMpscMediaSink {
    pub fn new(tx: tokio_mpsc::Sender<MediaFrame>) -> Self {
        Self { tx }
    }
}

impl MediaSink for TokioMpscMediaSink {
    async fn send_frame(&mut self, item: SequencedMediaFrame) -> ClientUtilsResult<()> {
        self.tx
            .send(item.frame)
            .await
            .map_err(|_| ClientUtilsError::SinkClosed)
    }
}

/// Runtime-agnostic sink backed by `futures::channel::mpsc::Sender<SequencedMediaFrame>`,
/// suitable for waking non-Tokio executors such as GPUI desktop loops.
#[derive(Debug, Clone)]
pub struct FuturesMpscMediaSink {
    tx: futures_mpsc::Sender<SequencedMediaFrame>,
}

impl FuturesMpscMediaSink {
    pub fn channel(buffer: usize) -> (Self, futures_mpsc::Receiver<SequencedMediaFrame>) {
        let (tx, rx) = futures_mpsc::channel(buffer);
        (Self { tx }, rx)
    }
}

impl MediaSink for FuturesMpscMediaSink {
    async fn send_frame(&mut self, item: SequencedMediaFrame) -> ClientUtilsResult<()> {
        self.tx
            .send(item)
            .await
            .map_err(|_| ClientUtilsError::SinkClosed)
    }
}
