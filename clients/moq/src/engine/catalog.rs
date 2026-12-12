use std::{
    collections::{HashMap, HashSet},
    time::Instant,
};

use client_utils::tap::{TapUnitId, WireTap};
use codec_common::video::VideoCodecCommon;
use media_core::{MediaFrame, StreamMetadata};
use moq_adapter::codec_bridge::{decode_audio_config_from_track, decode_video_config_from_track};
use moq_formats::{
    codec_id::WebCodecsCodec,
    msf::{MsfCatalog, MsfTrack, MsfTrackRole},
    primitives::{FullTrackName, RequestId, SubscriberPriority, TrackNamespace},
    transport::params::{GroupOrder, MessageParameter, SubscriptionFilter},
};
use moq_proto::moqt_engine::MoqtSessionEngine;

use super::{MoqClientEngine, MoqSessionMode};

#[derive(Debug, Clone, PartialEq, Eq)]
struct VideoTrackConfigKey {
    track_name: String,
    codec: Option<String>,
    init_data: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AudioTrackConfigKey {
    codec: Option<String>,
    init_data: Option<String>,
    samplerate: Option<u32>,
}

#[derive(Default)]
pub(super) struct CatalogSelection {
    request_id: Option<RequestId>,
    preferred_video: Option<String>,
    subscriptions: HashMap<String, (RequestId, bool)>,
    last_emitted_video_cfg_key: Option<VideoTrackConfigKey>,
    last_emitted_audio_cfg_keys: HashMap<String, AudioTrackConfigKey>,
}

impl CatalogSelection {
    pub(super) fn video_requests(&self) -> impl Iterator<Item = RequestId> + '_ {
        self.subscriptions
            .values()
            .filter_map(|&(id, video)| video.then_some(id))
    }

    pub(super) fn cancel(&mut self, moqt: &mut MoqtSessionEngine) {
        if let Some(id) = self.request_id.take() {
            moqt.cancel_request(id);
        }
    }

    fn reconcile(
        &mut self,
        mode: &MoqSessionMode,
        namespace: &TrackNamespace,
        cat: &MsfCatalog,
        auth: Vec<MessageParameter>,
        moqt: &mut MoqtSessionEngine,
    ) {
        let MoqSessionMode::PullSubscribe {
            want_video,
            want_audio,
            filter,
            group_order,
        } = *mode
        else {
            return;
        };
        let declared: HashSet<&str> = cat.tracks.iter().map(|t| t.name.as_str()).collect();
        self.subscriptions.retain(|name, &mut (id, video)| {
            let keep = declared.contains(name.as_str())
                && (!video
                    || self
                        .preferred_video
                        .as_ref()
                        .is_none_or(|target| target == name));
            if !keep {
                moqt.cancel_request(id);
            }
            keep
        });

        let mut has_video = self.video_requests().next().is_some();
        for track in &cat.tracks {
            if self.subscriptions.contains_key(&track.name) {
                continue;
            }
            let (is_video, priority) = match classify_msf_track_role(track) {
                MsfTrackRole::Video
                    if want_video
                        && !has_video
                        && self
                            .preferred_video
                            .as_ref()
                            .is_none_or(|target| target == &track.name) =>
                {
                    (true, SubscriberPriority(128))
                }
                MsfTrackRole::Audio if want_audio => (false, SubscriberPriority(32)),
                _ => continue,
            };
            let full = FullTrackName::new(namespace.clone(), track.name.clone());
            if let Some(id) = moqt.send_subscribe(full, priority, group_order, filter, auth.clone())
            {
                self.subscriptions
                    .insert(track.name.clone(), (id, is_video));
                has_video |= is_video;
            }
        }
    }

