//! Publication state. The source applies each frame here before notifying subscribers.
use std::time::Instant;

use codec_common::video::VideoCodecCommon;
use stream_types::{LayerId, TrackRevision};
use tokio::sync::watch;

use crate::{
    events::{AppliedTracks, PrimaryCodecs, TrackSnapshot},
    gop::{CacheUpdate, GopQueue, MediaFrame},
    metadata::StreamMetadata,
};

use super::{FrameDrop, simulcast::Layers};

#[derive(Debug)]
pub(super) struct Timeline {
    pub(super) snapshot: TrackSnapshot,
    pub(super) tracks: watch::Sender<AppliedTracks>,
    applied: AppliedTracks,
    pub(super) selection_deadline: Option<Instant>,
    pub(super) layers: Layers,
    /// Unlayered media, shared audio, and the primary GOP for stream-wide statistics.
    pub(super) shared: GopQueue,
    video: VideoContinuity,
}

#[must_use = "commit the accepted frame after enforcing the cache budget"]
pub(super) struct FrameUpdate {
    tracks_changed: bool,
    audio_sample: Option<TrackRevision>,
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
    ) -> Result<(), FrameDrop> {
        match frame {
            MediaFrame::VideoConfig { .. } if update == CacheUpdate::NewConfig => {
                self.last_frame_at = None
            }
            MediaFrame::Video { .. } => {
                if self.last_frame_at.is_none() && !frame.is_video_key_frame() {
                    return Err(FrameDrop::BeforeKeyframe);
                }
                self.last_frame_at = Some(now);
            }
            _ => {}
        }
        Ok(())
    }
}

impl Timeline {
    pub(super) fn new(snapshot: TrackSnapshot, declared: Vec<LayerId>) -> Self {
        let applied = AppliedTracks {
            primary_rid: declared.first().cloned(),
            codecs: snapshot.primary_codecs(),
            first_sample_at: None,
            audio_sample: None,
            video_key: None,
        };
        let mut layers = Layers::default();
        layers.declare(declared);
        Self {
            tracks: watch::Sender::new(applied.clone()),
            applied,
            selection_deadline: None,
            snapshot,
            layers,
            shared: GopQueue::new(60_000, 8000),
            video: VideoContinuity::default(),
        }
    }

