mod cache;
mod range;

pub use cache::{FetchWindow, MAX_CACHED_MEDIA_AGE};
pub use range::{FillSettings, SubscriptionRange, SubscriptionSettings};

use std::{
    collections::VecDeque,
    num::NonZeroU64,
    sync::atomic::{AtomicU64, Ordering},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use cache::TrackCache;

use bytes::Bytes;
use codec_av1::{obu::encode_av1_obus, seq::inspect_av1_sample};
use codec_common::{
    audio::{AudioCodecCommon, AudioConfig},
    video::{Av1VideoConfig, VideoConfig, VideoFrameUnit, Vp8VideoConfig, Vp9VideoConfig},
};
use codec_vp8::frame::Vp8Frame;
use codec_vp9::config::inspect_vp9_sample;
use media_core::{MediaFrame, StreamMetadata};
use moq_formats::{
    loc::{LOC_MICROSECOND_TIMESCALE, LocProperty, VideoFrameMarking},
    msf::{MsfCatalog, MsfCatalogDocument, MsfInitData, MsfInitSource},
    primitives::{FullTrackName, GroupId, Location, ObjectId, PublisherPriority, SubgroupId},
    transport::{kvp::RawKeyValuePair, params::TrackPropertySummary},
};
use wire_codec::{NaluPackaging, WireDecode, WireEncodeWith};

use crate::{
    codec_bridge::{
        AUDIO_BYTES_PER_SECOND, VIDEO_BYTES_PER_SECOND, build_audio_msf_track,
        build_video_msf_track, decode_video_config_from_track, supports_audio_codec,
        supports_video_codec,
    },
    errors::{MoqAdapterError, MoqAdapterResult},
};

/// Logical track classification inside a single YAMS broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MoqStandardTrackKind {
    Catalog,
    Video,
    Audio,
}

