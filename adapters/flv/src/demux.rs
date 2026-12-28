mod audio;
mod video;

use codec_common::video::{VideoCodecCommon, reader::VpTrack};
use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use codec_common::audio::{AudioCodecCommon, AudioConfig, AudioFormat};
use flv_formats::tag::{
    FLVTag,
    audio_tag_header::AudioTagHeader,
    enhanced::{
        ex_audio::ex_audio_header::AudioPacketType, ex_video::ex_video_header::VideoPacketType,
    },
    flv_tag_body::{FLVTagBody, FLVTagBodyWithFilter},
    flv_tag_header::{FLVTagHeader, FLVTagType},
    video_tag_header::VideoTagHeader,
};
use media_core::MediaFrame;
use smallvec::{SmallVec, smallvec};
use wire_codec::WireDecodeWith;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    RtmpTag, aggregate,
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

#[derive(Debug, Clone, Copy)]
enum VideoDecoder {
    Configured {
        codec: VideoCodecCommon,
        nalu_length: Option<u8>,
    },
    Vp(VpTrack),
}

impl VideoDecoder {
    fn codec(&self) -> VideoCodecCommon {
        match self {
            Self::Configured { codec, .. } => *codec,
            Self::Vp(track) => track.codec_id(),
        }
    }
}

/// Per-stream decoder state. Video tracks retain independent NAL lengths and VP declarations. Audio
/// frames have no track identifier, so a stream may carry only one audio track.
#[derive(Debug, Clone)]
pub struct FlvDemuxState {
    pub default_nalu_size_length: u8,
    // All tracks of one stream share a time base. A new stream gets a fresh
    // state, even on a connection that previously carried another publisher.
    flv_origin_ms: Option<i32>,
    rtmp_dts_ms: Option<u64>,
    video_configs: HashMap<u8, VideoDecoder>,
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
            flv_origin_ms: None,
            rtmp_dts_ms: None,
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

    /// Decode an ordinary RTMP message body.
    pub fn demux_body(
        &mut self,
        tag_type: FLVTagType,
        timestamp: u32,
        payload: Bytes,
    ) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
        self.demux_tag(RtmpTag::new(tag_type, timestamp, payload))
    }

    /// Read Aggregate sub-messages in wire order. The caller can deliver a
    /// valid prefix and keep per-message diagnostics and chunk provenance.
    pub fn aggregate_tags(
        &self,
        timestamp_ms: u32,
        payload: Bytes,
    ) -> impl Iterator<Item = FlvAdapterResult<RtmpTag>> + use<> {
        let initial_reference_ms = match self.rtmp_dts_ms {
            None => aggregate::initial_reference(timestamp_ms, &payload),
            Some(_) => None,
        };
        aggregate::aggregate_tags(timestamp_ms, payload).map(move |tag| {
            tag.map(|(kind, timestamp_ms, payload)| RtmpTag {
                kind,
                timestamp_ms,
                payload,
                initial_reference_ms,
            })
        })
    }

    /// RTMP §4 gives the first timestamp an unsigned, arbitrary epoch. Extend
    /// adjacent values with RFC 1982 arithmetic, including late interleaved tags.
    pub fn demux_tag(&mut self, tag: RtmpTag) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
        let RtmpTag {
            kind: tag_type,
            timestamp_ms: timestamp,
            payload,
            initial_reference_ms,
        } = tag;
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
        // A replay header at zero has no position in the publisher's clock.
        // Classify it before serial arithmetic, including at the half range.
        if timestamp == 0 && is_bootstrap(&body_with_filter.body) {
            return self.decode_at(body_with_filter.body, 0);
        }
        let dts_ms = match self.rtmp_dts_ms.or(initial_reference_ms) {
            None => u64::from(timestamp),
            Some(previous_ms) => {
                let delta = timestamp.wrapping_sub(previous_ms as u32) as i32;
                previous_ms
                    .checked_add_signed(i64::from(delta))
                    .filter(|_| delta != i32::MIN)
                    .ok_or(FlvAdapterError::InvalidRtmpTimestamp {
                        previous_ms,
                        timestamp_ms: timestamp,
                    })?
            }
        };
        let frames = self.decode_at(body_with_filter.body, dts_ms)?;
        if establishes_clock(timestamp, &frames) {
            self.rtmp_dts_ms = Some(dts_ms);
        }
        Ok(frames)
    }

    /// Decode using an explicit millisecond coordinate, leaving the input
    /// clock untouched. File indexers can retain raw ticks for every AU and
    /// associate their own signed elapsed times with those coordinates.
    pub fn decode_at(
        &mut self,
        body: FLVTagBody,
        dts_ms: u64,
    ) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
        match body {
            FLVTagBody::Script { value } => Ok(smallvec![MediaFrame::Metadata {
                timestamp_nano: timestamp_ns(dts_ms, None)?,
                metadata: Box::new(metadata::decode_script(value)),
            }]),
            FLVTagBody::Audio { header, body } => self.decode_audio(dts_ms, header, body),
            FLVTagBody::Video { header, body } => self.decode_video(dts_ms, header, body),
        }
    }

    #[inline]
    pub fn enhanced_audio_seen(&self) -> bool {
        self.enhanced_audio_seen
    }

    pub fn video_nalu_length_for(&self, track_id: u8) -> u8 {
        match self.video_configs.get(&track_id) {
            Some(VideoDecoder::Configured {
                nalu_length: Some(width),
                ..
            }) => *width,
            _ => self.default_nalu_size_length,
        }
    }
}

