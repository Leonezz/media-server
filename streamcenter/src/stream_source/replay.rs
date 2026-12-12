//! Borrow a single source generation for headers, replay and the subscription reply.
use std::{num::NonZeroUsize, time::Instant};

use crate::{
    errors::{StreamCenterError, StreamCenterResult},
    events::TrackSnapshot,
    gop::{GopQueue, MediaFrame},
};

use super::{StreamIdentifier, SubscribeHandler, timeline::Timeline};

enum ReplayPolicy {
    LiveOnly,
    LatestGops(NonZeroUsize),
}

impl From<usize> for ReplayPolicy {
    fn from(count: usize) -> Self {
        NonZeroUsize::new(count).map_or(Self::LiveOnly, Self::LatestGops)
    }
}

pub(super) struct View<'a> {
    pub(super) rid: Option<&'a str>,
    pub(super) shared: &'a GopQueue,
    pub(super) video: &'a GopQueue,
    snapshot: &'a TrackSnapshot,
}

impl Timeline {
    pub(super) fn primary(&self, now: Instant) -> View<'_> {
        self.view(self.layers.best(now))
    }

    pub(super) fn select(
        &self,
        handler: &SubscribeHandler,
        now: Instant,
    ) -> StreamCenterResult<View<'_>> {
        if handler.parsed_context.audio_only {
            return Ok(self.view(None));
        }
        if let Some(requested) = &handler.layer_state.preferred_layer
            && !self.layers.is_empty()
        {
            let rid = self
                .layers
                .id(requested)
                .ok_or_else(|| StreamCenterError::InvalidLayer(requested.clone()))?;
            return Ok(self.view(Some(rid)));
        }
        Ok(self.primary(now))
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
        stream: &StreamIdentifier,
        handler: &mut SubscribeHandler,
        now: Instant,
    ) -> StreamCenterResult<()> {
        let policy = ReplayPolicy::from(handler.parsed_context.backtrack_gop_cnt);
        let audio_only = handler.parsed_context.audio_only;
        let video_only = handler.parsed_context.video_only;
        let mut send = |mut frame: MediaFrame| {
            frame.set_ingested_at(now);
            if handler.deliver(stream, &frame, now) {
                Ok(())
            } else {
                Err(StreamCenterError::SubscriberNotFound(handler.id))
            }
        };
        if let Some(metadata) = self.metadata() {
            send(metadata)?;
        }
        if !audio_only && let Some(config) = &self.video.video_config {
            send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(config.clone()),
                layer_id: self.rid.map(str::to_owned),
            })?;
        }
        if !video_only && let Some((config, audio_format)) = &self.shared.audio_config {
            send(MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: *audio_format,
                config: Box::new(config.clone()),
            })?;
        }
        let ReplayPolicy::LatestGops(count) = policy else {
            return Ok(());
        };
        if self.rid.is_none() {
            for frame in self.shared.replay(count.get()) {
                if (frame.is_video() && !audio_only) || (frame.is_audio() && !video_only) {
                    send(frame.clone())?;
                }
            }
        } else {
            self.replay_layer(count.get(), video_only, send)?;
        }
        Ok(())
    }

    fn replay_layer(
        &self,
        count: usize,
        video_only: bool,
        mut send: impl FnMut(MediaFrame) -> StreamCenterResult<()>,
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
                send(frame.clone())?;
            }
            send(video.clone())?;
        }
        for frame in audio {
            send(frame.clone())?;
        }
        Ok(())
    }
}