    fn config_changes(&mut self, mode: &MoqSessionMode, cat: &MsfCatalog) -> Vec<MediaFrame> {
        let mut meta = StreamMetadata::default();

        let mut cfg_frames = Vec::new();

        for track in &cat.tracks {
            let selected = match mode {
                MoqSessionMode::PullFetch { track_name, .. } => track_name == &track.name,
                MoqSessionMode::PullSubscribe { .. } => {
                    self.subscriptions.contains_key(&track.name)
                }
                MoqSessionMode::Push { .. } => false,
            };
            if !selected {
                continue;
            }
            let role = classify_msf_track_role(track);
            let codec_str = track.codec.as_ref().map(ToString::to_string);
            match role {
                MsfTrackRole::Video => {
                    let key = VideoTrackConfigKey {
                        track_name: track.name.clone(),
                        codec: codec_str,
                        init_data: track.init_data.clone(),
                        width: track.width,
                        height: track.height,
                    };
                    if self.last_emitted_video_cfg_key.as_ref() != Some(&key)
                        && let Ok(Some(vcfg)) = decode_video_config_from_track(track)
                    {
                        self.last_emitted_video_cfg_key = Some(key);
                        meta.video_codec = Some(VideoCodecCommon::from(&vcfg));
                        meta.width = track.width;
                        meta.height = track.height;
                        meta.frame_rate = track.framerate;
                        meta.video_data_rate = track.bitrate.map(|b| (b as f64) / 1000.0);

                        cfg_frames.push(MediaFrame::VideoConfig {
                            timestamp_nano: 0,
                            config: Box::new(vcfg),
                            layer_id: None,
                        });
                    }
                }
                MsfTrackRole::Audio => {
                    let key = AudioTrackConfigKey {
                        codec: codec_str,
                        init_data: track.init_data.clone(),
                        samplerate: track.samplerate,
                    };
                    if self.last_emitted_audio_cfg_keys.get(&track.name) != Some(&key)
                        && let Ok(Some((afmt, acfg))) = decode_audio_config_from_track(track)
                    {
                        self.last_emitted_audio_cfg_keys
                            .insert(track.name.clone(), key);
                        meta.audio_codec = Some((&acfg).into());
                        meta.audio_sample_rate = Some(afmt.sample_rate.as_hz());
                        meta.audio_sample_size = Some(afmt.sample_format.bit_depth());
                        meta.audio_channels = Some(afmt.channels.count());
                        meta.audio_data_rate = track.bitrate.map(|b| (b as f64) / 1000.0);

                        cfg_frames.push(MediaFrame::AudioConfig {
                            timestamp_nano: 0,
                            audio_format: afmt,
                            config: Box::new(acfg),
                        });
                    }
                }
                _ => {}
            }
        }

        if !cfg_frames.is_empty() {
            cfg_frames.insert(
                0,
                MediaFrame::Metadata {
                    timestamp_nano: 0,
                    metadata: Box::new(meta),
                },
            );
        }

        cfg_frames
    }
}

impl<T: WireTap> MoqClientEngine<T> {
    pub(super) fn subscribe_catalog(&mut self) {
        let auth = self.auth_params();
        if let Some(moqt) = self.driver.moqt_mut() {
            self.catalog.request_id = moqt.send_subscribe(
                FullTrackName::new(self.namespace.clone(), FullTrackName::CATALOG_TRACK_NAME),
                SubscriberPriority(0),
                GroupOrder::Ascending,
                SubscriptionFilter::LatestObject,
                auth,
            );
        }
    }

    /// Request an immediate keyframe on all active video subscriptions.
    pub fn request_keyframe(&mut self, now: Instant) -> bool {
        let mut sent = false;
        if let Some(moqt) = self.driver.moqt_mut() {
            for id in self.catalog.video_requests() {
                sent |= moqt.send_request_update(id, vec![MessageParameter::NewGroupRequest(1)]);
            }
        }
        if sent {
            self.drive(now);
        }
        sent
    }

    /// Switch the video rendition and emit its configuration before media starts.
    pub fn select_video_track(&mut self, now: Instant, target_track_name: impl Into<String>) {
        self.catalog.preferred_video = Some(target_track_name.into());
        if self.setup_completed && self.ingest.catalog().is_some() {
            self.catalog_updated(now, None);
            self.drive(now);
        }
    }

    pub(super) fn catalog_updated(&mut self, now: Instant, unit_id: Option<TapUnitId>) {
        let Some(cat) = self.ingest.catalog() else {
            return;
        };
        let auth = self.auth_params();
        if let Some(moqt) = self.driver.moqt_mut() {
            self.catalog
                .reconcile(&self.mode, &self.namespace, cat, auth, moqt);
        }
        for frame in self.catalog.config_changes(&self.mode, cat) {
            self.emit_pull_frame(now, frame, unit_id);
        }
    }
}

fn classify_msf_track_role(track: &MsfTrack) -> MsfTrackRole {
    if let Some(role) = &track.role {
        return role.clone();
    }
    if let Some(codec) = &track.codec {
        if codec.is_video() {
            return MsfTrackRole::Video;
        }
        if matches!(
            codec,
            WebCodecsCodec::Opus
                | WebCodecsCodec::Mp4a { .. }
                | WebCodecsCodec::Flac
                | WebCodecsCodec::Pcm
        ) {
            return MsfTrackRole::Audio;
        }
    }
    if track.name.contains("video") {
        MsfTrackRole::Video
    } else if track.name.contains("audio") {
        MsfTrackRole::Audio
    } else {
        MsfTrackRole::Metadata
    }
}