fn is_bootstrap(body: &FLVTagBody) -> bool {
    match body {
        FLVTagBody::Script { .. } => true,
        FLVTagBody::Audio { header, .. } => match header {
            AudioTagHeader::Legacy(header) => header.is_sequence_header(),
            AudioTagHeader::Enhanced(header) => {
                matches!(
                    header.packet_type,
                    AudioPacketType::SequenceStart | AudioPacketType::MultichannelConfig
                ) && header.packet_mod_ex.timestamp_nano.unwrap_or_default() == 0
            }
        },
        FLVTagBody::Video { header, .. } => match header {
            VideoTagHeader::Legacy(header) => header.is_sequence_header(),
            VideoTagHeader::Enhanced(header) => {
                matches!(
                    header.packet_type,
                    VideoPacketType::SequenceStart | VideoPacketType::Metadata
                ) && header.packet_mod_ex.timestamp_nano.unwrap_or_default() == 0
            }
        },
    }
}

// Bootstrap metadata and sequence headers at zero must not pin the first
// sample's epoch. A nonzero marker still establishes a time, e.g. when an
// aggregate starts with a sequence end just before rollover.
fn establishes_clock(timestamp: u32, frames: &[MediaFrame]) -> bool {
    timestamp != 0
        || frames
            .iter()
            .any(|frame| matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. }))
}

fn timestamp_ns(dts_ms: u64, mod_ex: Option<u32>) -> FlvAdapterResult<u64> {
    let offset_ns = u64::from(mod_ex.unwrap_or_default());
    dts_ms
        .checked_mul(1_000_000)
        .and_then(|base| base.checked_add(offset_ns))
        .ok_or(FlvAdapterError::MediaTimeOverflow { dts_ms, offset_ns })
}

/// Demux an [`FLVTag`] (including Enhanced FLV `ModEx` and `Multitrack` `OneTrack` / `ManyTracks` /
/// `ManyTracksManyCodecs`) into zero, one, or multiple [`MediaFrame`]s while updating per-track
/// codec parameters in [`FlvDemuxState`]. FLV Annex E.4.1 defines SI32
/// milliseconds. Preserve nonnegative starts and rebase negative starts
/// once for the entire stream, before adding ModEx, CTS or AU offsets.
pub fn flv_tag_to_media_frames(
    tag: FLVTag,
    state: &mut FlvDemuxState,
) -> FlvAdapterResult<SmallVec<[MediaFrame; 1]>> {
    let timestamp_ms = tag.tag_header.signed_timestamp_ms();
    let origin_ms = state.flv_origin_ms.unwrap_or_else(|| timestamp_ms.min(0));
    let dts_ms = u64::try_from(i64::from(timestamp_ms) - i64::from(origin_ms)).map_err(|_| {
        FlvAdapterError::BeforeFlvOrigin {
            timestamp_ms: i64::from(timestamp_ms),
            origin_ms: i64::from(origin_ms),
        }
    })?;
    let frames = state.decode_at(tag.body_with_filter.body, dts_ms)?;
    if establishes_clock(tag.tag_header.timestamp, &frames) {
        state.flv_origin_ms = Some(origin_ms);
    }
    Ok(frames)
}