impl MoqStandardTrackKind {
    pub const fn track_name(self) -> &'static str {
        match self {
            Self::Catalog => FullTrackName::CATALOG_TRACK_NAME,
            Self::Video => FullTrackName::VIDEO_TRACK_NAME,
            Self::Audio => FullTrackName::AUDIO_TRACK_NAME,
        }
    }

    pub fn from_track_name(name: &str) -> Option<Self> {
        match name {
            FullTrackName::CATALOG_TRACK_NAME => Some(Self::Catalog),
            FullTrackName::VIDEO_TRACK_NAME => Some(Self::Video),
            FullTrackName::AUDIO_TRACK_NAME => Some(Self::Audio),
            _ => None,
        }
    }

    /// These are the publisher's stable track defaults. Decoder configuration
    /// is an object property, since it may change at a new group boundary.
    pub fn track_properties(self, include: bool) -> Vec<RawKeyValuePair> {
        if !include {
            return Vec::new();
        }
        let priority = RawKeyValuePair::even(
            TrackPropertySummary::DEFAULT_PUBLISHER_PRIORITY,
            u64::from(self.default_publisher_priority().0),
        )
        .expect("DEFAULT_PUBLISHER_PRIORITY is an integer property");
        let mut properties = vec![priority];
        if self == Self::Video {
            properties.push(
                RawKeyValuePair::even(TrackPropertySummary::DYNAMIC_GROUPS, 1)
                    .expect("DYNAMIC_GROUPS is an integer property"),
            );
        }
        properties
    }

    pub const fn default_publisher_priority(self) -> PublisherPriority {
        match self {
            Self::Catalog => PublisherPriority(0),
            Self::Audio => PublisherPriority(32),
            Self::Video => PublisherPriority(128),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct PackagedMoqObject {
    pub track: MoqStandardTrackKind,
    pub group_id: GroupId,
    pub object_id: ObjectId,
    pub publisher_priority: PublisherPriority,
    pub properties: Vec<LocProperty>,
    pub payload: Bytes,
    pub is_keyframe: bool,
}

impl PackagedMoqObject {
    /// MSF-02 §4.1.1. The packager declares group mapping, so live delivery
    /// and any FETCH or Fill of the same object identify the same subgroup.
    pub const SUBGROUP_ID: SubgroupId = SubgroupId(0);

    /// Inspect the exact cached snapshot being transmitted. It may predate
    /// the live catalog. The local packager only emits independent catalogs.
    pub fn catalog_for_inspection(&self) -> MoqAdapterResult<Option<Bytes>> {
        if self.track != MoqStandardTrackKind::Catalog {
            return Ok(None);
        }
        let MsfCatalogDocument::Snapshot(snapshot) =
            MsfCatalogDocument::from_json_slice(&self.payload)?
        else {
            return Err(MoqAdapterError::InvalidCatalogGroup(
                "expected independent catalog",
            ));
        };
        Ok(Some(snapshot.encode_for_inspection()?))
    }
}

impl std::fmt::Debug for PackagedMoqObject {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PackagedMoqObject")
            .field("track", &self.track)
            .field("location", &self.location())
            .field("properties", &self.properties.len())
            .field("payload_bytes", &self.payload.len())
            .field("is_keyframe", &self.is_keyframe)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MoqEgressEvent {
    /// Previous group on `track` is finished and its subgroup stream can be closed (`FIN` / `EndOfGroup`).
    GroupEnded {
        track: MoqStandardTrackKind,
        group_id: GroupId,
    },
    /// New catalog or media object ready for transmission.
    Object(PackagedMoqObject),
}

const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Rolling media-time admission, independent of QUIC send scheduling and
/// the speed of replay. Charge non-monotone DTS to the current high-water
/// mark. Bound the queue even for tiny packets and a stalled source clock.
#[derive(Debug, Default)]
struct MediaWindow {
    samples: VecDeque<(u64, usize)>,
    bytes: usize,
}

struct WindowCharge {
    timestamp: u64,
    expired: usize,
    bytes: usize,
    total: usize,
}

impl MediaWindow {
    const MAX_SAMPLES_PER_SECOND: usize = 4096;

    fn prepare(
        &self,
        timestamp: u64,
        bytes: usize,
        capacity: usize,
    ) -> MoqAdapterResult<WindowCharge> {
        let timestamp = self
            .samples
            .back()
            .map_or(timestamp, |(last, _)| timestamp.max(*last));
        let mut expired = 0;
        let mut retained = self.bytes;
        for &(at, n) in &self.samples {
            if timestamp - at < NANOS_PER_SECOND {
                break;
            }
            expired += 1;
            retained -= n;
        }
        let total = retained.saturating_add(bytes);
        if total > capacity || self.samples.len() - expired >= Self::MAX_SAMPLES_PER_SECOND {
            return Err(MoqAdapterError::MediaCapacity);
        }
        Ok(WindowCharge {
            timestamp,
            expired,
            bytes,
            total,
        })
    }

    fn commit(&mut self, charge: WindowCharge) {
        self.samples.drain(..charge.expired);
        self.samples.push_back((charge.timestamp, charge.bytes));
        self.bytes = charge.total;
    }
}

/// Estimate a missing MSF frame rate from decode order. Reordered PTS
/// belongs to the LOC object and does not measure the encoder cadence.
#[derive(Clone, Copy, Default)]
struct VideoCadence {
    last_dts: Option<u64>,
    last_interval: u64,
    intervals: u32,
    elapsed: u64,
    shortest: u64,
    longest: u64,
}

impl VideoCadence {
    const MIN_INTERVALS: u32 = 3;
    // Small timing variations should not open a new catalog group.
    const RELATIVE_TOLERANCE: f64 = 0.02;

    fn restart(&mut self, dts: u64) {
        *self = Self {
            last_dts: Some(dts),
            shortest: u64::MAX,
            ..Self::default()
        };
    }

    fn observe(&mut self, dts: u64, previous_fps: Option<f64>) -> Option<f64> {
        let Some(interval) = self.last_dts.and_then(|last| dts.checked_sub(last)) else {
            self.restart(dts);
            return None;
        };
        if interval == 0 {
            return None;
        }
        self.last_dts = Some(dts);
        let last = std::mem::replace(&mut self.last_interval, interval);
        self.intervals += 1;
        // Positive deltas telescope to the span between the first and last DTS.
        self.elapsed += interval;
        self.shortest = self.shortest.min(interval);
        self.longest = self.longest.max(interval);

        // An edit list or muxer offset can stretch the very first interval.
        // Publish early only when the next two agree. For variable rates
        // and all subsequent measurements, sample at least a media second.
        let startup = previous_fps.is_none()
            && self.intervals == Self::MIN_INTERVALS
            && interval.abs_diff(last) as f64 <= interval as f64 * Self::RELATIVE_TOLERANCE;
        if self.intervals < Self::MIN_INTERVALS || (!startup && self.elapsed < NANOS_PER_SECOND) {
            return None;
        }

        // Drop one short and one long interval. This gives the median at
        // startup and a trimmed mean over a longer sample with variable frame times.
        let span = self.elapsed - self.shortest - self.longest;
        let fps = f64::from(self.intervals - 2) * NANOS_PER_SECOND as f64 / span as f64;
        self.restart(dts);
        previous_fps
            .is_none_or(|old| (fps - old).abs() > old * Self::RELATIVE_TOLERANCE)
            .then_some(fps)
    }
}

fn pts_micros(ns: u64) -> u64 {
    ns / 1_000 + u64::from(ns % 1_000 >= 500)
}

fn media_properties(pts_ns: u64) -> Vec<LocProperty> {
    vec![
        LocProperty::Timescale(NonZeroU64::new(LOC_MICROSECOND_TIMESCALE).unwrap()),
        LocProperty::Timestamp(pts_micros(pts_ns)),
    ]
}

fn measured_bitrate(kbps: Option<f64>, limit: usize) -> Option<u64> {
    kbps.map(|v| v * 1000.)
        .filter(|v| v.is_finite() && *v >= 1. && *v <= limit as f64 * 8.)
        .map(|v| v.round() as u64)
}

struct PublicationGroups {
    first: GroupId,
    last: GroupId,
    allocator: Option<&'static AtomicU64>,
}

impl PublicationGroups {
    // Keep each reservation small relative to the Unix microsecond clock:
    // a short-lived publication must not advance the next one by hours.
    // The process counter hands out disjoint, aligned runs so long-lived
    // publishers can reserve more without storing any retired track names.
    const RESERVATION: u64 = 256;

    fn reserve(next: &'static AtomicU64, started_at: SystemTime) -> MoqAdapterResult<Self> {
        let micros = started_at
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_micros();
        let epoch = u64::try_from(micros)
            .ok()
            .and_then(|n| n.checked_next_multiple_of(Self::RESERVATION))
            .ok_or(MoqAdapterError::LocationExhausted)?;
        let first = Self::claim(next, epoch)?;
        Ok(Self {
            first: GroupId(first),
            last: GroupId(first + Self::RESERVATION - 1),
            allocator: Some(next),
        })
    }

    fn claim(next: &AtomicU64, floor: u64) -> MoqAdapterResult<u64> {
        next.try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.max(floor).checked_add(Self::RESERVATION)
        })
        .map(|previous| previous.max(floor))
        .map_err(|_| MoqAdapterError::LocationExhausted)
    }

    fn check_successor(&mut self, group: Option<GroupId>) -> MoqAdapterResult<()> {
        if group.is_some_and(|id| id >= self.last) {
            let next = self.allocator.ok_or(MoqAdapterError::LocationExhausted)?;
            self.last = GroupId(Self::claim(next, 0)? + Self::RESERVATION - 1);
        }
        Ok(())
    }

    // Tracks can advance at different rates. Keep counting inside each
    // reserved run and cross a boundary only into our own latest run.
    fn successor(&self, previous: GroupId) -> GroupId {
        debug_assert!(previous < self.last);
        let next = previous.next();
        if self.allocator.is_some() && next.0.is_multiple_of(Self::RESERVATION) {
            GroupId(self.last.0 + 1 - Self::RESERVATION)
        } else {
            next
        }
    }
}

#[derive(Debug, Default, Clone)]
struct CatalogConfig {
    video_config: Option<VideoConfig>,
    video_extradata: Option<Bytes>,
    audio_config: Option<AudioConfig>,
    audio_extradata: Option<Bytes>,
    measured_fps: Option<f64>,
    metadata: Option<StreamMetadata>,
}

/// Pure synchronous Sans-I/O egress packager converting [`MediaFrame`]s into MSF Catalog + LOC Objects,
/// with bounded recent-group caching shared by standalone FETCH and subscription fills.
pub struct MoqEgressEngine {
    groups: PublicationGroups,
    config: CatalogConfig,
    catalog_cache: TrackCache,

    video_group: Option<GroupId>,
    video_next_obj: ObjectId,
    video_window: MediaWindow,
    audio_window: MediaWindow,
    video_cadence: VideoCadence,
    need_video_keyframe: bool,
    video_cache: TrackCache,

    audio_group: Option<GroupId>,
    audio_next_obj: ObjectId,
    audio_cache: TrackCache,
}

impl std::fmt::Debug for MoqEgressEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoqEgressEngine")
            .field("catalog", &self.catalog_cache.retained())
            .field("video", &self.video_cache.retained())
            .field("audio", &self.audio_cache.retained())
            .finish_non_exhaustive()
    }
}

