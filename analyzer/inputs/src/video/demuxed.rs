//! Demultiplexed media has no container header. Retain the supplied
//! configuration and original elementary units, never invent a length
//! prefix, start code or decoder record for negotiated parameters.
use std::ops::Range;

use codec_av1::obu::{Av1Obu, Av1ObuStream, Av1ObuType};
use codec_common::{
    FrameType,
    errors::CodecCommonResult,
    video::{VideoFrameInfo, VideoFrameUnit},
};
use codec_vp8::vpcc::VpLevelPolicy;
use codec_vvc::{VvcAccessUnit, VvcConfig};
use wire_codec::{ByteReader, WireDecode, WireEncode, WireEncodeWith};

use super::*;
use crate::ingest::{IngestDraft, elementary::VvcOrigins};

#[derive(Debug, Default)]
pub struct DemuxedVideo {
    reader: Track,
    invalid_config: bool,
    gop: u32,
    vvc: Option<VvcHistory>,
}

#[derive(Debug)]
struct VvcHistory {
    origins: VvcOrigins,
    binding: VvcBinding,
}

#[derive(Debug)]
enum VvcBinding {
    Active(VvcConfig),
    Announced(FrameId, VvcConfig),
}

impl VvcHistory {
    // The RTP adapter announces a changed snapshot immediately before its
    // picture. A repeated declaration or a second update without that picture
    // starts a new binding. No declaration supplies physical NAL positions.
    fn announce(previous: Option<Self>, id: FrameId, next: &VvcConfig) -> Self {
        let origins = match previous {
            Some(Self {
                binding: VvcBinding::Active(old),
                origins,
            }) if &old != next => origins,
            _ => VvcOrigins::default(),
        };
        Self {
            binding: VvcBinding::Announced(id, next.clone()),
            origins,
        }
    }

    fn into_origins(mut self, unit: &VvcAccessUnit) -> VvcOrigins {
        if let VvcBinding::Announced(id, config) = self.binding {
            self.origins.declare(unit, id, config);
        }
        self.origins
    }
}

#[derive(Clone, Copy)]
pub enum VideoInput<'a> {
    Configuration(&'a VideoConfig),
    Sample(&'a VideoFrameInfo, &'a VideoFrameUnit),
}

pub struct VideoRecord {
    pub configuration: Option<Bytes>,
    pub kind: FrameKind,
    pub range: Range<usize>,
    pub units: Vec<SubUnitId>,
    pub damaged: bool,
    pub dimensions: Option<(u32, u32)>,
    pub gop_index: u32,
}

impl<'a> VideoInput<'a> {
    pub fn from_frame(frame: &'a Encoded) -> Option<Self> {
        match frame {
            Encoded::VideoConfig { config, .. } => Some(Self::Configuration(config)),
            Encoded::Video {
                frame_info,
                payload,
            } => Some(Self::Sample(frame_info, payload)),
            _ => None,
        }
    }
    pub fn codec(self, draft: &IngestDraft) -> CodecKind {
        draft.container_configs.video.identify(match self {
            Self::Configuration(config) => config.into(),
            Self::Sample(info, _) => info.codec_id,
        })
    }

    /// The budget includes the record itself, physical child units, and any
    /// nested parameter sets. Count framing even when a header is damaged.
    pub fn cost(self) -> (usize, usize) {
        match self {
            Self::Configuration(config) => match config {
                VideoConfig::H264(avc) => {
                    avc.avc_decoder_configuration_record
                        .as_ref()
                        .map_or((0, 1), |record| {
                            let children = record
                                .sequence_parameter_sets
                                .len()
                                .saturating_add(record.picture_parameter_sets.len());
                            // avcC re-encodes RBSP values. Their escaped size depends on the data.
                            record.encode_to_bytes().map_or((0, 1), |bytes| {
                                (bytes.len(), 2usize.saturating_add(children))
                            })
                        })
                }
                VideoConfig::Hevc(hevc) => hevc
                    .hvcc
                    .as_ref()
                    .map_or((0, 1), |record| (record.encoded_len(), 2)),
                VideoConfig::Av1(av1) => {
                    (av1.av1c.encoded_len(), 2 + obu_count(&av1.av1c.config_obus))
                }
                VideoConfig::Vp8(_) | VideoConfig::Vp9(_) => (8, 2),
                // A demuxed VVC declaration can be the only copy of the
                // negotiated sets. Charge its immutable snapshot once here,
                // without adding any synthetic bytes to the recording.
                VideoConfig::Vvc(c) => (size_of_val(c.as_ref()) + c.retained_heap_bytes(), 1),
                VideoConfig::Av2(_) => (0, 1),
            },
            Self::Sample(_, payload) => {
                let count = match payload {
                    VideoFrameUnit::Av1 { frame } => obu_count(frame),
                    VideoFrameUnit::Vp9 { frame } => {
                        codec_vp9::superframe::split_superframe(frame.clone()).map_or(1, |parts| {
                            parts.len()
                                + usize::from(
                                    parts.iter().map(Bytes::len).sum::<usize>() < frame.len(),
                                )
                        })
                    }
                    _ => payload.units_cnt(),
                };
                (payload.bytes_cnt(0), 1 + count)
            }
        }
    }
}

