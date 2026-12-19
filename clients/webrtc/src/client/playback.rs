//! WHEP uses the shared delivery queue. The session remains responsible for PLI
//! and protocol shutdown while the sink's in-flight write stays pinned.
use super::session::{Media, MediaAction};
use crate::{engine::WebRtcClientEvent, errors::WebRtcClientResult};
use client_utils::{
    errors::ClientUtilsResult,
    sink::{DeliveryDriver, DeliveryProgress, FrameSink, SessionOptions},
};

pub(super) fn new<'a, S: FrameSink>(
    sink: &'a mut S,
    session: &SessionOptions,
    video: bool,
) -> WebRtcClientResult<impl Media + 'a> {
    Ok(DeliveryDriver::new(sink, session.delivery, video)?)
}

impl<S: FrameSink> Media for DeliveryDriver<S> {
    fn on_media_established(&mut self, session: &webrtc_proto::negotiate::ClientNegotiatedSession) {
        self.set_video_track(session.video.is_some());
    }

    fn on_event(&mut self, event: WebRtcClientEvent) -> WebRtcClientResult<()> {
        if let WebRtcClientEvent::MediaFrame(frame) = event {
            self.offer(*frame)?;
        }
        Ok(())
    }
    async fn drive_media(&mut self) -> WebRtcClientResult<MediaAction> {
        Ok(match self.progress().await? {
            DeliveryProgress::Advanced => MediaAction::Continue,
            DeliveryProgress::ConsumerClosed => MediaAction::End,
            DeliveryProgress::RequestKeyframe => MediaAction::RequestKeyFrame,
        })
    }
    async fn finish(&mut self) -> ClientUtilsResult<()> {
        self.drain(false).await
    }
    fn settle_delivery(&mut self) -> ClientUtilsResult<()> {
        self.flush_ready()
    }
    fn frames_delivered(&self) -> u64 {
        self.delivered()
    }
}
