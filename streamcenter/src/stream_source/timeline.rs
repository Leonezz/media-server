//! Publication state. The source applies each frame here before notifying subscribers.
use std::time::Instant;

use codec_common::video::VideoCodecCommon;

use crate::{
    events::TrackSnapshot,
    gop::{CacheUpdate, GopQueue, MediaFrame},
    metadata::StreamMetadata,
};

use super::simulcast::Layers;

#[derive(Debug)]
pub(super) struct Timeline {
    pub(super) snapshot: TrackSnapshot,
    pub(super) layers: Layers,
    /// Unlayered media, shared audio, and the primary GOP for stream-wide statistics.
    pub(super) shared: GopQueue,
    video: VideoContinuity,
}

pub(super) struct FrameUpdate {
    pub(super) primary: bool,
    pub(super) best: Option<String>,
}

/// Whether a viewer watching from the previous keyframe can still decode this
/// track. Cache limits only affect late joiners. A new config affects everyone.
#[derive(Debug, Default)]
pub(super) struct VideoContinuity {
    pub(super) last_frame_at: Option<Instant>,
}

impl VideoContinuity {
    pub(super) fn observe(
        &mut self,
        frame: &MediaFrame,
        update: CacheUpdate,
        now: Instant,
    ) -> bool {
        match frame {
            MediaFrame::VideoConfig { .. } if update == CacheUpdate::NewConfig => {
                self.last_frame_at = None
            }
            MediaFrame::Video { .. } => {
                if self.last_frame_at.is_none() && !frame.is_video_key_frame() {
                    return false;
                }
                self.last_frame_at = Some(now);
            }
            _ => {}
        }
        true
    }
}

impl Timeline {
    pub(super) fn new(snapshot: TrackSnapshot) -> Self {
        Self {
            snapshot,
            layers: Layers::default(),
            shared: GopQueue::new(60_000, 8000),
            video: VideoContinuity::default(),
        }
    }

    pub(super) fn changes_decoder(&self, frame: &MediaFrame) -> bool {
        match frame.video_layer() {
            Some(rid) => self
                .layers
                .cache(rid)
                .is_none_or(|cache| cache.changes_decoder(frame)),
            None => self.shared.changes_decoder(frame),
        }
    }

    /// Returns `None` only for a delta before the track's first decodable keyframe.
    pub(super) fn record(&mut self, frame: &MediaFrame, now: Instant) -> Option<FrameUpdate> {
        let rid = frame.video_layer();
        let (cache_update, best) = if let Some(rid) = rid {
            let update = self.layers.record(rid, frame, now)?;
            let best = self.layers.best(now);
            if best == Some(rid) {
                self.shared.append_frame(frame.clone());
            }
            (update, best.map(str::to_owned))
        } else {
            let update = self.shared.append_frame(frame.clone());
            if !self.video.observe(frame, update, now) {
                return None;
            }
            (update, None)
        };
        let primary = rid == best.as_deref();
        let changed = cache_update == CacheUpdate::NewConfig;
        match frame {
            MediaFrame::AudioConfig { config, .. } => {
                self.snapshot.audio.observe(config.as_ref().into(), changed)
            }
            MediaFrame::Audio { frame_info, .. } => {
                self.snapshot.audio.observe(frame_info.codec_id, false)
            }
            MediaFrame::VideoConfig { config, .. } => {
                self.observe_video(rid, config.as_ref().into(), changed, primary)
            }
            MediaFrame::Video { frame_info, .. } => {
                self.observe_video(rid, frame_info.codec_id, false, primary)
            }
            MediaFrame::Metadata { .. } => {}
        }
        Some(FrameUpdate { primary, best })
    }

    fn observe_video(
        &mut self,
        rid: Option<&str>,
        codec: VideoCodecCommon,
        changed: bool,
        primary: bool,
    ) {
        if let Some(rid) = rid {
            self.snapshot
                .layers
                .entry(rid.to_owned())
                .or_default()
                .observe(codec, changed);
        }
        if primary {
            self.snapshot.video.observe(codec, changed);
        }
    }

    pub(super) fn synthesize_metadata(&mut self) -> Option<&StreamMetadata> {
        if self.shared.metadata_frame.is_some() {
            return None;
        }
        let video = self.shared.video_config.as_ref()?;
        let (audio, format) = self.shared.audio_config.as_ref()?;
        let dimensions = video.dimensions();
        let metadata = StreamMetadata {
            video_codec: Some(video.into()),
            audio_codec: Some(audio.into()),
            width: dimensions.map(|(w, _)| w),
            height: dimensions.map(|(_, h)| h),
            audio_sample_rate: Some(format.sample_rate.as_hz()),
            audio_sample_size: Some(format.sample_format.bit_depth()),
            audio_channels: Some(format.channels.count()),
            ..Default::default()
        };
        let frame = self.shared.metadata_frame.insert(MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(metadata),
        });
        match frame {
            MediaFrame::Metadata { metadata, .. } => Some(metadata),
            _ => unreachable!(),
        }
    }
}