fn obu_count(bytes: &Bytes) -> usize {
    let mut reader = ByteReader::from_bytes(bytes.clone());
    let mut count = 0;
    for _ in 0..Av1ObuStream::MAX_OBUS {
        if reader.is_empty() {
            break;
        }
        let Ok(obu) = Av1Obu::decode(&mut reader) else {
            // A framed but malformed sequence header can still have two
            // inspectable ranges. The indexer stops at this same error.
            return count + 2;
        };
        count += 1 + usize::from(
            obu.header.obu_type == Av1ObuType::SequenceHeader && !obu.payload.is_empty(),
        );
    }
    count
}

fn supplied(config: &VideoConfig) -> CodecCommonResult<Option<Bytes>> {
    Ok(match config {
        VideoConfig::H264(c) => c
            .avc_decoder_configuration_record
            .as_ref()
            .map(WireEncode::encode_to_bytes)
            .transpose()?,
        VideoConfig::Hevc(c) => c
            .hvcc
            .as_ref()
            .map(WireEncode::encode_to_bytes)
            .transpose()?,
        VideoConfig::Av1(c) => Some(c.av1c.encode_to_bytes()?),
        VideoConfig::Vp8(c) => Some(
            c.vpcc
                .encode_with_to_bytes(VpLevelPolicy::AllowV1_0Undefined)?,
        ),
        VideoConfig::Vp9(c) => Some(
            c.vpcc
                .encode_with_to_bytes(VpLevelPolicy::AllowV1_0Undefined)?,
        ),
        // Active parameter snapshots are not a serialized container record.
        VideoConfig::Vvc(_) | VideoConfig::Av2(_) => None,
    })
}

