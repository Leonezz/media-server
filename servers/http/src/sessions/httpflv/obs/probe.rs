use std::{sync::atomic::Ordering, time::Instant};

use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
use observability::{ObservabilityHub, VideoProgress};
use stream_center::gop::MediaFrame;
use stream_types::SubscriptionId;

use crate::sessions::SessionGuard;

use super::models::HttpFlvSessionNode;

/// Per-session domain probe for HTTP-FLV pull sessions.
#[derive(Debug, Default)]
pub struct HttpFlvSessionObs {
    guard: SessionGuard<HttpFlvSessionNode>,
    progress: VideoProgress,
}

impl HttpFlvSessionObs {
    pub(crate) fn register(
        hub: &ObservabilityHub,
        session_id: &str,
        shutdown: Option<&tokio_util::sync::CancellationToken>,
        stream: &stream_types::StreamIdentifier,
        chunk_size: u32,
    ) -> Self {
        Self {
            guard: SessionGuard::register(hub, session_id, shutdown, stream, "play", |key| {
                HttpFlvSessionNode::new(key, chunk_size)
            }),
            progress: VideoProgress::default(),
        }
    }

    pub fn on_connected(
        &self,
        publication: &stream_types::PublicationKey,
        subscribe_id: SubscriptionId,
        has_video: bool,
        has_audio: bool,
        mod_ex_enabled: bool,
    ) {
        let Some(obs) = &self.guard.node else { return };
        obs.subscribe_info.set((
            subscribe_id.to_string(),
            publication.id.to_string(),
            has_video,
            has_audio,
        ));
        obs.mod_ex_enabled.store(mod_ex_enabled, Ordering::Relaxed);
        obs.activate(
            "httpflv",
            "play",
            "httpflv.disconnected",
            Some(&obs.stream_id),
        );
        observability::obs_event!(
            obs.events(),
            Info,
            "httpflv",
            "httpflv.connected",
            node = (obs.key()).to_owned(),
            stream = (obs.stream_id).clone(),
            publication_id = (publication.id).to_string(),
            subscribe_id = (subscribe_id).to_string(),
        );
    }

    #[inline]
    pub fn on_tag_written(&mut self, frame: &MediaFrame, now: Instant, enhanced: bool) {
        let Some(obs) = &self.guard.node else { return };
        match frame {
            MediaFrame::VideoConfig { config, .. } => {
                let codec: VideoCodecCommon = config.as_ref().into();
                obs.video_tags.inc();
                obs.video_sh_sent.store(true, Ordering::Relaxed);
                obs.video_codec.set(codec.get_codec_name().to_owned());
                if codec != VideoCodecCommon::AVC {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::Video { frame_info, .. } => {
                obs.video_tags.inc();
                if let Some(sample) = frame.coded_video_timing() {
                    self.progress.observe_at(
                        now,
                        sample.dts_ns,
                        sample.keyframe,
                        &obs.delivery_stall,
                    );
                }
                let codec = frame_info.codec_id;
                if obs.video_codec.load_arc().is_none() {
                    obs.video_codec.set(codec.get_codec_name().to_owned());
                }
                if codec != VideoCodecCommon::AVC {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::AudioConfig { config, .. } => {
                let codec: AudioCodecCommon = config.as_ref().into();
                obs.audio_tags.inc();
                obs.audio_sh_sent.store(true, Ordering::Relaxed);
                obs.audio_codec.set(codec.get_codec_name().to_owned());
                if matches!(
                    codec,
                    AudioCodecCommon::OPUS | AudioCodecCommon::AC3 | AudioCodecCommon::EAC3
                ) || (enhanced && codec == AudioCodecCommon::MP3)
                {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::Audio { frame_info, .. } => {
                let codec = frame_info.codec_id;
                obs.audio_tags.inc();
                if obs.audio_codec.load_arc().as_deref().map(String::as_str)
                    != Some(codec.get_codec_name())
                {
                    // A sequence header belongs to the codec that produced it.
                    obs.audio_sh_sent.store(false, Ordering::Relaxed);
                    obs.audio_codec.set(codec.get_codec_name().to_owned());
                }
                if matches!(
                    codec,
                    AudioCodecCommon::OPUS | AudioCodecCommon::AC3 | AudioCodecCommon::EAC3
                ) || (enhanced && codec == AudioCodecCommon::MP3)
                {
                    obs.enhanced_flv.store(true, Ordering::Relaxed);
                }
            }
            MediaFrame::Metadata { .. } => obs.script_tags.inc(),
        }
    }

    #[inline]
    pub fn on_channel_closed(&self) {
        if let Some(ref obs) = self.guard.node {
            obs.channel_closed_errors.inc();
        }
    }

    #[inline]
    pub fn on_chunk_flushed_at(&self, now: Instant, chunk_len: u64, ingested_at: Option<Instant>) {
        if let Some(ref obs) = self.guard.node {
            obs.tx_bytes.add_at(chunk_len, now);
            if let Some(t0) = ingested_at {
                obs.pipeline_latency
                    .record(now.saturating_duration_since(t0));
            }
        }
    }

    #[cfg(test)]
    pub(in crate::sessions::httpflv) fn inspect_at(
        &self,
        now: Instant,
    ) -> super::models::HttpFlvSessionSnapshot {
        use observability::Introspectable;
        self.guard.node.as_ref().unwrap().inspect(now)
    }

    pub fn close(&mut self, reason: &str) {
        self.guard.close(reason);
    }
}
