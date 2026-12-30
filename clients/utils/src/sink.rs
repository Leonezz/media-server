//! Runtime-isolated media frame sinks and client session control commands.

use std::time::Instant;

use futures::{Sink, channel::mpsc as futures_mpsc};
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio::sync::mpsc as tokio_mpsc;
use tokio_util::sync::PollSender;

use media_core::MediaFrame;

use crate::errors::ClientUtilsError;
mod driver;
#[cfg(feature = "rtp-playout")]
mod rtp;
pub use driver::{DeliveryDriver, DeliveryProgress, SessionOptions, settle_delivery};
#[cfg(feature = "rtp-playout")]
pub use rtp::{RtpPlayout, RtpPlayoutMedia, RtpPlayoutTrack, RtpSync, RtpSyncFallback};
/// Bound shared by the five protocol drivers. Acceptance and flush semantics
/// come exclusively from futures::Sink.
pub trait FrameSink:
    Sink<SequencedMediaFrame, Error: Into<ClientUtilsError>> + Send + Unpin
{
}
impl<S: Sink<SequencedMediaFrame, Error: Into<ClientUtilsError>> + Send + Unpin> FrameSink for S {}

/// Media kinds accepted for playback. Negotiation and transport fallback use
/// `None` until the active session has confirmed its selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlaybackTracks {
    pub audio: bool,
    pub video: bool,
}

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

impl AsRef<MediaFrame> for SequencedMediaFrame {
    fn as_ref(&self) -> &MediaFrame {
        &self.frame
    }
}

impl From<futures_mpsc::SendError> for ClientUtilsError {
    fn from(_: futures_mpsc::SendError) -> Self {
        Self::SinkClosed
    }
}

/// Explicitly discard the lineage envelope for a Tokio media channel.
#[derive(Debug, Clone)]
pub struct TokioMpscMediaSink(PollSender<MediaFrame>);
impl TokioMpscMediaSink {
    pub fn new(tx: tokio_mpsc::Sender<MediaFrame>) -> Self {
        Self(PollSender::new(tx))
    }
}
impl Sink<SequencedMediaFrame> for TokioMpscMediaSink {
    type Error = ClientUtilsError;
    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0
            .poll_reserve(cx)
            .map_err(|_| ClientUtilsError::SinkClosed)
    }
    fn start_send(mut self: Pin<&mut Self>, item: SequencedMediaFrame) -> Result<(), Self::Error> {
        self.0
            .send_item(item.frame)
            .map_err(|_| ClientUtilsError::SinkClosed)
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
    fn poll_close(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.close();
        Poll::Ready(Ok(()))
    }
}

pub fn frame_channel(
    buffer: usize,
) -> (
    futures_mpsc::Sender<SequencedMediaFrame>,
    futures_mpsc::Receiver<SequencedMediaFrame>,
) {
    futures_mpsc::channel(buffer)
}

/// Integration probe for clients sharing the media driver. Accept configuration
/// records, fail the first video sample's flush and reject any subsequent poll.
#[cfg(feature = "test-support")]
#[derive(Default)]
pub struct FailVideoFlush {
    video: bool,
    failed: bool,
}

#[cfg(feature = "test-support")]
impl Sink<SequencedMediaFrame> for FailVideoFlush {
    type Error = ClientUtilsError;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        assert!(!self.failed, "poll_ready after failed flush");
        Poll::Ready(Ok(()))
    }

    fn start_send(mut self: Pin<&mut Self>, item: SequencedMediaFrame) -> Result<(), Self::Error> {
        assert!(!self.failed, "start_send after failed flush");
        self.video |= matches!(item.frame, MediaFrame::Video { .. });
        Ok(())
    }

    fn poll_flush(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        assert!(!self.failed, "repeated failed flush");
        if self.video {
            self.failed = true;
            return Poll::Ready(Err(
                std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()
            ));
        }
        Poll::Ready(Ok(()))
    }
    fn poll_close(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.poll_flush(cx)
    }
}
