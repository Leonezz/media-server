//! Borrow a single source generation for headers, replay and the subscription reply.
use crate::delivery::ReplayCursor;
use codec_common::video::VideoConfig;
use media_core::delivery::{DeliveryPolicy, VideoDependencies};
use std::{borrow::Cow, sync::Arc, time::Instant};
use stream_types::{PlaybackOptions, ReplayPolicy};

use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::TrackSnapshot,
    gop::{GopQueue, MediaFrame},
};

use super::timeline::Timeline;

pub(super) struct View<'a> {
    pub(super) rid: Option<&'a str>,
    pub(super) shared: &'a GopQueue,
    pub(super) video: &'a GopQueue,
    snapshot: &'a TrackSnapshot,
}

impl Timeline {
    pub(super) fn select(
        &self,
        preferred_layer: Option<&str>,
        now: Instant,
    ) -> StreamCenterResult<View<'_>> {
        if let Some(requested) = preferred_layer {
            let rid = self
                .layers
                .id(requested)
                .ok_or_else(|| StreamCenterError::InvalidLayer(requested.to_owned()))?;
            return Ok(self.view(Some(rid)));
        }
        Ok(self.view(self.layers.best(now).map(stream_types::LayerId::as_str)))
    }

    pub(super) fn view<'a>(&'a self, rid: Option<&'a str>) -> View<'a> {
        let video = rid
            .and_then(|rid| self.layers.cache(rid))
            .unwrap_or(&self.shared);
        View {
            rid,
            shared: &self.shared,
            video,
            snapshot: &self.snapshot,
        }
    }
}

impl View<'_> {
    pub(super) fn snapshot(&self) -> TrackSnapshot {
        let mut snapshot = self.snapshot.clone();
        snapshot.video = snapshot.for_layer(self.rid);
        snapshot
    }

    pub(super) fn metadata(&self) -> Option<MediaFrame> {
        let mut frame = self.shared.metadata_frame.clone()?;
        if self.rid.is_some()
            && let MediaFrame::Metadata { metadata, .. } = &mut frame
        {
            let config = self.video.video_config.as_ref();
            let dimensions = config.and_then(|cfg| cfg.dimensions());
            metadata.video_codec = config.map(Into::into);
            metadata.width = dimensions.map(|(w, _)| w);
            metadata.height = dimensions.map(|(_, h)| h);
        }
        Some(frame)
    }

    pub(super) fn replay(
        &self,
        options: &PlaybackOptions,
        delivery: DeliveryPolicy,
        cursor: &mut ReplayCursor,
    ) -> StreamCenterResult<()> {
        let mut policy = options.replay();
        let audio_only = !options.tracks().video();
        let video_only = !options.tracks().audio();
        if (!audio_only && self.video.lost_config(true))
            || (!video_only && self.shared.lost_config(false))
        {
            return Err(StreamCenterError::ReplayTooLarge);
        }
        if let Some(mut metadata) = self.metadata() {
            // This snapshot initializes a new subscription, like the decoder
            // headers below. Its last live update can postdate the entire GOP.
            metadata.set_decode_timestamp_ns(0);
            cursor.push(Arc::new(metadata))?;
        }
        let header = |config: &VideoConfig, timestamp_nano| {
            Arc::new(MediaFrame::VideoConfig {
                timestamp_nano,
                config: Box::new(config.clone()),
                layer_id: self.rid.map(str::to_owned),
            })
        };
        let latest = self.video.video_config.as_ref().filter(|_| !audio_only);
        if !audio_only
            && self.snapshot.for_layer(self.rid).codec()
                == Some(codec_common::video::VideoCodecCommon::VVC)
            && let ReplayPolicy::LatestGops(count) = policy
        {
            // A later picture may need a suffix from before the requested
            // replay window, even when the first IDR is independent.
            let mut history = VideoDependencies::default();
            let mut after_gap = None;
            for frame in self.video.replay(count.get()) {
                if let Some(groups) = &mut after_gap {
                    if frame.is_video_key_frame() {
                        *groups += 1;
                    } else if *groups == 0 {
                        continue;
                    }
                }
                if let Err(error) = history.advance(frame) {
                    if matches!(delivery, DeliveryPolicy::Ordered { .. }) {
                        return Err(error.into());
                    }
                    // Resume at the first complete GOP after the gap.
                    history = VideoDependencies::default();
                    after_gap = Some(0);
                }
            }
            if let Some(groups) = after_gap {
                policy = std::num::NonZeroUsize::new(groups)
                    .map_or(ReplayPolicy::LiveOnly, ReplayPolicy::LatestGops);
            }
        }
        let mut active = latest.map(Cow::Borrowed);
        // A VVC suffix APS can change the snapshot *after* the first IDR.
        // Start replay with that IDR's own parameters, not the latest ones.
        if let Some(config) = &mut active {
            if let ReplayPolicy::LatestGops(count) = policy
                && let Some(MediaFrame::Video { payload, .. }) = self
                    .video
                    .replay(count.get())
                    .find(|f| f.is_video())
                    .map(AsRef::as_ref)
                && let Some(update) = config.update_for_sample(payload)
            {
                *config = Cow::Owned(update);
            }
            cursor.push(header(config, 0))?;
        }
        if !video_only && let Some((config, audio_format)) = &self.shared.audio_config {
            cursor.push(Arc::new(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: *audio_format,
                config: Box::new(config.clone()),
            }))?;
        }
        let ReplayPolicy::LatestGops(count) = policy else {
            return Ok(());
        };
        let mut push = |frame: &Arc<MediaFrame>| {
            if let Some(config) = &mut active
                && let MediaFrame::Video { payload, .. } = frame.as_ref()
                && let Some(update) = config.update_for_sample(payload)
            {
                cursor.push(header(&update, frame.get_decode_timestamp_ns()))?;
                *config = Cow::Owned(update);
            }
            cursor.push(frame.clone())
        };
        if self.rid.is_none() {
            for frame in self.shared.replay(count.get()) {
                if (frame.is_video() && !audio_only) || (frame.is_audio() && !video_only) {
                    push(frame)?;
                }
            }
        } else {
            self.replay_layer(count.get(), video_only, &mut push)?;
        }
        // Subscription can fall between a declaration and its first sample.
        // Restore that declaration before switching to live delivery.
        if let (Some(Cow::Owned(last)), Some(latest)) = (active, latest)
            && !last.same_decoder_config(latest)
        {
            cursor.push(header(latest, 0))?;
        }
        Ok(())
    }

    fn replay_layer(
        &self,
        count: usize,
        video_only: bool,
        push: &mut impl FnMut(&Arc<MediaFrame>) -> StreamCenterResult<()>,
    ) -> StreamCenterResult<()> {
        // Different RIDs need not start their GOPs at the same DTS. Use the selected
        // layer's first keyframe as the lower bound for the shared audio track.
        let mut videos = self
            .video
            .replay(count)
            .filter(|_| self.video.video_config.is_some())
            .peekable();
        let start = videos.peek().map(|f| f.get_decode_timestamp_ns());
        let audio_groups = if start.is_some() { usize::MAX } else { count };
        let mut audio = self
            .shared
            .replay(if video_only { 0 } else { audio_groups })
            .filter(|f| f.is_audio() && start.is_none_or(|dts| f.get_decode_timestamp_ns() >= dts))
            .peekable();
        for video in videos {
            while let Some(frame) =
                audio.next_if(|f| f.get_decode_timestamp_ns() < video.get_decode_timestamp_ns())
            {
                push(frame)?;
            }
            push(video)?;
        }
        for frame in audio {
            push(frame)?;
        }
        Ok(())
    }
}
