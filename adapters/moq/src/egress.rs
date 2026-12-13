use std::{collections::VecDeque, num::NonZeroU64};

use codec_av1::{obu::encode_av1_obus, seq::inspect_av1_sample};
use codec_common::{
    audio::AudioConfig,
    video::{Av1VideoConfig, VideoConfig, VideoFrameUnit, Vp8VideoConfig, Vp9VideoConfig},
};
use codec_vp8::frame::Vp8FrameHeader;
use codec_vp9::config::inspect_vp9_sample;
use media_core::{MediaFrame, StreamMetadata};
use moq_formats::{
    loc::{LOC_MICROSECOND_TIMESCALE, LocProperty, VideoFrameMarking},
    msf::{MSF_CATALOG_VERSION, MsfCatalog, MsfCatalogDocument},
    primitives::{FullTrackName, GroupId, Location, ObjectId, PublisherPriority, RequestId},
    transport::messages::FetchMode,
};
use tokio_util::bytes::Bytes;
use wire_codec::{NaluPackaging, WireEncodeWith};

use crate::{
    codec_bridge::{build_audio_msf_track, build_video_msf_track},
    errors::MoqAdapterResult,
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

/// Pure synchronous Sans-I/O egress packager converting [`MediaFrame`]s into MSF Catalog + LOC Objects,
/// with bounded recent-group caching to serve standalone and joining `FETCH` requests deterministically.
#[derive(Debug)]
pub struct MoqEgressEngine {
    max_cached_groups: usize,
    video_config: Option<VideoConfig>,
    video_extradata: Option<Bytes>,
    audio_config: Option<AudioConfig>,
    metadata: Option<StreamMetadata>,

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
            video_config: None,
            video_extradata: None,
            audio_config: None,
            metadata: None,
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

    /// Retrieve the latest cached GOP snapshot for fast-start subscriber bootstrap.
    pub fn latest_cached_group(&self, track: MoqStandardTrackKind) -> Vec<PackagedMoqObject> {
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

    /// Convert an incoming [`MediaFrame`] from `StreamCenter` into zero or more [`MoqEgressEvent`]s.
    pub fn push_frame(&mut self, frame: &MediaFrame) -> MoqAdapterResult<Vec<MoqEgressEvent>> {
        let mut out = Vec::new();

        match frame {
            MediaFrame::Metadata { metadata, .. } => {
                self.metadata = Some((**metadata).clone());
                if (self.video_config.is_some() || self.audio_config.is_some())
                    && let Some(cat_ev) = self.rebuild_catalog()?
                {
                    out.extend(cat_ev);
                }
            }
            MediaFrame::VideoConfig { config, .. } => {
                self.video_config = Some((**config).clone());
                if let Some(cat_evs) = self.rebuild_catalog()? {
                    out.extend(cat_evs);
                }
                if let Some(extradata) = &self.video_extradata {
                    self.pending_inline_video_config = Some(extradata.clone());
                }
            }
            MediaFrame::AudioConfig { config, .. } => {
                self.audio_config = Some((**config).clone());
                if let Some(cat_evs) = self.rebuild_catalog()? {
                    out.extend(cat_evs);
                }
            }
            MediaFrame::Video {
                frame_info,
                payload,
            } => {
                if self.video_config.is_none() {
                    match payload {
                        VideoFrameUnit::Vp8 { frame: vp8_raw } => {
                            let cfg = Vp8FrameHeader::inspect(vp8_raw)
                                .ok()
                                .and_then(|h| {
                                    h.keyframe().map(Vp8VideoConfig::from_keyframe_header)
                                })
                                .unwrap_or_default();
                            self.video_config = Some(VideoConfig::Vp8(cfg));
                            if let Some(cat_evs) = self.rebuild_catalog()? {
                                out.extend(cat_evs);
                            }
                        }
                        VideoFrameUnit::Vp9 { frame: vp9_raw } => {
                            let cfg = inspect_vp9_sample(vp9_raw)
                                .ok()
                                .and_then(|h| {
                                    h.intra_info()
                                        .map(|i| Vp9VideoConfig::from_intra_info(h.profile, i))
                                })
                                .unwrap_or_default();
                            self.video_config = Some(VideoConfig::Vp9(cfg));
                            if let Some(cat_evs) = self.rebuild_catalog()? {
                                out.extend(cat_evs);
                            }
                        }
                        VideoFrameUnit::Av1 { frame: av1_raw } => {
                            let cfg = inspect_av1_sample(av1_raw.clone())
                                .ok()
                                .and_then(|info| {
                                    let seq = info.sequence_header?;
                                    let obus =
                                        info.sequence_header_obu.map(|o| encode_av1_obus(&[o]));
                                    Some(Av1VideoConfig::from_sequence_header(&seq, obus))
                                })
                                .unwrap_or_default();
                            self.video_config = Some(VideoConfig::from(cfg));
                            if let Some(cat_evs) = self.rebuild_catalog()? {
                                out.extend(cat_evs);
                            }
                        }
                        VideoFrameUnit::H264 { .. } | VideoFrameUnit::Hevc { .. } => {}
                    }
                }

                if self
                    .video_config
                    .as_ref()
                    .map(codec_common::video::VideoCodecCommon::from)
                    != Some(frame_info.codec_id)
                {
                    return Err(crate::errors::MoqAdapterError::UnsupportedCodec(
                        "missing matching video configuration".into(),
                    ));
                }
                // Prepare all fallible bytes before allocating a location or ending a group.
                let avcc_bytes = payload.encode_with_to_bytes(NaluPackaging::LengthPrefixed {
                    len_bytes: crate::codec_bridge::MOQ_NAL_WIDTH,
                })?;
                let is_key = frame.is_video_key_frame();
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
                        // Align audio group boundary with new video GOP
                        if let Some(prev_a) = self.audio_group
                            && self.audio_frames_in_group > 0
                        {
                            out.push(MoqEgressEvent::GroupEnded {
                                track: MoqStandardTrackKind::Audio,
                                group_id: prev_a,
                            });
                            let next_a = prev_a.next();
                            self.audio_group = Some(next_a);
                            self.audio_next_obj = ObjectId(0);
                            self.audio_frames_in_group = 0;
                        }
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
                // Synthesize default Opus catalog automatically if publisher sent raw Opus without AudioConfig
                if self.audio_config.is_none()
                    && frame_info.codec_id == codec_common::audio::AudioCodecCommon::OPUS
                {
                    self.audio_config = Some(AudioConfig::Opus(codec_common::audio::OpusConfig {
                        sample_rate: frame_info.format.sample_rate,
                        channels: frame_info.format.channels,
                        ..Default::default()
                    }));
                    if let Some(cat_evs) = self.rebuild_catalog()? {
                        out.extend(cat_evs);
                    }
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

    fn rebuild_catalog(&mut self) -> MoqAdapterResult<Option<Vec<MoqEgressEvent>>> {
        let mut tracks = Vec::with_capacity(2);
        if let Some(vcfg) = &self.video_config {
            let w = self.metadata.as_ref().and_then(|m| m.width);
            let h = self.metadata.as_ref().and_then(|m| m.height);
            let fps = self.metadata.as_ref().and_then(|m| m.frame_rate);
            let br = self
                .metadata
                .as_ref()
                .and_then(|m| m.video_data_rate)
                .map(|kbps| (kbps * 1000.0) as u64);
            let (vtrack, extradata) = build_video_msf_track(vcfg, w, h, fps, br)?;
            self.video_extradata = extradata;
            tracks.push(vtrack);
        }
        if let Some(acfg) = &self.audio_config {
            let br = self
                .metadata
                .as_ref()
                .and_then(|m| m.audio_data_rate)
                .map(|kbps| (kbps * 1000.0) as u64);
            let (atrack, _) = build_audio_msf_track(acfg, br)?;
            tracks.push(atrack);
        }

        if tracks.is_empty() {
            return Ok(None);
        }

        let snap = MsfCatalog {
            version: MSF_CATALOG_VERSION,
            generated_at: None,
            is_complete: Some(true),
            tracks,
        };
        let payload_vec = MsfCatalogDocument::Snapshot(snap).to_json_vec()?;
        let payload = Bytes::from(payload_vec);

        // Deduplicate identical catalog snapshots
        if let Some(prev) = &self.latest_catalog_object
            && prev.payload == payload
        {
            return Ok(None);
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
        Ok(Some(events))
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