impl Default for MoqEgressEngine {
    fn default() -> Self {
        Self::new(2)
    }
}

impl MoqEgressEngine {
    /// Maximum audio frames per group when streaming audio-only (`~1s` at 50fps Opus).
    const AUDIO_ONLY_GROUP_MAX_FRAMES: u64 = 50;

    pub fn new(max_cached_groups: usize) -> Self {
        Self::with_initial_group(max_cached_groups, GroupId(0))
    }

    /// MSF-02 §6.1. Each new client or server publication gets a disjoint
    /// group range even if its wall clock regresses. A process restart only
    /// has the Unix microsecond anchor, not the previous process's counter.
    pub fn for_publication(
        max_cached_groups: usize,
        started_at: SystemTime,
    ) -> MoqAdapterResult<Self> {
        static NEXT_GROUP: AtomicU64 = AtomicU64::new(0);
        let groups = PublicationGroups::reserve(&NEXT_GROUP, started_at)?;
        Ok(Self::with_groups(max_cached_groups, groups))
    }

    /// Seed all tracks from the owner's next unused group across publication
    /// generations. The owner must never attach two clocks to the same name.
    pub fn with_initial_group(max_cached_groups: usize, initial_group: GroupId) -> Self {
        Self::with_groups(
            max_cached_groups,
            PublicationGroups {
                first: initial_group,
                last: GroupId(u64::MAX),
                allocator: None,
            },
        )
    }

    fn with_groups(max_cached_groups: usize, groups: PublicationGroups) -> Self {
        Self {
            groups,
            config: CatalogConfig::default(),
            catalog_cache: TrackCache::new(1),
            video_group: None,
            video_next_obj: ObjectId(0),
            video_window: MediaWindow::default(),
            audio_window: MediaWindow::default(),
            video_cadence: VideoCadence::default(),
            need_video_keyframe: true,
            video_cache: TrackCache::new(max_cached_groups),
            audio_group: None,
            audio_next_obj: ObjectId(0),
            audio_cache: TrackCache::new(max_cached_groups),
        }
    }

    /// Drop only expired media history. A quiet publisher still owns its
    /// latest catalog, open group counters and last published locations.
    pub fn expire_media(&mut self, now: Instant) {
        self.video_cache.expire(now);
        self.audio_cache.expire(now);
    }

    /// Earliest history expiry across both media tracks. Wake the owner at
    /// this instant even if the publisher has stopped supplying frames.
    pub fn media_deadline(&self) -> Option<Instant> {
        self.video_cache
            .deadline()
            .into_iter()
            .chain(self.audio_cache.deadline())
            .min()
    }

    pub fn latest_catalog_object(&self) -> Option<&PackagedMoqObject> {
        self.catalog_cache.last()
    }

    fn cache(&self, track: MoqStandardTrackKind) -> &TrackCache {
        match track {
            MoqStandardTrackKind::Catalog => &self.catalog_cache,
            MoqStandardTrackKind::Video => &self.video_cache,
            MoqStandardTrackKind::Audio => &self.audio_cache,
        }
    }

    /// Last published location, independent of whether its bytes are cached.
    pub fn largest_location(&self, track: MoqStandardTrackKind) -> Option<Location> {
        self.cache(track).largest()
    }

    /// Inclusive first and last retained locations. The first group may have
    /// lost its prefix to the age, byte or object limit.
    pub fn cached_range(&self, track: MoqStandardTrackKind) -> Option<(Location, Location)> {
        self.cache(track).retained()
    }

    /// Inclusive high-water mark of the objects removed by this publisher.
    /// Absence means no object has been evicted in this publication.
    pub fn evicted_through(&self, track: MoqStandardTrackKind) -> Option<Location> {
        self.cache(track).evicted_through()
    }

    /// Freeze the available objects and the exact known history boundary
    /// together, before the live cursor can advance or evict another group.
    pub fn fetch_window(
        &self,
        track: MoqStandardTrackKind,
        start: Location,
        end: Location,
    ) -> FetchWindow {
        let open_group = match track {
            MoqStandardTrackKind::Catalog => None,
            MoqStandardTrackKind::Audio => self.audio_group,
            MoqStandardTrackKind::Video => self.video_group,
        };
        self.cache(track)
            .window(start, end, self.groups.first, open_group)
    }

    /// Bootstrap a subscriber from the current group. Closed groups remain available to FETCH.
    pub fn latest_cached_group(&self, track: MoqStandardTrackKind) -> Vec<PackagedMoqObject> {
        if track == MoqStandardTrackKind::Audio
            && self.audio_cache.last().map(|g| g.group_id) != self.audio_group
        {
            return Vec::new();
        }
        self.final_cached_group(track)
    }

    /// At EOF there will be no next audio object. A video keyframe may have
    /// closed the last populated audio group, leaving its successor empty.
    /// Use this only for the initial delivery of an already ended track.
    pub fn final_cached_group(&self, track: MoqStandardTrackKind) -> Vec<PackagedMoqObject> {
        self.cache(track).complete_last_group()
    }

