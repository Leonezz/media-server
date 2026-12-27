use std::time::Instant;

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::ObservabilityHub;
use stream_center::gop::MediaFrame;
use stream_types::PublicationKey;

use crate::sessions::SessionGuard;

use super::models::CmafIngestSessionNode;

#[derive(Debug, Clone, Copy)]
pub(crate) enum PublishedFrameMeta {
    VideoConfig(VideoCodecCommon),
    VideoSample(VideoCodecCommon),
    AudioConfig(AudioCodecCommon),
    AudioSample(AudioCodecCommon),
    Other,
}

impl PublishedFrameMeta {
    #[inline]
    pub(crate) fn from_frame(frame: &MediaFrame) -> Self {
        match frame {
            MediaFrame::VideoConfig { config, .. } => Self::VideoConfig(config.as_ref().into()),
            MediaFrame::Video { frame_info, .. } => Self::VideoSample(frame_info.codec_id),
            MediaFrame::AudioConfig { config, .. } => Self::AudioConfig(config.as_ref().into()),
            MediaFrame::Audio { frame_info, .. } => Self::AudioSample(frame_info.codec_id),
            MediaFrame::Metadata { .. } => Self::Other,
        }
    }
}

/// Per-session domain probe for CMAF HTTP ingest push sessions.
#[derive(Debug, Default)]
pub struct CmafIngestSessionObs {
    guard: SessionGuard<CmafIngestSessionNode>,
}

impl CmafIngestSessionObs {
    pub(crate) fn register(
        hub: &ObservabilityHub,
        session_id: &str,
        shutdown: Option<&tokio_util::sync::CancellationToken>,
        stream: &stream_types::StreamIdentifier,
    ) -> Self {
        Self {
            guard: SessionGuard::register(
                hub,
                session_id,
                shutdown,
                stream,
                "publish",
                CmafIngestSessionNode::new,
            ),
        }
    }

    pub fn on_connected(&self, key: &PublicationKey) {
        let Some(obs) = &self.guard.node else { return };
        obs.publish_id.set(key.id.to_string());
        obs.activate("cmaf", "publish", "cmaf.disconnected", Some(&obs.stream_id));
        observability::obs_event!(
            obs.events(),
            Info,
            "cmaf",
            "cmaf.connected",
            node = (obs.key()).to_owned(),
            stream = (obs.stream_id).clone(),
            publication_id = (key.id).to_string(),
        );
    }

    #[inline]
    pub fn on_bytes_received(&self, bytes: u64) {
        if let Some(ref obs) = self.guard.node {
            obs.rx_bytes.add_at(bytes, Instant::now());
            observability::counter!("yams_cmaf_ingest_bytes_total").increment(bytes);
        }
    }

    #[inline]
    pub(crate) fn on_frame_published_meta(&self, meta: PublishedFrameMeta) {
        if let Some(ref obs) = self.guard.node {
            match meta {
                PublishedFrameMeta::VideoConfig(c) => {
                    obs.video_codec.set(c.get_codec_name().to_owned());
                }
                PublishedFrameMeta::VideoSample(c) => {
                    obs.video_frames.inc();
                    if obs.video_codec.load_arc().is_none() {
                        obs.video_codec.set(c.get_codec_name().to_owned());
                    }
                }
                PublishedFrameMeta::AudioConfig(c) => {
                    obs.audio_codec.set(c.get_codec_name().to_owned());
                }
                PublishedFrameMeta::AudioSample(c) => {
                    obs.audio_frames.inc();
                    if obs.audio_codec.load_arc().is_none() {
                        obs.audio_codec.set(c.get_codec_name().to_owned());
                    }
                }
                PublishedFrameMeta::Other => {}
            }
        }
    }

    pub fn close(&mut self, reason: &str) {
        self.guard.close(reason);
    }
}