    /// History is optional. Evict whole dependent groups across all RIDs,
    /// keeping decoder state and headers for as long as the budget permits.
    pub(super) fn fit_cache(&mut self, account: &mut crate::delivery::Account) {
        while account
            .set(self.shared.retained_bytes() + self.layers.retained_bytes())
            .is_err()
        {
            let oldest = std::iter::once(&mut self.shared)
                .chain(self.layers.caches_mut())
                .filter_map(|cache| Some((cache.oldest_dts()?, cache)))
                .min_by_key(|(dts, _)| *dts);
            if let Some((_, cache)) = oldest {
                cache.evict_oldest();
            } else {
                // Even the cached headers do not fit. Never retain stale
                // config or charge the producer for another source's backlog.
                let evicted = std::iter::once(&mut self.shared)
                    .chain(self.layers.caches_mut())
                    .any(GopQueue::evict_header);
                debug_assert!(evicted, "a nonempty cache must own a header or GOP");
            }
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

    pub(super) fn primary_rid(&self) -> Option<&str> {
        self.applied.primary_rid.as_ref().map(LayerId::as_str)
    }

    pub(super) fn primary_tracks(&self) -> media_events::PrimaryTracks {
        media_events::PrimaryTracks {
            primary_rid: self.applied.primary_rid.clone(),
            audio: self.snapshot.audio,
            video: self.snapshot.for_layer(self.primary_rid()),
            audio_sample: self.applied.audio_sample,
            video_key: self.applied.video_key,
        }
    }

    pub(super) fn record(
        &mut self,
        frame: &MediaFrame,
        now: Instant,
    ) -> Result<FrameUpdate, FrameDrop> {
        let rid = frame.video_layer();
        let cache_update = if let Some(rid) = rid {
            let update = self.layers.record(rid, frame, now)?;
            if self.layers.best(now).map(LayerId::as_str) == Some(rid) {
                self.shared.append_frame(frame.clone());
            }
            update
        } else {
            let update = self.shared.append_frame(frame.clone());
            self.video.observe(frame, update, now)?;
            update
        };
        let changed = cache_update == CacheUpdate::NewConfig;
        let mut audio_sample = self.applied.audio_sample;
        let tracks_changed = match frame {
            MediaFrame::AudioConfig { config, .. } => {
                self.snapshot.audio.observe(config.as_ref().into(), changed);
                if changed {
                    audio_sample = None;
                }
                changed
            }
            MediaFrame::Audio { frame_info, .. } => {
                self.snapshot.audio.observe(frame_info.codec_id, false);
                audio_sample = self.snapshot.audio.revision();
                false
            }
            MediaFrame::VideoConfig { config, .. } => {
                self.observe_video(rid, config.as_ref().into(), changed)
            }
            MediaFrame::Video { frame_info, .. } => {
                self.observe_video(rid, frame_info.codec_id, false)
            }
            MediaFrame::Metadata { .. } => false,
        };
        Ok(FrameUpdate {
            tracks_changed,
            audio_sample,
        })
    }

    fn observe_video(&mut self, rid: Option<&str>, codec: VideoCodecCommon, changed: bool) -> bool {
        // Never advance a synthetic stream-wide revision across independent RIDs.
        let video = match rid {
            Some(rid) => match self.snapshot.layers.get_mut(rid) {
                Some(track) => track,
                None => self.snapshot.layers.entry(rid.to_owned()).or_default(),
            },
            None => &mut self.snapshot.video,
        };
        let before = *video;
        video.observe(codec, changed);
        before != *video
    }

    /// Header eviction can affect automatic selection, so publish the final
    /// projection only after the cache has been charged for this frame.
    pub(super) fn commit(&mut self, update: FrameUpdate, now: Instant) -> bool {
        self.refresh_primary(now, update.audio_sample) || update.tracks_changed
    }

    pub(super) fn expire_primary(&mut self, now: Instant) -> bool {
        self.selection_deadline.is_some_and(|at| at <= now)
            && self.refresh_primary(now, self.applied.audio_sample)
    }

    fn refresh_primary(&mut self, now: Instant, audio_sample: Option<TrackRevision>) -> bool {
        let best = self.layers.best(now);
        self.selection_deadline = best.and_then(|rid| self.layers.selection_deadline(rid, now));
        let video = self.snapshot.for_layer(best.map(LayerId::as_str));
        let has_keyframe = match best {
            Some(rid) => self.layers.has_keyframe(rid),
            None => self.video.last_frame_at.is_some(),
        };
        let video_key = if has_keyframe { video.revision() } else { None };
        let codecs = PrimaryCodecs {
            audio: self.snapshot.audio.codec(),
            video: video.codec(),
        };
        if self.applied.primary_rid.as_ref() == best
            && self.applied.codecs == codecs
            && self.applied.audio_sample == audio_sample
            && self.applied.video_key == video_key
        {
            return false;
        }
        self.applied.primary_rid = best.cloned();
        self.applied.codecs = codecs;
        self.applied.audio_sample = audio_sample;
        self.applied.video_key = video_key;
        if audio_sample.is_some() || video_key.is_some() {
            self.applied.first_sample_at.get_or_insert(now);
        }
        true
    }

    /// The source installs its versioned view before waking playback waiters.
    /// A non-primary layer change alone must not wake them.
    pub(super) fn notify_primary(&self) {
        self.tracks.send_if_modified(|previous| {
            if *previous == self.applied {
                return false;
            }
            previous.clone_from(&self.applied);
            true
        });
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
        self.shared.append_frame(MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(metadata),
        });
        match self.shared.metadata_frame.as_ref()? {
            MediaFrame::Metadata { metadata, .. } => Some(metadata),
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::{MediaBudget, MediaPools};
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        video::{VideoFrameInfo, VideoFrameUnit},
    };
    use tokio_util::bytes::Bytes;

    fn frame(kind: FrameType) -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                kind,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(b"frame"),
            },
        }
    }

    #[test]
    fn bad_layer_keeps_the_validation_error_and_does_not_consume_a_layer_slot() {
        let mut timeline = Timeline::new(Default::default(), Vec::new());
        let now = Instant::now();
        let invalid = frame(FrameType::KeyFrame).with_video_layer(Some("PRIVATE RID".into()));
        let Err(error) = timeline.record(&invalid, now) else {
            panic!("expected to reject the invalid layer")
        };
        assert!(matches!(error, FrameDrop::InvalidLayer { bytes: 11, .. }));
        assert_eq!(
            yams_diagnostics::find_source::<stream_types::InvalidStreamValue>(&error),
            Some(&stream_types::InvalidStreamValue::Layer)
        );
        assert!(!format!("{error:?} {error}").contains("PRIVATE"));
        let delta = frame(FrameType::CodedFrames).with_video_layer(Some("new".into()));
        assert!(matches!(
            timeline.record(&delta, now),
            Err(FrameDrop::BeforeKeyframe)
        ));
        assert!(timeline.layers.ordered().is_empty());
        assert!(matches!(
            timeline.record(&frame(FrameType::CodedFrames), now),
            Err(FrameDrop::BeforeKeyframe)
        ));
    }

    #[test]
    fn only_accepted_primary_track_changes_wake_observers() {
        let mut timeline = Timeline::new(TrackSnapshot::default(), Vec::new());
        let mut rx = timeline.tracks.subscribe();
        let now = Instant::now();
        assert!(
            timeline
                .record(&frame(FrameType::CodedFrames), now)
                .is_err()
        );
        assert!(!rx.has_changed().unwrap());
        let update = timeline.record(&frame(FrameType::KeyFrame), now).unwrap();
        assert!(timeline.commit(update, now));
        assert!(!rx.has_changed().unwrap());
        timeline.notify_primary();
        assert!(rx.has_changed().unwrap());
        assert_eq!(
            rx.borrow_and_update().codecs.video,
            Some(VideoCodecCommon::VP8)
        );
        let update = timeline.record(&frame(FrameType::KeyFrame), now).unwrap();
        assert!(!timeline.commit(update, now));
        timeline.notify_primary();
        assert!(!rx.has_changed().unwrap());
        drop(timeline);
        assert!(rx.has_changed().is_err());
    }

    #[test]
    fn delivery_and_cache_pressure_cannot_break_decoder_continuity() {
        let key = frame(FrameType::KeyFrame);
        let bytes = key.retained_bytes();
        let pools = MediaPools::new(bytes);
        let mut delivery = MediaBudget::new(pools.delivery).account();
        delivery.set(bytes).unwrap();
        let mut cache = MediaBudget::new(pools.cache).account();
        let mut timeline = Timeline::new(Default::default(), Vec::new());
        let now = Instant::now();
        let update = timeline.record(&key, now).unwrap();
        timeline.fit_cache(&mut cache);
        assert!(timeline.commit(update, now));
        assert_eq!(timeline.shared.get_video_frame_cnt(), 1);
        let delta = frame(FrameType::CodedFrames);
        let update = timeline.record(&delta, now).unwrap();
        timeline.fit_cache(&mut cache);
        assert!(!timeline.commit(update, now));
        assert_eq!(timeline.shared.get_video_frame_cnt(), 0);
        let update = timeline.record(&delta, now).unwrap();
        assert!(!timeline.commit(update, now));
    }
}
