mod audio;
mod video;

use codec_common::video::VideoCodecCommon;
use std::collections::{HashMap, HashSet};

use codec_common::audio::{AudioCodecCommon, AudioConfig, AudioFormat};
use flv_formats::tag::{
    FLVTag,
    flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
    flv_tag_header::{FLVTagHeader, FLVTagType},
};
use media_core::MediaFrame;
use smallvec::{SmallVec, smallvec};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{FlvAdapterError, FlvAdapterResult},
    metadata,
};

#[derive(Debug, Clone)]
enum VideoTracks {
    All,
    Single(Option<u8>),
}

impl VideoTracks {
    fn select(&self, track_id: u8, multitrack: bool) -> FlvAdapterResult<Option<String>> {
        match self {
            Self::All => Ok(multitrack.then(|| track_id.to_string())),
            Self::Single(selected) => {
                if selected.is_some_and(|id| id != track_id) {
                    return Err(FlvAdapterError::MultipleTracks("video"));
                }
                Ok(None)
            }
        }
    }
}

/// Per-stream decoder state. Video tracks retain independent NAL lengths. Audio
/// frames have no track identifier, so a stream may carry only one audio track.
#[derive(Debug, Clone)]
pub struct FlvDemuxState {
    pub default_nalu_size_length: u8,
    video_configs: HashMap<u8, (VideoCodecCommon, Option<u8>)>,
    // A damaged sequence header cannot silently rebind the previous width.
    awaiting_config: HashSet<u8>,
    video_tracks: VideoTracks,
    audio_track: Option<u8>,
    audio_format: Option<(AudioCodecCommon, AudioFormat)>,
    inband_audio: Option<AudioConfig>,
    channel_declaration: Option<audio::ChannelDeclaration>,
    enhanced_audio_seen: bool,
}

impl Default for FlvDemuxState {
    fn default() -> Self {
        Self::new(4)
    }
}

impl FlvDemuxState {
    pub fn new(default_nalu_size_length: u8) -> Self {
        assert!(matches!(default_nalu_size_length, 1 | 2 | 4));
        Self {
            default_nalu_size_length,
            video_configs: HashMap::new(),
            awaiting_config: HashSet::new(),
            video_tracks: VideoTracks::All,
            audio_track: None,
            audio_format: None,
            inband_audio: None,
            channel_declaration: None,
            enhanced_audio_seen: false,
        }
    }

    /// A publisher cannot infer simulcast membership from a numeric FLV track ID.
    /// Accept any one stable ID and present it as an unlayered stream.
    pub fn single_video_track() -> Self {
        Self {
            video_tracks: VideoTracks::Single(None),
            ..Self::default()
        }
    }

    /// Decode an unfiltered FLV tag body whose type and timestamp came from
    /// the transport header (e.g. an RTMP media message or Aggregate sub-tag).
    pub fn demux_body(
        &mut self,
        tag_type: FLVTagType,
        timestamp: u32,
        payload: Bytes,
    ) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
        let tag_header = FLVTagHeader {
            tag_type,
            data_size: payload.len().try_into().map_err(|source| {
                FlvAdapterError::BodyLengthOverflow {
                    bytes: payload.len(),
                    source,
                }
            })?,
            timestamp,
            filter_enabled: false,
        };
        let body_with_filter = FLVTagBodyWithFilter::decode_with_exact(payload, &tag_header).ctx(
            FlvAdapterError::DecodeBody,
            |err| {
                frame!(
                    "flv.decode_body",
                    timestamp_ms = timestamp,
                    payload_bytes = tag_header.data_size
                )
                .with_reason(err.diagnostic())
            },
        )?;
        flv_tag_to_media_frames(
            FLVTag {
                tag_header,
                body_with_filter,
            },
            self,
        )
    }

    #[inline]
    pub fn enhanced_audio_seen(&self) -> bool {
        self.enhanced_audio_seen
    }

    pub fn video_nalu_length_for(&self, track_id: u8) -> u8 {
        self.video_configs
            .get(&track_id)
            .and_then(|(_, width)| *width)
            .unwrap_or(self.default_nalu_size_length)
    }
}

// Both inputs are u32 so the sum always fits in u64.
fn timestamp_ns(dts_ms: u32, mod_ex: Option<u32>) -> u64 {
    u64::from(dts_ms) * 1_000_000 + u64::from(mod_ex.unwrap_or_default())
}

/// Demux an [`FLVTag`] (including Enhanced FLV `ModEx` and `Multitrack` `OneTrack` / `ManyTracks` /
/// `ManyTracksManyCodecs`) into zero, one, or multiple [`MediaFrame`]s while updating per-track
/// codec parameters in [`FlvDemuxState`].
pub fn flv_tag_to_media_frames(
    tag: FLVTag,
    state: &mut FlvDemuxState,
) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
    let dts_ms = tag.tag_header.timestamp;
    match tag.body_with_filter.body {
        FLVTagBody::Script { value } => Ok(smallvec![MediaFrame::Metadata {
            timestamp_nano: timestamp_ns(dts_ms, None),
            metadata: Box::new(metadata::decode_script(value)),
        }]),
        FLVTagBody::Audio { header, body } => state.decode_audio(dts_ms, header, body),
        FLVTagBody::Video { header, body } => state.decode_video(dts_ms, header, body),
    }
}
