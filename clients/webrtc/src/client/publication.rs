//! WHIP input discovery, packetizer configuration and upstream keyframe requests.

use std::time::{Duration, Instant};

use client_utils::{sink::ClientControl, tap::WireTap};
use media_core::MediaFrame;
use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use tokio::{sync::mpsc, time};
use webrtc_proto::negotiate::WhipSimulcastLayerSpec;

use super::{
    WhipPublishSpec,
    session::{Media, MediaAction},
};
use crate::{
    engine::{WebRtcClientEngine, WebRtcClientEvent},
    errors::{WebRtcClientError, WebRtcClientResult},
};

pub(super) struct Publication {
    spec: WhipPublishSpec,
    pending: Vec<MediaFrame>,
    input: mpsc::Receiver<MediaFrame>,
}

impl Publication {
    pub(super) fn new(
        spec: WhipPublishSpec,
        pending: Vec<MediaFrame>,
        input: mpsc::Receiver<MediaFrame>,
    ) -> Self {
        Self {
            spec,
            pending,
            input,
        }
    }
}

impl Media for Publication {
    fn spec(&self) -> Option<&WhipPublishSpec> {
        Some(&self.spec)
    }

    fn prefeed<T: WireTap>(
        &mut self,
        engine: &mut WebRtcClientEngine<T>,
    ) -> WebRtcClientResult<()> {
        // Prime the packetizers with in-band config before SRTP is ready.
        let now = Instant::now();
        for frame in self
            .pending
            .extract_if(.., |frame| matches!(frame, MediaFrame::VideoConfig { .. }))
        {
            engine.push_media_frame(now, frame)?;
        }
        self.pending.reverse();
        Ok(())
    }

    async fn drive_media(&mut self) -> WebRtcClientResult<MediaAction> {
        let frame = match self.pending.pop() {
            Some(frame) => Some(frame),
            None => self.input.recv().await,
        };
        Ok(frame.map_or(MediaAction::End, |frame| {
            MediaAction::Frame(Box::new(frame))
        }))
    }

    fn on_event(&mut self, event: WebRtcClientEvent) -> WebRtcClientResult<()> {
        if let WebRtcClientEvent::KeyframeRequested { rid, .. } = event
            && let Some(tx) = &self.spec.keyframe_request_tx
        {
            let _ = tx.send(rid);
        }
        Ok(())
    }
}

/// The first frame may never arrive. Allow explicit Stop to end
/// probing without opening a signaling resource or starting a forwarding task.
pub(super) async fn probe(
    frames: &mut mpsc::Receiver<MediaFrame>,
    controls: &mut Option<mpsc::Receiver<ClientControl>>,
) -> WebRtcClientResult<Option<(WhipPublishSpec, Vec<MediaFrame>)>> {
    let Some(rx) = controls else {
        return probe_initial_whip_frames(frames).await.map(Some);
    };
    tokio::select! {
        biased;
        () = async {
            while let Some(command) = rx.recv().await {
                if command == ClientControl::Stop {
                    return;
                }
            }
            std::future::pending::<()>().await
        } => Ok(None),
        result = probe_initial_whip_frames(frames) => result.map(Some),
    }
}

fn record_probed_whip_frame(
    frame: &MediaFrame,
    video_codec: &mut Option<RtpVideoCodec>,
    audio_codec: &mut Option<RtpAudioCodec>,
    discovered_rids: &mut Vec<String>,
) -> bool {
    match frame {
        MediaFrame::Metadata { metadata, .. } => {
            if video_codec.is_none()
                && let Some(vc) = metadata.video_codec
            {
                *video_codec = RtpVideoCodec::try_from(vc).ok();
            }
            if audio_codec.is_none()
                && let Some(ac) = metadata.audio_codec
            {
                *audio_codec = RtpAudioCodec::try_from(ac)
                    .ok()
                    .filter(|&c| c == RtpAudioCodec::Opus);
            }
            false
        }
        MediaFrame::VideoConfig { config, .. } => {
            if video_codec.is_none() {
                *video_codec = RtpVideoCodec::try_from(
                    codec_common::video::VideoCodecCommon::from(config.as_ref()),
                )
                .ok();
            }
            if let Some(rid) = frame.video_layer()
                && !discovered_rids.iter().any(|r| r == rid)
            {
                discovered_rids.push(rid.to_owned());
            }
            false
        }
        MediaFrame::AudioConfig { config, .. } => {
            if audio_codec.is_none() {
                *audio_codec = RtpAudioCodec::try_from(
                    codec_common::audio::AudioCodecCommon::from(config.as_ref()),
                )
                .ok()
                .filter(|&c| c == RtpAudioCodec::Opus);
            }
            false
        }
        MediaFrame::Video { frame_info, .. } => {
            if video_codec.is_none() {
                *video_codec = RtpVideoCodec::try_from(frame_info.codec_id).ok();
            }
            if let Some(rid) = frame.video_layer()
                && !discovered_rids.iter().any(|r| r == rid)
            {
                discovered_rids.push(rid.to_owned());
            }
            true
        }
        MediaFrame::Audio { frame_info, .. } => {
            if audio_codec.is_none() {
                *audio_codec = RtpAudioCodec::try_from(frame_info.codec_id)
                    .ok()
                    .filter(|&c| c == RtpAudioCodec::Opus);
            }
            true
        }
    }
}