    /// Stop advertising a retired audio configuration. Existing video locations
    /// stay intact and a future audio track starts in a fresh group.
    pub fn withdraw_audio(&mut self, now: Instant) -> MoqAdapterResult<Vec<MoqEgressEvent>> {
        self.expire_media(now);
        self.check_audio_boundary()?;
        let mut events = self.update_catalog(|c| {
            c.audio_config = None;
            c.audio_extradata = None;
        })?;
        self.audio_cache.withdraw();
        self.finish_audio_group(&mut events);
        Ok(events)
    }

    /// Retire the video track without changing the location of any audio object.
    /// A subsequent video keyframe starts above the retired location.
    pub fn withdraw_video(&mut self, now: Instant) -> MoqAdapterResult<Vec<MoqEgressEvent>> {
        self.expire_media(now);
        let mut events = self.update_catalog(|c| {
            c.video_config = None;
            c.video_extradata = None;
            c.measured_fps = None;
        })?;
        self.video_cache.withdraw();
        if let Some(group_id) = self.video_group.take() {
            events.push(MoqEgressEvent::GroupEnded {
                track: MoqStandardTrackKind::Video,
                group_id,
            });
        }
        self.video_next_obj = ObjectId(0);
        self.video_cadence = VideoCadence::default();
        self.need_video_keyframe = true;
        Ok(events)
    }

    fn check_audio_boundary(&mut self) -> MoqAdapterResult<()> {
        if self.audio_next_obj.0 > 0 {
            self.groups.check_successor(self.audio_group)?;
        }
        Ok(())
    }

    fn finish_audio_group(&mut self, out: &mut Vec<MoqEgressEvent>) {
        if let Some(group_id) = self.audio_group
            && self.audio_next_obj.0 > 0
        {
            out.push(MoqEgressEvent::GroupEnded {
                track: MoqStandardTrackKind::Audio,
                group_id,
            });
            self.audio_group = Some(self.groups.successor(group_id));
            self.audio_next_obj = ObjectId(0);
        }
    }

