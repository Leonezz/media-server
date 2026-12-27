use std::{collections::VecDeque, num::NonZeroU64};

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
    msf::{MSF_CATALOG_VERSION, MsfCatalog, MsfCatalogDocument},
    primitives::{FullTrackName, GroupId, Location, ObjectId, PublisherPriority, RequestId},
    transport::{messages::FetchMode, params::SubscriptionFilter},
};
use tokio_util::bytes::Bytes;
use wire_codec::{NaluPackaging, WireDecode, WireEncodeWith};

use crate::{
    codec_bridge::{build_audio_msf_track, build_video_msf_track, supports_audio_codec},
    errors::{MoqAdapterError, MoqAdapterResult},
};

/// Resolve relative boundaries once, at subscription time. The same window
/// governs cached objects, live delivery, and any dependent Joining FETCH.
#[derive(Debug, Clone, Copy)]
pub struct SubscriptionRange {
    start: Location,
    end_group: Option<GroupId>,
}

impl SubscriptionRange {
    pub fn new(filter: SubscriptionFilter, latest: Option<Location>) -> Self {
        let (start, end_group) = match filter {
            SubscriptionFilter::NextGroupStart => (
                latest.map_or(Location::ZERO, |last| Location {
                    group: last.group.next(),
                    object: ObjectId(0),
                }),
                None,
            ),
            SubscriptionFilter::LatestObject => (Location::ZERO, None),
            SubscriptionFilter::AbsoluteStart { start } => (start, None),
            SubscriptionFilter::AbsoluteRange { start, end_group } => (start, Some(end_group)),
        };
        Self { start, end_group }
    }

    pub fn permits(&self, first: Location, last: Location) -> bool {
        self.start <= first && first <= last && self.end_group.is_none_or(|end| last.group <= end)
    }

