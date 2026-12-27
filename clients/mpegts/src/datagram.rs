//! Shared bounded TS handoff for reliable datagram transports. Transport
//! drivers retain ownership of socket progress, deadlines and shutdown.
use std::{collections::VecDeque, time::Instant};

use bytes::Bytes;
use client_utils::{
    errors::ClientUtilsResult,
    sink::{DeliveryDriver, DeliveryProgress, FrameSink, SequencedMediaFrame, settle_delivery},
    tap::{TapSequencer, WireTap},
};
use mpegts_adapter::MpegTsDemuxConfig;

use crate::{MpegTsClientResult, MpegTsTapDemuxEngine, engine::DemuxInput};

pub struct DatagramTsDelivery {
    demux: MpegTsTapDemuxEngine,
    // A single transport action can release a burst from its reorder buffer.
    chunks: VecDeque<DemuxInput<Bytes>>,
    batch: Vec<SequencedMediaFrame>,
    pending: VecDeque<(SequencedMediaFrame, bool)>,
    video_track: Option<bool>,
    // A continuation packet after a transport gap is not a new media boundary.
    awaiting_media: bool,
}

impl DatagramTsDelivery {
    pub fn new(config: MpegTsDemuxConfig) -> Self {
        Self {
            demux: MpegTsTapDemuxEngine::new(config),
            chunks: VecDeque::new(),
            batch: Vec::with_capacity(16),
            pending: VecDeque::new(),
            video_track: None,
            awaiting_media: false,
        }
    }

    pub fn demux(&self) -> &MpegTsTapDemuxEngine {
        &self.demux
    }

    pub fn push(&mut self, chunk: Bytes) {
        self.chunks.push_back(DemuxInput::Data(chunk));
    }

    /// Queue a gap after the already accepted prefix, even when the sink
    /// is blocked and the demuxer is still several datagrams behind.
    pub fn notify_discontinuity(&mut self) {
        self.chunks.push_back(DemuxInput::Discontinuity);
    }

    fn decode<S: FrameSink, T: WireTap>(
        &mut self,
        chunk: DemuxInput<Bytes>,
        delivery: &mut DeliveryDriver<S>,
        seq: &mut TapSequencer,
        tap: &mut T,
    ) -> MpegTsClientResult<()> {
        let now = Instant::now();
        let gap = matches!(chunk, DemuxInput::Discontinuity);
        let result = self.demux.advance(chunk, now, seq, tap, &mut self.batch);
        if gap {
            // Any frames decoded while closing the prefix precede the loss.
            self.awaiting_media = true;
        } else if self.awaiting_media
            && self
                .batch
                .iter()
                .any(|item| !item.frame.is_sequence_header())
        {
            self.awaiting_media = false;
        }
        if let Some(has_video) = self
            .demux
            .stream_info()
            .map(|info| info.video_codec.is_some())
            && self.video_track != Some(has_video)
        {
            self.video_track = Some(has_video);
            delivery.set_video_track(has_video);
        }
        let marks = self.demux.last_batch_after_discontinuity();
        self.pending
            .extend(self.batch.drain(..).enumerate().map(|(i, frame)| {
                (
                    frame,
                    self.video_track != Some(false) && marks.get(i).copied().unwrap_or(false),
                )
            }));
        result
    }

    fn offer<S: FrameSink>(&mut self, delivery: &mut DeliveryDriver<S>) -> ClientUtilsResult<bool> {
        while let Some((item, _)) = self.pending.front() {
            if !delivery.can_accept(item) {
                return Ok(false);
            }
            let (item, discontinuity) = self.pending.pop_front().expect("checked front");
            if discontinuity {
                delivery.require_video_keyframe();
            }
            delivery.offer(item)?;
        }
        if self.video_track != Some(false) && self.demux.has_pending_discontinuity() {
            delivery.require_video_keyframe();
        }
        Ok(true)
    }

    async fn settle_batch<S: FrameSink>(
        &mut self,
        delivery: &mut DeliveryDriver<S>,
        decoded: MpegTsClientResult<()>,
    ) -> MpegTsClientResult<bool> {
        let offered = async {
            while !self.offer(delivery)? {
                if delivery.progress().await? == DeliveryProgress::ConsumerClosed {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        .await;
        settle_delivery("datagram_ts.prefix", decoded, offered)
    }

    /// Keep the transport moving while a healthy batch waits for the sink.
    /// On a decode failure, settle that exact prefix before polling any more
    /// transport events, so a timeout or sink close cannot mask the first error.
    pub async fn pump<S: FrameSink, T: WireTap>(
        &mut self,
        delivery: &mut DeliveryDriver<S>,
        seq: &mut TapSequencer,
        tap: &mut T,
    ) -> MpegTsClientResult<bool> {
        const MAX_PENDING_CHUNKS: usize = 64;
        while self.offer(delivery)? {
            let Some(chunk) = self.chunks.pop_front() else {
                return Ok(true);
            };
            if let Err(error) = self.decode(chunk, delivery, seq, tap) {
                return self.settle_batch(delivery, Err(error)).await;
            }
        }
        Ok(self.chunks.len() < MAX_PENDING_CHUNKS)
    }

    /// Drain queued datagrams before a clean transport EOF. A timeout cannot
    /// certify the end of a lengthless PES and must not emit that partial unit.
    pub async fn finish<S: FrameSink, T: WireTap>(
        &mut self,
        delivery: &mut DeliveryDriver<S>,
        seq: &mut TapSequencer,
        tap: &mut T,
        eof: bool,
    ) -> MpegTsClientResult<()> {
        if !self.settle_batch(delivery, Ok(())).await? {
            return Ok(());
        }
        while let Some(chunk) = self.chunks.pop_front() {
            let decoded = self.decode(chunk, delivery, seq, tap);
            if !self.settle_batch(delivery, decoded).await? {
                return Ok(());
            }
        }
        if eof {
            let decoded = self.decode(DemuxInput::Eof, delivery, seq, tap);
            self.settle_batch(delivery, decoded).await?;
            if self.awaiting_media {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "MPEG-TS ended before media resumed after a transport gap",
                )
                .into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MpegTsClientError;
    use client_utils::sink::frame_channel;
    use media_core::{
        MediaFrame,
        delivery::{DeliveryPolicy, QueueLimits},
    };
    use std::time::Duration;

    #[tokio::test]
    async fn first_error_survives_backpressure_and_consumer_close() {
        let (sink, rx) = frame_channel(1);
        let mut delivery = DeliveryDriver::new(
            sink,
            DeliveryPolicy::Ordered {
                limits: QueueLimits::new(1, 4096, Duration::from_secs(1)).unwrap(),
                stall_timeout: Duration::from_secs(1),
            },
            false,
        )
        .unwrap();
        let mut input = DatagramTsDelivery::new(Default::default());
        for frame_seq in 1..=3 {
            input.pending.push_back((
                SequencedMediaFrame {
                    frame_seq,
                    received_at: Instant::now(),
                    frame: MediaFrame::Metadata {
                        timestamp_nano: frame_seq,
                        metadata: Box::default(),
                    },
                },
                false,
            ));
        }
        assert!(!input.offer(&mut delivery).unwrap());
        drop(rx);
        let first = MpegTsClientError::Io(std::io::ErrorKind::InvalidData.into());
        let error = input
            .settle_batch(&mut delivery, Err(first))
            .await
            .unwrap_err();
        assert!(
            matches!(error, MpegTsClientError::Io(e) if e.kind() == std::io::ErrorKind::InvalidData)
        );
    }
}