    /// Convert an incoming [`MediaFrame`] from `StreamCenter` into zero or more [`MoqEgressEvent`]s.
    pub fn push_frame(
        &mut self,
        now: Instant,
        frame: &MediaFrame,
    ) -> MoqAdapterResult<Vec<MoqEgressEvent>> {
        self.expire_media(now);
        let mut out = Vec::new();

        match frame {
            MediaFrame::Metadata { metadata, .. } => {
                out.extend(self.update_catalog(|c| c.metadata = Some((**metadata).clone()))?);
            }
            MediaFrame::VideoConfig { config, .. } => {
                if self
                    .config
                    .video_config
                    .as_ref()
                    .is_none_or(|active| !active.same_decoder_config(config))
                {
                    out.extend(self.update_catalog(|c| {
                        c.video_config = Some((**config).clone());
                        c.measured_fps = None;
                    })?);
                    self.video_cadence = VideoCadence::default();
                    self.need_video_keyframe = true;
                }
            }
            MediaFrame::AudioConfig { config, .. } => {
                if self
                    .config
                    .audio_config
                    .as_ref()
                    .is_none_or(|active| !active.same_stream_config(config))
                {
                    self.check_audio_boundary()?;
                    out.extend(self.update_catalog(|c| c.audio_config = Some((**config).clone()))?);
                    self.finish_audio_group(&mut out);
                }
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if payload.codec_id() != frame_info.codec_id {
                    return Err(MoqAdapterError::UnsupportedCodec(
                        "mismatched_video_payload",
                    ));
                }
                if !supports_video_codec(frame_info.codec_id) {
                    return Err(MoqAdapterError::UnsupportedVideoCodec);
                }
                let is_key = frame.is_video_key_frame();
                if self.need_video_keyframe && !is_key {
                    return Err(MoqAdapterError::UnsupportedCodec("missing_group_keyframe"));
                }
                let previous = self
                    .video_group
                    .or_else(|| self.video_cache.evicted_through().map(|l| l.group));
                if is_key {
                    self.groups.check_successor(previous)?;
                    self.check_audio_boundary()?;
                } else if self.video_next_obj.0 == u64::MAX {
                    return Err(MoqAdapterError::LocationExhausted);
                }
                let inferred = if self.config.video_config.is_none() {
                    match payload {
                        VideoFrameUnit::Vp8 { frame: vp8_raw } => {
                            let cfg = Vp8Frame::decode_exact(vp8_raw.clone())?
                                .header
                                .keyframe()
                                .map(Vp8VideoConfig::from_keyframe_header)
                                .unwrap_or_default();
                            Some(VideoConfig::Vp8(cfg))
                        }
                        VideoFrameUnit::Vp9 { frame: vp9_raw } => {
                            let header = inspect_vp9_sample(vp9_raw)?;
                            let cfg = header
                                .intra_info()
                                .map(|i| Vp9VideoConfig::from_intra_info(header.profile, i))
                                .transpose()?
                                .unwrap_or_default();
                            Some(VideoConfig::Vp9(cfg))
                        }
                        VideoFrameUnit::Av1 { frame: av1_raw } => {
                            let info = inspect_av1_sample(av1_raw.clone())?;
                            let cfg = if let Some(seq) = info.sequence_header {
                                let obus = info.sequence_header_obu.map(|o| encode_av1_obus(&[o]));
                                Av1VideoConfig::from_sequence_header(&seq, obus)?
                            } else {
                                Av1VideoConfig::default()
                            };
                            Some(VideoConfig::from(cfg))
                        }
                        VideoFrameUnit::H264 { .. } | VideoFrameUnit::Hevc { .. } => None,
                        VideoFrameUnit::Vvc { .. } | VideoFrameUnit::Av2 { .. } => {
                            return Err(MoqAdapterError::UnsupportedVideoCodec);
                        }
                    }
                } else {
                    None
                };

                if self
                    .config
                    .video_config
                    .as_ref()
                    .or(inferred.as_ref())
                    .map(codec_common::video::VideoCodecCommon::from)
                    != Some(frame_info.codec_id)
                {
                    return Err(crate::errors::MoqAdapterError::UnsupportedCodec(
                        "missing_video_config",
                    ));
                }
                // Prepare all fallible bytes before allocating a location or ending a group.
                let avcc_bytes = payload.encode_with_to_bytes(NaluPackaging::LengthPrefixed {
                    len_bytes: crate::codec_bridge::MOQ_NAL_WIDTH,
                })?;
                let dts = frame_info.timestamp.dts();
                let charge =
                    self.video_window
                        .prepare(dts, avcc_bytes.len(), VIDEO_BYTES_PER_SECOND)?;
                let mut cadence = self.video_cadence;
                let measured = cadence.observe(dts, self.config.measured_fps);
                if inferred.is_some() || measured.is_some() {
                    out.extend(self.update_catalog(|cfg| {
                        if let Some(video) = inferred {
                            cfg.video_config = Some(video);
                        }
                        if let Some(fps) = measured {
                            cfg.measured_fps = Some(fps);
                        }
                    })?);
                }
                self.video_cadence = cadence;
                self.video_window.commit(charge);
                self.need_video_keyframe = false;
                // Align audio group boundary with new video GOP
                if is_key {
                    self.finish_audio_group(&mut out);
                }
                let group_id = match (self.video_group, is_key) {
                    (None, _) => {
                        let g =
                            previous.map_or(self.groups.first, |prev| self.groups.successor(prev));
                        self.video_group = Some(g);
                        self.video_next_obj = ObjectId(0);
                        g
                    }
                    (Some(prev), true) => {
                        out.push(MoqEgressEvent::GroupEnded {
                            track: MoqStandardTrackKind::Video,
                            group_id: prev,
                        });
                        let next_g = self.groups.successor(prev);
                        self.video_group = Some(next_g);
                        self.video_next_obj = ObjectId(0);
                        next_g
                    }
                    (Some(cur), false) => cur,
                };

                let obj_id = self.video_next_obj;
                self.video_next_obj = obj_id.next();

                let mut props = media_properties(frame_info.timestamp.pts());
                let marking = if is_key {
                    VideoFrameMarking::keyframe()
                } else {
                    VideoFrameMarking::delta_frame(false)
                };
                props.push(LocProperty::VideoFrameMarking(marking));
                // §12.2: a mutable initialization is a repeated Object
                // property. A joiner can decode any complete cached group.
                if obj_id.0 == 0
                    && let Some(cfg_bytes) = &self.config.video_extradata
                {
                    props.push(LocProperty::VideoConfig(cfg_bytes.clone()));
                }

                props.sort_by_key(LocProperty::id);
                let prio = if is_key {
                    PublisherPriority(96)
                } else {
                    MoqStandardTrackKind::Video.default_publisher_priority()
                };

                let obj = PackagedMoqObject {
                    track: MoqStandardTrackKind::Video,
                    group_id,
                    object_id: obj_id,
                    publisher_priority: prio,
                    properties: props,
                    payload: avcc_bytes,
                    is_keyframe: is_key,
                };
                self.video_cache.push_media(now, &obj);
                out.push(MoqEgressEvent::Object(obj));
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if !supports_audio_codec(frame_info.codec_id) {
                    return Err(MoqAdapterError::UnsupportedAudioCodec);
                }
                let charge = self.audio_window.prepare(
                    frame_info.timestamp_nano,
                    payload.len(),
                    AUDIO_BYTES_PER_SECOND,
                )?;
                if self.video_group.is_none()
                    && self.audio_next_obj.0 >= Self::AUDIO_ONLY_GROUP_MAX_FRAMES
                {
                    self.check_audio_boundary()?;
                } else if self.audio_next_obj.0 == u64::MAX {
                    return Err(MoqAdapterError::LocationExhausted);
                }
                // Only Opus can bootstrap a catalog from a raw sample. AAC must
                // wait for a fresh ASC after withdrawal, before allocating an object.
                match &self.config.audio_config {
                    Some(cfg) if AudioCodecCommon::from(cfg) != frame_info.codec_id => {
                        return Err(MoqAdapterError::UnsupportedCodec("audio_codec"));
                    }
                    Some(_) => {}
                    None if frame_info.codec_id == AudioCodecCommon::OPUS => {
                        out.extend(self.update_catalog(|c| {
                            c.audio_config =
                                Some(AudioConfig::Opus(codec_common::audio::OpusConfig {
                                    sample_rate: frame_info.format.sample_rate,
                                    channels: frame_info.format.channels,
                                    ..Default::default()
                                }))
                        })?);
                    }
                    None => return Err(MoqAdapterError::UnsupportedCodec("missing_audio_config")),
                }

                self.audio_window.commit(charge);
                let group_id = match self.audio_group {
                    None => {
                        let g = self.video_group.unwrap_or(self.groups.first);
                        self.audio_group = Some(g);
                        self.audio_next_obj = ObjectId(0);
                        g
                    }
                    Some(cur)
                        if self.video_group.is_none()
                            && self.audio_next_obj.0 >= Self::AUDIO_ONLY_GROUP_MAX_FRAMES =>
                    {
                        out.push(MoqEgressEvent::GroupEnded {
                            track: MoqStandardTrackKind::Audio,
                            group_id: cur,
                        });
                        let next_g = self.groups.successor(cur);
                        self.audio_group = Some(next_g);
                        self.audio_next_obj = ObjectId(0);
                        next_g
                    }
                    Some(cur) => cur,
                };

                let obj_id = self.audio_next_obj;
                self.audio_next_obj = obj_id.next();

                let mut props = media_properties(frame_info.timestamp_nano);
                if obj_id.0 == 0
                    && let Some(cfg_bytes) = &self.config.audio_extradata
                {
                    props.push(LocProperty::AudioConfig(cfg_bytes.clone()));
                }

                props.sort_by_key(LocProperty::id);
                let obj = PackagedMoqObject {
                    track: MoqStandardTrackKind::Audio,
                    group_id,
                    object_id: obj_id,
                    publisher_priority: MoqStandardTrackKind::Audio.default_publisher_priority(),
                    properties: props,
                    payload: payload.clone(),
                    is_keyframe: true,
                };
                self.audio_cache.push_media(now, &obj);
                out.push(MoqEgressEvent::Object(obj));
            }
        }

        Ok(out)
    }