async fn probe_initial_whip_frames(
    frame_rx: &mut mpsc::Receiver<MediaFrame>,
) -> WebRtcClientResult<(WhipPublishSpec, Vec<MediaFrame>)> {
    let mut buffered = Vec::new();
    let mut bytes = 0usize;
    let deadline = time::Instant::now() + Duration::from_secs(5);
    let mut video_codec: Option<RtpVideoCodec> = None;
    let mut audio_codec: Option<RtpAudioCodec> = None;
    let mut discovered_rids: Vec<String> = Vec::new();

    while let Ok(Some(frame)) = time::timeout_at(deadline, frame_rx.recv()).await {
        let is_payload = record_probed_whip_frame(
            &frame,
            &mut video_codec,
            &mut audio_codec,
            &mut discovered_rids,
        );
        bytes = bytes.saturating_add(frame.retained_bytes());
        if buffered.len() >= 256 || bytes > 8 * 1024 * 1024 || time::Instant::now() >= deadline {
            return Err(WebRtcClientError::NoSupportedMediaTracks);
        }
        buffered.push(frame);
        if is_payload || (video_codec.is_some() && audio_codec.is_some()) {
            break;
        }
    }

    // Drain any immediately queued frames in the channel (e.g. companion Simulcast layers or Opus config).
    for _ in 0..frame_rx.len() {
        let Ok(frame) = frame_rx.try_recv() else {
            break;
        };
        record_probed_whip_frame(
            &frame,
            &mut video_codec,
            &mut audio_codec,
            &mut discovered_rids,
        );
        bytes = bytes.saturating_add(frame.retained_bytes());
        if buffered.len() >= 256 || bytes > 8 * 1024 * 1024 || time::Instant::now() >= deadline {
            return Err(WebRtcClientError::NoSupportedMediaTracks);
        }
        buffered.push(frame);
    }

    // If only one media type has appeared so far (e.g. audio-only Opus stream or staggered A/V startup),
    // wait up to 40ms for a companion track before negotiating an audio-only or video-only WHIP Offer.
    if (video_codec.is_some()) ^ (audio_codec.is_some()) {
        let deadline = deadline.min(time::Instant::now() + Duration::from_millis(40));
        while video_codec.is_none() || audio_codec.is_none() {
            match time::timeout_at(deadline, frame_rx.recv()).await {
                Ok(Some(frame)) => {
                    record_probed_whip_frame(
                        &frame,
                        &mut video_codec,
                        &mut audio_codec,
                        &mut discovered_rids,
                    );
                    bytes = bytes.saturating_add(frame.retained_bytes());
                    if buffered.len() >= 256
                        || bytes > 8 * 1024 * 1024
                        || time::Instant::now() >= deadline
                    {
                        return Err(WebRtcClientError::NoSupportedMediaTracks);
                    }
                    buffered.push(frame);
                }
                _ => break,
            }
        }
    }

    if video_codec.is_none() && audio_codec.is_none() {
        return Err(WebRtcClientError::NoSupportedMediaTracks);
    }

    let simulcast_layers = if discovered_rids.len() >= 2 {
        discovered_rids
            .into_iter()
            .enumerate()
            .map(|(idx, rid)| {
                let base_ssrc = 0x2000_0000u32 + (idx as u32) * 10;
                WhipSimulcastLayerSpec::new(rid, base_ssrc, Some(base_ssrc + 1))
            })
            .collect()
    } else {
        Vec::new()
    };

    Ok((
        WhipPublishSpec {
            stream_id: None,
            video_codec,
            video_fmtp: None,
            simulcast_layers,
            audio_codec,
            keyframe_request_tx: None,
        },
        buffered,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn invalid_whip_probe_is_bounded_even_when_the_sender_is_ready() {
        let (tx, mut rx) = mpsc::channel(300);
        for _ in 0..300 {
            tx.try_send(MediaFrame::Metadata {
                timestamp_nano: 0,
                metadata: Default::default(),
            })
            .unwrap();
        }
        let result = time::timeout(Duration::from_secs(1), probe_initial_whip_frames(&mut rx))
            .await
            .unwrap();
        assert!(matches!(
            result,
            Err(WebRtcClientError::NoSupportedMediaTracks)
        ));
        assert!(!rx.is_empty());
    }
}