impl DemuxedVideo {
    pub fn index(
        &mut self,
        draft: &mut IngestDraft,
        id: FrameId,
        input: VideoInput<'_>,
        mut append: impl FnMut(&[u8]) -> Range<usize>,
    ) -> VideoRecord {
        let codec = input.codec(draft);
        let binding = draft.container_configs.video.get(&codec);
        let first = draft.sub_units.len();
        let mut configuration = None;
        let mut units = Vec::new();
        let mut range = 0..0;
        let mismatched = matches!(input, VideoInput::Sample(info, payload) if payload.codec_id() != info.codec_id);
        let mut read = |bytes: Bytes, kind: FrameKind, truncated: bool| {
            let span = append(&bytes);
            if range.is_empty() {
                range.start = span.start;
            }
            range.end = span.end;
            if mismatched {
                self.reader.invalidate();
                return Outcome::new(FrameKind::VideoDelta, true);
            }
            self.reader.index(
                binding,
                Packet {
                    bytes,
                    start: span.start,
                    id,
                    kind,
                    framing: Framing::Unit,
                    truncated,
                    units: &mut draft.sub_units,
                    children: &mut units,
                },
            )
        };
        let mut result = match input {
            VideoInput::Configuration(config) => {
                let invalid = config.validate_parameter_sets().is_err();
                let mut result = match supplied(config) {
                    Ok(Some(bytes)) => {
                        configuration = Some(bytes.clone());
                        read(bytes, FrameKind::Config, invalid)
                    }
                    Ok(None) => {
                        self.reader = Track::default();
                        Outcome::new(FrameKind::Config, invalid)
                    }
                    Err(_) => {
                        self.reader = Track::default();
                        Outcome::new(FrameKind::Config, true)
                    }
                };
                self.invalid_config = result.damaged;
                if !result.damaged {
                    if let Some((_, reader)) = &mut self.reader.active {
                        reader.negotiated(config);
                    }
                    result.dimensions = config.dimensions().or(result.dimensions);
                } else {
                    configuration = None;
                    result.dimensions = None;
                }
                result
            }
            VideoInput::Sample(info, payload) => {
                let key = info.frame_type == FrameType::KeyFrame;
                match payload {
                    VideoFrameUnit::Av1 { frame }
                    | VideoFrameUnit::Vp8 { frame }
                    | VideoFrameUnit::Vp9 { frame } => {
                        read(frame.clone(), FrameKind::VideoDelta, frame.is_empty())
                    }
                    VideoFrameUnit::H264 { .. }
                    | VideoFrameUnit::Hevc { .. }
                    | VideoFrameUnit::Vvc { .. }
                    | VideoFrameUnit::Av2 { .. } => {
                        // For assembled units the shared codec already resolved the
                        // dependency graph. Other codecs defer to the installed reader.
                        let assembled = matches!(
                            payload,
                            VideoFrameUnit::Vvc { .. } | VideoFrameUnit::Av2 { .. }
                        );
                        let key = if assembled {
                            payload.is_random_access()
                        } else {
                            key
                        };
                        let mut sample = Outcome::new(
                            if key {
                                FrameKind::VideoKey
                            } else {
                                FrameKind::VideoDelta
                            },
                            payload.units_cnt() == 0,
                        );
                        // These units already have boundaries. The binding owns
                        // the grammar, including random access classification.
                        let mut next = |encoded: CodecCommonResult<Bytes>| {
                            let Ok(bytes) = encoded else {
                                sample.damaged = true;
                                return;
                            };
                            let unit = read(bytes, FrameKind::Unit, false);
                            sample.damaged |= unit.damaged;
                            if !assembled && unit.kind == FrameKind::VideoKey {
                                sample.kind = FrameKind::VideoKey;
                            }
                            sample.dimensions = unit.dimensions.or(sample.dimensions);
                        };
                        match payload {
                            VideoFrameUnit::H264 { nal_units } => {
                                for nal in nal_units {
                                    next(nal.encode_to_bytes().map_err(Into::into));
                                }
                            }
                            VideoFrameUnit::Hevc { nal_units } => {
                                for nal in nal_units {
                                    next(nal.encode_to_bytes().map_err(Into::into));
                                }
                            }
                            VideoFrameUnit::Vvc { unit } => {
                                for (nal, ()) in unit.units() {
                                    next(nal.encode_to_bytes().map_err(Into::into));
                                }
                                sample.dimensions =
                                    Some((unit.config().width(), unit.config().height()));
                            }
                            VideoFrameUnit::Av2 { unit } => {
                                for record in unit.obus() {
                                    next(record.obu.encode_to_bytes().map_err(Into::into));
                                }
                                sample.dimensions = unit.display_size();
                            }
                            _ => unreachable!(),
                        }
                        if sample.damaged {
                            self.reader.invalidate();
                        }
                        sample
                    }
                }
            }
        };
        let previous = self.vvc.take();
        if let VideoInput::Configuration(VideoConfig::Vvc(next)) = input
            && !result.damaged
        {
            self.vvc = Some(VvcHistory::announce(previous, id, next));
        } else if let VideoInput::Sample(_, VideoFrameUnit::Vvc { unit }) = input
            && codec == crate::codecs::VVC
            && !result.damaged
            && !self.invalid_config
        {
            let group = first..draft.sub_units.len();
            let assembly = &mut draft.container_configs.video_assembly;
            if units.len() != unit.units().len()
                || units.len() != group.len()
                || assembly
                    .attach_vvc(&draft.sub_units, group, unit, |i| units[i])
                    .is_none()
            {
                result.damaged = true;
                self.reader.invalidate();
            } else {
                let mut origins = previous
                    .map(|history| history.into_origins(unit))
                    .unwrap_or_default();
                assembly.bind_vvc_sei(
                    units.iter().copied(),
                    |i| unit.timing(i),
                    |i| unit.face_video_context(i),
                );
                if let Err(failure) = assembly.bind_vvc_origins(&mut origins, unit, |i| units[i]) {
                    failure.report(draft);
                }
                self.vvc = Some(VvcHistory {
                    origins,
                    binding: VvcBinding::Active(unit.config().clone()),
                });
            }
        }
        if result.kind == FrameKind::VideoKey {
            if self.invalid_config || result.damaged {
                result.kind = FrameKind::VideoDelta;
            } else {
                self.gop = self.gop.saturating_add(1);
            }
        }
        VideoRecord {
            configuration,
            kind: result.kind,
            range,
            units,
            damaged: result.damaged,
            dimensions: result.dimensions,
            gop_index: self.gop,
        }
    }
}