    fn update_catalog(
        &mut self,
        change: impl FnOnce(&mut CatalogConfig),
    ) -> MoqAdapterResult<Vec<MoqEgressEvent>> {
        let mut staged = self.config.clone();
        change(&mut staged);
        let mut snap = MsfCatalog::default();
        let metadata = staged.metadata.as_ref();
        if let Some(vcfg) = &staged.video_config {
            let fps = metadata
                .and_then(|m| m.frame_rate)
                .filter(|fps| fps.is_finite() && *fps > 0.)
                .or(staged.measured_fps);
            // Script metadata can describe an earlier picture or another
            // layer. VP dimensions belong to this layer's configuration.
            let size =
                metadata.filter(|_| !matches!(vcfg, VideoConfig::Vp8(_) | VideoConfig::Vp9(_)));
            let (mut track, extra) = build_video_msf_track(
                vcfg,
                size.and_then(|m| m.width),
                size.and_then(|m| m.height),
                fps,
                None,
            )?;
            track.avg_bitrate = measured_bitrate(
                metadata.and_then(|m| m.video_data_rate),
                VIDEO_BYTES_PER_SECOND,
            );
            // A VP8 declaration can stand on its own before the first
            // picture only if it reconstructs the entire decoder config.
            // Preserve explicit levels and colour fields that differ from
            // the dimension-derived defaults in the object property.
            let extra = if matches!(vcfg, VideoConfig::Vp8(_))
                && vcfg.dimensions().is_some()
                && decode_video_config_from_track(&track, None)?
                    .is_some_and(|derived| derived.same_decoder_config(vcfg))
            {
                None
            } else {
                extra
            };
            if let Some(bytes) = &extra {
                LocProperty::VideoConfig(bytes.clone()).to_raw()?;
                track.init_ref = Some("video-config".into());
                snap.init_data_list.push(MsfInitData {
                    id: "video-config".into(),
                    source: MsfInitSource::ObjectProperty(LocProperty::ID_VIDEO_CONFIG),
                });
            }
            staged.video_extradata = extra;
            snap.tracks.push(track);
        }
        if let Some(acfg) = &staged.audio_config {
            let (mut track, extra) = build_audio_msf_track(acfg, None)?;
            track.avg_bitrate = measured_bitrate(
                metadata.and_then(|m| m.audio_data_rate),
                AUDIO_BYTES_PER_SECOND,
            );
            if let Some(bytes) = &extra {
                LocProperty::AudioConfig(bytes.clone()).to_raw()?;
                track.init_ref = Some("audio-config".into());
                snap.init_data_list.push(MsfInitData {
                    id: "audio-config".into(),
                    source: MsfInitSource::ObjectProperty(LocProperty::ID_AUDIO_CONFIG),
                });
            }
            staged.audio_extradata = extra;
            snap.tracks.push(track);
        }
        if snap.tracks.is_empty() && self.latest_catalog_object().is_none() {
            self.config = staged;
            return Ok(Vec::new());
        }

        let payload_vec = MsfCatalogDocument::Snapshot(snap).to_json_vec()?;
        let payload = Bytes::from(payload_vec);

        // Deduplicate identical declarations, still committing changed
        // object-scoped configuration for the next group.
        if let Some(prev) = self.latest_catalog_object()
            && prev.payload == payload
        {
            self.config = staged;
            return Ok(Vec::new());
        }
        let previous = self.catalog_cache.largest().map(|loc| loc.group);
        self.groups.check_successor(previous)?;
        self.config = staged;

        let mut events = Vec::with_capacity(2);
        let group_id = match previous {
            None => self.groups.first,
            Some(prev) => {
                events.push(MoqEgressEvent::GroupEnded {
                    track: MoqStandardTrackKind::Catalog,
                    group_id: prev,
                });
                self.groups.successor(prev)
            }
        };

        let obj = PackagedMoqObject {
            track: MoqStandardTrackKind::Catalog,
            group_id,
            object_id: ObjectId(0),
            publisher_priority: MoqStandardTrackKind::Catalog.default_publisher_priority(),
            properties: Vec::new(),
            payload,
            is_keyframe: true,
        };
        self.catalog_cache.push_catalog(&obj);
        events.push(MoqEgressEvent::Object(obj));
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
        video::{VideoCodecCommon, VideoFrameInfo},
    };

    use super::*;
    use MoqStandardTrackKind::{Audio, Catalog, Video};

    #[test]
    fn av2_cannot_be_sent_under_a_cached_vp8_catalog() {
        use codec_common::video::reader::parse_to_nal_units;
        let now = Instant::now();
        let mut egress = MoqEgressEngine::default();
        let mut sample = keyframe();
        egress.push_frame(now, &sample).unwrap();
        let cached = egress.latest_cached_group(Video);
        assert_eq!(cached.len(), 1);
        let data = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
        let MediaFrame::Video { payload, .. } = &mut sample else {
            unreachable!()
        };
        *payload = parse_to_nal_units(&data[44..286], VideoCodecCommon::AV2, None).unwrap();
        assert!(matches!(
            egress.push_frame(now, &sample),
            Err(MoqAdapterError::UnsupportedCodec(
                "mismatched_video_payload"
            ))
        ));
        assert_eq!(egress.latest_cached_group(Video), cached);
    }