    pub fn includes(&self, object: &PackagedMoqObject) -> bool {
        let location = Location {
            group: object.group_id,
            object: object.object_id,
        };
        self.permits(location, location)
    }
}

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

    pub const fn default_publisher_priority(self) -> PublisherPriority {
        match self {
            Self::Catalog => PublisherPriority(0),
            Self::Audio => PublisherPriority(32),
            Self::Video => PublisherPriority(128),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackagedMoqObject {
    pub track: MoqStandardTrackKind,
    pub group_id: GroupId,
    pub object_id: ObjectId,
    pub publisher_priority: PublisherPriority,
    pub properties: Vec<LocProperty>,
    pub payload: Bytes,
    pub is_keyframe: bool,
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

#[derive(Debug, Clone)]
struct CachedGroup {
    group_id: GroupId,
    objects: Vec<PackagedMoqObject>,
}

#[derive(Debug, Default, Clone)]
struct CatalogConfig {
    video_config: Option<VideoConfig>,
    video_extradata: Option<Bytes>,
    audio_config: Option<AudioConfig>,
    metadata: Option<StreamMetadata>,
}

/// Pure synchronous Sans-I/O egress packager converting [`MediaFrame`]s into MSF Catalog + LOC Objects,
/// with bounded recent-group caching to serve standalone and joining `FETCH` requests deterministically.
#[derive(Debug)]
pub struct MoqEgressEngine {
    max_cached_groups: usize,
    config: CatalogConfig,
    catalog_group: Option<GroupId>,
    latest_catalog_object: Option<PackagedMoqObject>,

    video_group: Option<GroupId>,
    video_next_obj: ObjectId,
    pending_inline_video_config: Option<Bytes>,
    video_cache: VecDeque<CachedGroup>,

    audio_group: Option<GroupId>,
    audio_next_obj: ObjectId,
    audio_frames_in_group: u64,
    audio_cache: VecDeque<CachedGroup>,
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
        Self {
            max_cached_groups: max_cached_groups.max(1),
            config: CatalogConfig::default(),
            catalog_group: None,
            latest_catalog_object: None,
            video_group: None,
            video_next_obj: ObjectId(0),
            pending_inline_video_config: None,
            video_cache: VecDeque::new(),
            audio_group: None,
            audio_next_obj: ObjectId(0),
            audio_frames_in_group: 0,
            audio_cache: VecDeque::new(),
        }
    }

    pub fn latest_catalog_object(&self) -> Option<&PackagedMoqObject> {
        self.latest_catalog_object.as_ref()
    }

    pub fn largest_location(&self, track: MoqStandardTrackKind) -> Option<Location> {
        match track {
            MoqStandardTrackKind::Catalog => {
                self.latest_catalog_object.as_ref().map(|o| Location {
                    group: o.group_id,
                    object: o.object_id,
                })
            }
            MoqStandardTrackKind::Video => self.video_cache.back().and_then(|g| {
                g.objects.last().map(|o| Location {
                    group: g.group_id,
                    object: o.object_id,
                })
            }),
            MoqStandardTrackKind::Audio => self.audio_cache.back().and_then(|g| {
                g.objects.last().map(|o| Location {
                    group: g.group_id,
                    object: o.object_id,
                })
            }),
        }
    }

    /// Resolve a joining FETCH against this packager's latest object. The caller
    /// owns the request table and decides which subscriptions are eligible.
    pub fn joining_range(
        &self,
        mode: &FetchMode,
        subscribed_track: impl FnOnce(RequestId) -> Option<MoqStandardTrackKind>,
    ) -> Option<(MoqStandardTrackKind, Location, Location)> {
        let (kind, start, end) = match *mode {
            FetchMode::Standalone { .. } => return None,
            FetchMode::RelativeJoining {
                joining_request_id,
                joining_start_offset,
            } => {
                let kind = subscribed_track(joining_request_id)?;
                let end = self.largest_location(kind).unwrap_or(Location::ZERO);
                (
                    kind,
                    GroupId(end.group.0.saturating_sub(joining_start_offset)),
                    end,
                )
            }
            FetchMode::AbsoluteJoining {
                joining_request_id,
                joining_start_group,
            } => {
                let kind = subscribed_track(joining_request_id)?;
                (
                    kind,
                    joining_start_group,
                    self.largest_location(kind).unwrap_or(Location::ZERO),
                )
            }
        };
        Some((
            kind,
            Location {
                group: start,
                object: ObjectId(0),
            },
            end,
        ))
    }

    /// Retrieve cached objects in `[start, end]` inclusive for MOQT `FETCH` servicing.
    pub fn fetch_range(
        &self,
        track: MoqStandardTrackKind,
        start: Location,
        end: Location,
    ) -> Vec<PackagedMoqObject> {
        match track {
            MoqStandardTrackKind::Catalog => self
                .latest_catalog_object
                .iter()
                .filter(|o| {
                    let loc = Location {
                        group: o.group_id,
                        object: o.object_id,
                    };
                    loc >= start && loc <= end
                })
                .cloned()
                .collect(),
            MoqStandardTrackKind::Video => collect_cached_range(&self.video_cache, start, end),
            MoqStandardTrackKind::Audio => collect_cached_range(&self.audio_cache, start, end),
        }
    }

    /// Bootstrap a subscriber from the current group. Closed groups remain available to FETCH.
    pub fn latest_cached_group(&self, track: MoqStandardTrackKind) -> Vec<PackagedMoqObject> {
        if track == MoqStandardTrackKind::Audio
            && self.audio_cache.back().map(|g| g.group_id) != self.audio_group
        {
            return Vec::new();
        }
        self.final_cached_group(track)
    }

    /// At EOF there will be no next audio object. A video keyframe may have
    /// closed the last populated audio group, leaving its successor empty.
    /// Use this only for the initial delivery of an already ended track.
    pub fn final_cached_group(&self, track: MoqStandardTrackKind) -> Vec<PackagedMoqObject> {
        match track {
            MoqStandardTrackKind::Catalog => self.latest_catalog_object.iter().cloned().collect(),
            MoqStandardTrackKind::Video => self
                .video_cache
                .back()
                .map_or_else(Vec::new, |g| g.objects.clone()),
            MoqStandardTrackKind::Audio => self
                .audio_cache
                .back()
                .map_or_else(Vec::new, |g| g.objects.clone()),
        }
    }

    /// Stop advertising a retired audio configuration. Existing video locations
    /// stay intact and a future audio track starts in a fresh group.
    pub fn withdraw_audio(&mut self) -> MoqAdapterResult<Vec<MoqEgressEvent>> {
        let mut events = self.update_catalog(|c| c.audio_config = None)?;
        self.audio_cache.clear();
        self.finish_audio_group(&mut events);
        Ok(events)
    }

    fn finish_audio_group(&mut self, out: &mut Vec<MoqEgressEvent>) {
        if let Some(group_id) = self.audio_group
            && self.audio_frames_in_group > 0
        {
            out.push(MoqEgressEvent::GroupEnded {
                track: MoqStandardTrackKind::Audio,
                group_id,
            });
            self.audio_group = Some(group_id.next());
            self.audio_next_obj = ObjectId(0);
            self.audio_frames_in_group = 0;
        }
    }

    /// Convert an incoming [`MediaFrame`] from `StreamCenter` into zero or more [`MoqEgressEvent`]s.
    pub fn push_frame(&mut self, frame: &MediaFrame) -> MoqAdapterResult<Vec<MoqEgressEvent>> {
        let mut out = Vec::new();

        match frame {
            MediaFrame::Metadata { metadata, .. } => {
                out.extend(self.update_catalog(|c| c.metadata = Some((**metadata).clone()))?);
            }
            MediaFrame::VideoConfig { config, .. } => {
                out.extend(self.update_catalog(|c| c.video_config = Some((**config).clone()))?);
                self.pending_inline_video_config = self.config.video_extradata.clone();
            }
            MediaFrame::AudioConfig { config, .. } => {
                out.extend(self.update_catalog(|c| c.audio_config = Some((**config).clone()))?);
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if frame_info.codec_id != payload.codec_id() {
                    return Err(MoqAdapterError::UnsupportedCodec("video_payload_mismatch"));
                }
                if self.config.video_config.is_none() {
                    match payload {
                        VideoFrameUnit::Vp8 { frame: vp8_raw } => {
                            let cfg = Vp8Frame::decode_exact(vp8_raw.clone())?
                                .header
                                .keyframe()
                                .map(Vp8VideoConfig::from_keyframe_header)
                                .unwrap_or_default();
                            out.extend(self.update_catalog(|c| {
                                c.video_config = Some(VideoConfig::Vp8(cfg))
                            })?);
                        }
                        VideoFrameUnit::Vp9 { frame: vp9_raw } => {
                            let header = inspect_vp9_sample(vp9_raw)?;
                            let cfg = header
                                .intra_info()
                                .map(|i| Vp9VideoConfig::from_intra_info(header.profile, i))
                                .transpose()?
                                .unwrap_or_default();
                            out.extend(self.update_catalog(|c| {
                                c.video_config = Some(VideoConfig::Vp9(cfg))
                            })?);
                        }
                        VideoFrameUnit::Av1 { frame: av1_raw } => {
                            let info = inspect_av1_sample(av1_raw.clone())?;
                            let cfg = if let Some(seq) = info.sequence_header {
                                let obus = info.sequence_header_obu.map(|o| encode_av1_obus(&[o]));
                                Av1VideoConfig::from_sequence_header(&seq, obus)?
                            } else {
                                Av1VideoConfig::default()
                            };
                            out.extend(self.update_catalog(|c| {
                                c.video_config = Some(VideoConfig::from(cfg))
                            })?);
                        }
                        VideoFrameUnit::H264 { .. } | VideoFrameUnit::Hevc { .. } => {}
                        VideoFrameUnit::Vvc { .. } => {
                            return Err(MoqAdapterError::UnsupportedCodec("VVC"));
                        }
                        VideoFrameUnit::Av2 { .. } => {
                            return Err(MoqAdapterError::UnsupportedCodec("AV2"));
                        }
                    }
                }

                if self
                    .config
                    .video_config
                    .as_ref()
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
                let is_key = frame.is_video_key_frame();
                // Align audio group boundary with new video GOP
                if is_key {
                    self.finish_audio_group(&mut out);
                }
                let group_id = match (self.video_group, is_key) {
                    (None, _) => {
                        let g = GroupId(0);
                        self.video_group = Some(g);
                        self.video_next_obj = ObjectId(0);
                        g
                    }
                    (Some(prev), true) => {
                        out.push(MoqEgressEvent::GroupEnded {
                            track: MoqStandardTrackKind::Video,
                            group_id: prev,
                        });
                        let next_g = prev.next();
                        self.video_group = Some(next_g);
                        self.video_next_obj = ObjectId(0);
                        next_g
                    }
                    (Some(cur), false) => cur,
                };

                let obj_id = self.video_next_obj;
                self.video_next_obj = obj_id.next();

                let pts_us = frame_info.timestamp.pts() / 1_000;
                let mut props = Vec::with_capacity(4);
                if obj_id.0 == 0 {
                    props.push(LocProperty::Timescale(
                        NonZeroU64::new(LOC_MICROSECOND_TIMESCALE).unwrap(),
                    ));
                }
                let marking = if is_key {
                    VideoFrameMarking::keyframe()
                } else {
                    VideoFrameMarking::delta_frame(false)
                };
                props.push(LocProperty::VideoFrameMarking(marking));
                if is_key && let Some(cfg_bytes) = self.pending_inline_video_config.take() {
                    props.push(LocProperty::VideoConfig(cfg_bytes));
                }
                props.push(LocProperty::Timestamp(pts_us));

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
                push_to_group_cache(&mut self.video_cache, self.max_cached_groups, &obj);
                out.push(MoqEgressEvent::Object(obj));
            }
            MediaFrame::Audio {
                frame_info,
                payload,
            } => {
                if !supports_audio_codec(frame_info.codec_id) {
                    return Err(MoqAdapterError::UnsupportedAudioCodec);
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

                let group_id = match self.audio_group {
                    None => {
                        let g = self.video_group.unwrap_or(GroupId(0));
                        self.audio_group = Some(g);
                        self.audio_next_obj = ObjectId(0);
                        self.audio_frames_in_group = 0;
                        g
                    }
                    Some(cur)
                        if self.video_group.is_none()
                            && self.audio_frames_in_group >= Self::AUDIO_ONLY_GROUP_MAX_FRAMES =>
                    {
                        out.push(MoqEgressEvent::GroupEnded {
                            track: MoqStandardTrackKind::Audio,
                            group_id: cur,
                        });
                        let next_g = cur.next();
                        self.audio_group = Some(next_g);
                        self.audio_next_obj = ObjectId(0);
                        self.audio_frames_in_group = 0;
                        next_g
                    }
                    Some(cur) => cur,
                };

                let obj_id = self.audio_next_obj;
                self.audio_next_obj = obj_id.next();
                self.audio_frames_in_group += 1;

                let pts_us = frame_info.timestamp_nano / 1_000;
                let mut props = Vec::with_capacity(2);
                if obj_id.0 == 0 {
                    props.push(LocProperty::Timescale(
                        NonZeroU64::new(LOC_MICROSECOND_TIMESCALE).unwrap(),
                    ));
                }
                props.push(LocProperty::Timestamp(pts_us));

                let obj = PackagedMoqObject {
                    track: MoqStandardTrackKind::Audio,
                    group_id,
                    object_id: obj_id,
                    publisher_priority: MoqStandardTrackKind::Audio.default_publisher_priority(),
                    properties: props,
                    payload: payload.clone(),
                    is_keyframe: true,
                };
                push_to_group_cache(&mut self.audio_cache, self.max_cached_groups, &obj);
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
        let mut tracks = Vec::with_capacity(2);
        if let Some(vcfg) = &staged.video_config {
            let w = staged.metadata.as_ref().and_then(|m| m.width);
            let h = staged.metadata.as_ref().and_then(|m| m.height);
            let fps = staged.metadata.as_ref().and_then(|m| m.frame_rate);
            let br = staged
                .metadata
                .as_ref()
                .and_then(|m| m.video_data_rate)
                .map(|kbps| (kbps * 1000.0) as u64);
            let (vtrack, extradata) = build_video_msf_track(vcfg, w, h, fps, br)?;
            staged.video_extradata = extradata;
            tracks.push(vtrack);
        }
        if let Some(acfg) = &staged.audio_config {
            let br = staged
                .metadata
                .as_ref()
                .and_then(|m| m.audio_data_rate)
                .map(|kbps| (kbps * 1000.0) as u64);
            let (atrack, _) = build_audio_msf_track(acfg, br)?;
            tracks.push(atrack);
        }

        if tracks.is_empty() && self.latest_catalog_object.is_none() {
            self.config = staged;
            return Ok(Vec::new());
        }

        let snap = MsfCatalog {
            version: MSF_CATALOG_VERSION,
            generated_at: None,
            is_complete: Some(true),
            tracks,
        };
        let payload_vec = MsfCatalogDocument::Snapshot(snap).to_json_vec()?;
        let payload = Bytes::from(payload_vec);

        self.config = staged;
        // Deduplicate identical catalog snapshots
        if let Some(prev) = &self.latest_catalog_object
            && prev.payload == payload
        {
            return Ok(Vec::new());
        }

        let mut events = Vec::with_capacity(2);
        let group_id = match self.catalog_group {
            None => {
                let g = GroupId(0);
                self.catalog_group = Some(g);
                g
            }
            Some(prev) => {
                events.push(MoqEgressEvent::GroupEnded {
                    track: MoqStandardTrackKind::Catalog,
                    group_id: prev,
                });
                let next_g = prev.next();
                self.catalog_group = Some(next_g);
                next_g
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
        self.latest_catalog_object = Some(obj.clone());
        events.push(MoqEgressEvent::Object(obj));
        Ok(events)
    }
}

fn push_to_group_cache(
    cache: &mut VecDeque<CachedGroup>,
    max_groups: usize,
    obj: &PackagedMoqObject,
) {
    if let Some(back) = cache.back_mut()
        && back.group_id == obj.group_id
    {
        back.objects.push(obj.clone());
        return;
    }
    cache.push_back(CachedGroup {
        group_id: obj.group_id,
        objects: vec![obj.clone()],
    });
    while cache.len() > max_groups {
        cache.pop_front();
    }
}

fn collect_cached_range(
    cache: &VecDeque<CachedGroup>,
    start: Location,
    end: Location,
) -> Vec<PackagedMoqObject> {
    let mut out = Vec::new();
    for g in cache {
        if g.group_id < start.group || g.group_id > end.group {
            continue;
        }
        for obj in &g.objects {
            let loc = Location {
                group: g.group_id,
                object: obj.object_id,
            };
            if loc >= start && loc <= end {
                out.push(obj.clone());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn av2_cannot_be_sent_under_a_cached_vp8_catalog() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            video::{VideoCodecCommon, VideoFrameInfo, reader::parse_to_nal_units},
        };
        let mut egress = MoqEgressEngine::default();
        let kind = MoqStandardTrackKind::Video;
        let mut sample = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[0x30, 0, 0, 0x9d, 1, 0x2a, 64, 0, 64, 0, 0]),
            },
        };
        egress.push_frame(&sample).unwrap();
        let cached = egress.latest_cached_group(kind);
        assert_eq!(cached.len(), 1);
        let data = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
        let MediaFrame::Video { payload, .. } = &mut sample else {
            unreachable!()
        };
        *payload = parse_to_nal_units(&data[44..286], VideoCodecCommon::AV2, None).unwrap();
        assert!(matches!(
            egress.push_frame(&sample),
            Err(MoqAdapterError::UnsupportedCodec("video_payload_mismatch"))
        ));
        assert_eq!(egress.latest_cached_group(kind), cached);
    }

    #[test]
    fn audio_group_closed_by_video_keyframe_is_fetchable_but_not_live() {
        use codec_common::{
            FrameType, MediaFrameTimestamp,
            audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
            video::{VideoCodecCommon, VideoFrameInfo},
        };
        let mut egress = MoqEgressEngine::default();
        let kind = MoqStandardTrackKind::Audio;
        let audio = |ns| MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ns,
            ),
            payload: Bytes::from_static(b"audio"),
        };
        egress.push_frame(&audio(0)).unwrap();
        let first = egress.latest_cached_group(kind);
        assert_eq!(first.len(), 1);
        let events = egress
            .push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(10),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[0x30, 0, 0, 0x9d, 1, 0x2a, 64, 0, 64, 0, 0]),
                },
            })
            .unwrap();
        assert!(events.contains(&MoqEgressEvent::GroupEnded {
            track: kind,
            group_id: GroupId(0)
        }));
        assert!(egress.latest_cached_group(kind).is_empty());
        assert_eq!(egress.final_cached_group(kind), first);
        assert_eq!(
            egress.fetch_range(kind, Location::ZERO, Location::ZERO),
            first
        );
        egress.push_frame(&audio(20_000_000)).unwrap();
        assert_eq!(egress.latest_cached_group(kind)[0].group_id, GroupId(1));
    }

    #[test]
    fn joining_fetch_uses_the_active_subscription_and_latest_group() {
        let mut egress = MoqEgressEngine::default();
        let kind = MoqStandardTrackKind::Video;
        let id = RequestId(2);
        let end = Location {
            group: GroupId(5),
            object: ObjectId(3),
        };
        let video = |request| (request == id).then_some(kind);
        let relative = |offset| FetchMode::RelativeJoining {
            joining_request_id: id,
            joining_start_offset: offset,
        };
        assert!(egress.joining_range(&relative(1), |_| None).is_none());
        assert_eq!(
            egress.joining_range(&relative(1), video),
            Some((kind, Location::ZERO, Location::ZERO))
        );

        let object = PackagedMoqObject {
            track: kind,
            group_id: end.group,
            object_id: end.object,
            publisher_priority: kind.default_publisher_priority(),
            properties: vec![],
            payload: Bytes::new(),
            is_keyframe: false,
        };
        push_to_group_cache(&mut egress.video_cache, 1, &object);
        let absolute = FetchMode::AbsoluteJoining {
            joining_request_id: id,
            joining_start_group: GroupId(4),
        };
        for (mode, group) in [(relative(2), 3), (relative(9), 0), (absolute, 4)] {
            let start = Location {
                group: GroupId(group),
                object: ObjectId(0),
            };
            assert_eq!(egress.joining_range(&mode, video), Some((kind, start, end)));
        }
    }
}

#[test]
fn next_group_excludes_live_tail_and_history_from_joins() {
    let current = Location {
        group: GroupId(7),
        object: ObjectId(6),
    };
    let tail = Location {
        group: GroupId(7),
        object: ObjectId(7),
    };
    let next = Location {
        group: GroupId(8),
        object: ObjectId(0),
    };
    let range = SubscriptionRange::new(SubscriptionFilter::NextGroupStart, Some(current));
    assert!(!range.permits(tail, tail));
    assert!(!range.permits(current, next));
    assert!(range.permits(next, next));
    assert!(
        SubscriptionRange::new(SubscriptionFilter::NextGroupStart, None)
            .permits(Location::ZERO, Location::ZERO)
    );
}