    #[test]
    fn reservations_follow_the_clock_without_reusing_groups_on_clock_regression() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let start = UNIX_EPOCH + Duration::from_micros(1280);
        let first = PublicationGroups::reserve(&NEXT, start).unwrap();
        assert_eq!(first.first, GroupId(1280));
        let same = PublicationGroups::reserve(&NEXT, start).unwrap();
        let earlier = PublicationGroups::reserve(&NEXT, UNIX_EPOCH).unwrap();
        assert_eq!(same.first, first.last.next());
        assert_eq!(earlier.first, same.last.next());
        let future = earlier.last.0 + 1 + PublicationGroups::RESERVATION;
        let later =
            PublicationGroups::reserve(&NEXT, UNIX_EPOCH + Duration::from_micros(future)).unwrap();
        assert_eq!(later.first, GroupId(future));
    }

    #[test]
    fn a_burst_of_short_publications_does_not_outpace_a_fresh_process_clock() {
        static BEFORE: AtomicU64 = AtomicU64::new(0);
        static AFTER: AtomicU64 = AtomicU64::new(0);
        let at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut last = GroupId(0);
        for _ in 0..1_000 {
            let session = PublicationGroups::reserve(&BEFORE, at).unwrap();
            assert!(session.first > last);
            last = session.first;
        }
        let fresh = PublicationGroups::reserve(&AFTER, at + Duration::from_secs(1)).unwrap();
        assert!(fresh.first > last);
    }

    #[test]
    fn long_publications_skip_other_owners_only_at_run_boundaries() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut a = PublicationGroups::reserve(&NEXT, UNIX_EPOCH).unwrap();
        let mut b = PublicationGroups::reserve(&NEXT, UNIX_EPOCH).unwrap();
        let (last_a, last_b) = (a.last, b.last);
        a.check_successor(Some(last_a)).unwrap();
        b.check_successor(Some(last_b)).unwrap();
        assert_eq!(a.successor(last_a), last_b.next());
        assert_eq!(b.successor(last_b), a.last.next());
        // A lagging audio track can finish the old run and rejoin video.
        assert_eq!(a.successor(a.first), a.first.next());
        assert_eq!(a.successor(last_a), last_b.next());
        let last = b.last;
        b.check_successor(Some(last)).unwrap();
        assert_eq!(b.successor(last), last.next());
    }

    #[test]
    fn exhausted_reservations_stop_before_advancing_any_track() {
        const FINAL: u64 = u64::MAX - PublicationGroups::RESERVATION + 1;
        static NEXT: AtomicU64 = AtomicU64::new(FINAL - PublicationGroups::RESERVATION);
        let last = PublicationGroups::reserve(&NEXT, UNIX_EPOCH).unwrap();
        assert_eq!(last.last, GroupId(FINAL - 1));
        assert!(matches!(
            PublicationGroups::reserve(&NEXT, UNIX_EPOCH),
            Err(MoqAdapterError::LocationExhausted)
        ));
        assert_eq!(NEXT.load(Ordering::Relaxed), FINAL);

        let now = Instant::now();
        let mut egress = MoqEgressEngine::with_groups(
            1,
            PublicationGroups {
                first: GroupId(8),
                last: GroupId(8),
                allocator: None,
            },
        );
        egress.push_frame(now, &keyframe()).unwrap();
        for frame in [audio(0), keyframe()] {
            assert!(matches!(
                egress.push_frame(now, &frame),
                Err(MoqAdapterError::LocationExhausted)
            ));
        }
        for track in [Catalog, Video] {
            assert_eq!(egress.largest_location(track).unwrap().group, GroupId(8));
        }
        assert!(egress.largest_location(Audio).is_none());
    }

    #[test]
    fn cadence_averages_variable_frames_and_limits_rate_changes_to_media_seconds() {
        let mut cadence = VideoCadence::default();
        let mut dts = 0;
        assert_eq!(cadence.observe(dts, None), None);
        // Alternating 25 and 75 ms averages 20 fps. The first interval
        // and the median of the first three would both suggest 40 fps.
        for i in 1..=20 {
            dts += if i % 2 == 0 { 75_000_000 } else { 25_000_000 };
            assert_eq!(cadence.observe(dts, None), (i == 20).then_some(20.));
        }
        // A short/long jitter pair and sub-percent variation should
        // leave the catalog group unchanged.
        for duration in [10_000_000, 90_000_000].into_iter().chain([50_200_000; 18]) {
            dts += duration;
            assert_eq!(cadence.observe(dts, Some(20.)), None);
        }
        for i in 1..=25 {
            dts += 40_000_000;
            assert_eq!(cadence.observe(dts, Some(20.)), (i == 25).then_some(25.));
        }
    }

    #[test]
    fn cadence_ignores_duplicates_and_restarts_on_clock_regression() {
        let mut cadence = VideoCadence::default();
        for ms in [100, 140, 180, 0, 40, 40, 80] {
            assert_eq!(cadence.observe(ms * 1_000_000, None), None);
        }
        assert_eq!(cadence.observe(120_000_000, None), Some(25.));
    }

    #[test]
    fn media_window_keeps_a_rolling_second_and_rejects_without_advancing() {
        let mut window = MediaWindow::default();
        window.commit(window.prepare(100, 6, 10).unwrap());
        window.commit(window.prepare(1_000_000_099, 4, 10).unwrap());
        assert!(window.prepare(1_000_000_099, 1, 10).is_err());
        assert!(window.prepare(2_000_000_100, 11, 10).is_err());
        assert!(window.prepare(50, 1, 10).is_err());
        window.commit(window.prepare(1_000_000_100, 6, 10).unwrap());
        assert_eq!(window.bytes, 10);
        assert_eq!(window.samples.len(), 2);
        assert_eq!(pts_micros(1_499), 1);
        assert_eq!(pts_micros(1_500), 2);
        assert_eq!(pts_micros(u64::MAX), 18_446_744_073_709_552);
    }

    fn audio(ns: u64) -> MediaFrame {
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ns,
            ),
            payload: Bytes::from_static(b"audio"),
        }
    }

    fn keyframe() -> MediaFrame {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(10),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[0x30, 0, 0, 0x9d, 1, 0x2a, 64, 0, 64, 0, 0]),
            },
        }
    }

    #[test]
    fn quiet_media_expires_at_each_track_deadline_without_expiring_the_catalog() {
        let start = Instant::now();
        let second = start + Duration::from_secs(4);
        let due = start + Duration::from_secs(30);
        let mut egress = MoqEgressEngine::default();
        assert_eq!(egress.media_deadline(), None);
        egress.push_frame(start, &audio(0)).unwrap();
        egress.push_frame(second, &keyframe()).unwrap();
        let catalog = egress.latest_catalog_object().unwrap().clone();
        let history = egress.fetch_window(Audio, Location::ZERO, Location::ZERO);
        assert!(history.ends_group(GroupId(0)));
        assert_eq!(egress.media_deadline(), Some(due));
        egress.expire_media(due - Duration::from_nanos(1));
        assert_eq!(egress.final_cached_group(Audio), history.objects());
        egress.expire_media(due);
        assert_eq!(egress.cached_range(Audio), None);
        assert_eq!(egress.media_deadline(), Some(second + MAX_CACHED_MEDIA_AGE));
        assert_eq!(egress.latest_cached_group(Video).len(), 1);
        egress.expire_media(second + MAX_CACHED_MEDIA_AGE);
        for kind in [Audio, Video] {
            assert_eq!(egress.cached_range(kind), None);
            assert_eq!(egress.largest_location(kind), Some(Location::ZERO));
            assert_eq!(egress.evicted_through(kind), Some(Location::ZERO));
            let gone = egress.fetch_window(kind, Location::ZERO, Location::ZERO);
            assert_eq!(gone.gone(), Some((Location::ZERO, Location::ZERO)));
            assert!(gone.objects().is_empty());
        }
        assert_eq!(history.gone(), None);
        assert_eq!(history.objects().len(), 1);
        assert!(history.ends_group(GroupId(0)));
        assert_eq!(egress.media_deadline(), None);
        assert_eq!(egress.latest_cached_group(Catalog), [catalog]);
    }

    #[test]
    fn push_expires_only_the_old_prefix_of_an_open_group() {
        let start = Instant::now();
        let later = start + Duration::from_secs(7);
        let mut egress = MoqEgressEngine::default();
        // The same media timestamp can appear repeatedly during replay.
        egress.push_frame(start, &audio(0)).unwrap();
        egress.push_frame(later, &audio(0)).unwrap();
        let first = egress.latest_cached_group(Audio);
        let second = first[1].location();
        egress
            .push_frame(start + MAX_CACHED_MEDIA_AGE, &audio(0))
            .unwrap();
        let last = Location {
            group: GroupId(0),
            object: ObjectId(2),
        };
        assert_eq!(egress.cached_range(Audio), Some((second, last)));
        assert_eq!(egress.media_deadline(), Some(later + MAX_CACHED_MEDIA_AGE));
        assert!(egress.latest_cached_group(Audio).is_empty());
        assert!(egress.final_cached_group(Audio).is_empty());
        let window = egress.fetch_window(Audio, Location::ZERO, last);
        assert_eq!(window.gone(), Some((Location::ZERO, Location::ZERO)));
        assert_eq!(window.objects()[0], first[1]);
        assert_eq!(window.objects()[1].location(), last);
        egress.expire_media(later + MAX_CACHED_MEDIA_AGE);
        assert_eq!(egress.cached_range(Audio), Some((last, last)));
        assert_eq!(window.objects().len(), 2);
    }

    #[test]
    fn withdrawing_video_preserves_audio_groups_and_never_reuses_video_locations() {
        let now = Instant::now();
        let mut engine = MoqEgressEngine::with_initial_group(2, GroupId(9));
        engine.push_frame(now, &keyframe()).unwrap();
        engine.push_frame(now, &audio(0)).unwrap();
        let retired = engine.largest_location(Video).unwrap();
        let kept = engine.latest_cached_group(Audio);
        let events = engine.withdraw_video(now).unwrap();
        assert!(events.contains(&MoqEgressEvent::GroupEnded {
            track: Video,
            group_id: retired.group,
        }));
        assert!(engine.latest_cached_group(Video).is_empty());
        assert!(
            engine
                .fetch_window(Video, retired, retired)
                .objects()
                .is_empty()
        );
        assert_eq!(engine.evicted_through(Video), Some(retired));
        assert_eq!(engine.latest_cached_group(Audio), kept);
        assert!(engine.withdraw_video(now).unwrap().is_empty());
        for index in 1..=MoqEgressEngine::AUDIO_ONLY_GROUP_MAX_FRAMES {
            engine.push_frame(now, &audio(index * 20_000_000)).unwrap();
        }
        assert_eq!(engine.latest_cached_group(Audio)[0].group_id, GroupId(10));
        engine.push_frame(now, &keyframe()).unwrap();
        assert_eq!(engine.latest_cached_group(Video)[0].group_id, GroupId(10));
    }

    #[test]
    fn withdrawing_audio_also_retires_overdue_video_history() {
        let start = Instant::now();
        let mut egress = MoqEgressEngine::default();
        egress.push_frame(start, &keyframe()).unwrap();
        egress
            .push_frame(start + Duration::from_secs(1), &audio(0))
            .unwrap();
        assert_eq!(egress.media_deadline(), Some(start + MAX_CACHED_MEDIA_AGE));
        egress.withdraw_audio(start + MAX_CACHED_MEDIA_AGE).unwrap();
        assert_eq!(egress.media_deadline(), None);
        assert_eq!(egress.evicted_through(Video), Some(Location::ZERO));
        assert_eq!(egress.largest_location(Video), Some(Location::ZERO));
        assert!(egress.latest_catalog_object().is_some());
    }

    #[test]
    fn audio_group_closed_by_video_keyframe_is_fetchable_but_not_live() {
        let now = Instant::now();
        let mut egress = MoqEgressEngine::default();
        let kind = MoqStandardTrackKind::Audio;
        egress.push_frame(now, &audio(0)).unwrap();
        let first = egress.latest_cached_group(kind);
        assert_eq!(first.len(), 1);
        let events = egress.push_frame(now, &keyframe()).unwrap();
        assert!(events.contains(&MoqEgressEvent::GroupEnded {
            track: kind,
            group_id: GroupId(0)
        }));
        assert!(egress.latest_cached_group(kind).is_empty());
        assert_eq!(egress.final_cached_group(kind), first);
        assert_eq!(
            egress
                .fetch_window(kind, Location::ZERO, Location::ZERO)
                .objects(),
            first
        );
        egress.push_frame(now, &audio(20_000_000)).unwrap();
        assert_eq!(egress.latest_cached_group(kind)[0].group_id, GroupId(1));
    }
}
