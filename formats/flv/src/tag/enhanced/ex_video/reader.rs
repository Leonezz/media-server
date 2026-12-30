use std::collections::HashMap;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, LengthPrefix, MsbBitReader, StructSchema, WireDecode,
    WireDecodeWith, WireInspect, WireInspectWith,
};

use crate::{
    errors::FLVError,
    tag::{
        enhanced::AvMultiTrackType,
        video_tag_header::{FrameTypeFLV, VideoCommand},
    },
};

use super::ex_video_header::{
    ExVideoTagHeader, VideoFourCC, VideoModEx, VideoModifiers, VideoPacketModExType,
    VideoPacketType, VideoTrackInfo,
};

impl ExVideoTagHeader {
    fn read_flags(bits: &mut impl BitCursor) -> Result<(FrameTypeFLV, VideoPacketType), FLVError> {
        let f = &Self::F;
        bits.try_map_bit(f.is_ex_header, |set| {
            set.then_some(()).ok_or(FLVError::MissingExVideoHeaderFlag)
        })?;
        let frame = bits.try_map_bits(f.frame_type, 3, |v| FrameTypeFLV::try_from(v as u8))?;
        let packet = bits.try_map_bits(f.packet_type, 4, |v| VideoPacketType::try_from(v as u8))?;
        Ok((frame, packet))
    }

    fn read_modifier_type(bits: &mut impl BitCursor) -> Result<VideoPacketModExType, FLVError> {
        bits.try_map_bits(VideoModEx::F.mod_ex_type, 4, |v| {
            VideoPacketModExType::try_from(v as u8)
        })
    }

    fn read_mod_ex(
        c: &mut impl ByteCursor,
        modifiers: &mut VideoModifiers,
    ) -> Result<VideoPacketType, FLVError> {
        let f = &VideoModEx::F;
        let size = c.u8(f.mod_ex_data_size)?;
        let extended_size = size == u8::MAX;
        let (len, size_field) = if extended_size {
            (
                usize::from(c.u16_be(f.mod_ex_data_size_extended)?) + 1,
                f.mod_ex_data_size_extended,
            )
        } else {
            (usize::from(size) + 1, f.mod_ex_data_size)
        };
        // The discriminator follows the data. Look ahead for dispatch only;
        // consume and validate it at its actual position, even on failure.
        let mut flags = [0];
        let timestamp = if c.peek_at(len, &mut flags) == 1
            && let Ok(VideoPacketModExType::TimestampOffsetNano) =
                Self::read_modifier_type(&mut MsbBitReader::new(&flags))
            && let Some(extra_len) = len.checked_sub(VideoModEx::TIMESTAMP_BYTES)
        {
            let nano = c.u24_be(f.timestamp_nano)?;
            let extra = if extra_len == 0 {
                Bytes::new()
            } else {
                c.bytes(f.extension, extra_len)?
            };
            Some((nano, extra))
        } else {
            c.bytes(f.mod_ex_data, len)?;
            None
        };
        let next = c.msb_fields::<1, _, _, FLVError, _>(f.flags, |b| {
            Self::read_modifier_type(b)?;
            b.try_map_bits(Self::F.packet_type, 4, |v| {
                VideoPacketType::try_from(v as u8)
            })
        })?;
        let (nano, extra) = timestamp.ok_or_else(|| {
            c.field_error(size_field, FLVError::InvalidVideoTimestampOffsetSize(len))
        })?;
        modifiers
            .push(nano, extended_size, &extra)
            .map_err(|e| c.field_error(f.timestamp_nano, e))?;
        Ok(next)
    }

    fn read_multitrack(
        bits: &mut impl BitCursor,
    ) -> Result<(AvMultiTrackType, VideoPacketType), FLVError> {
        let f = &Self::F;
        let mode = bits.try_map_bits(f.track_type, 4, |v| AvMultiTrackType::try_from(v as u8))?;
        let packet = bits.try_map_bits(f.packet_type, 4, |v| {
            VideoPacketType::try_from(v as u8)?.for_track()
        })?;
        Ok((mode, packet))
    }

    fn read_track(
        c: &mut impl ByteCursor,
        packet: VideoPacketType,
        codec: VideoFourCC,
        bounded: bool,
    ) -> Result<VideoTrackInfo, FLVError> {
        let f = &VideoTrackInfo::F;
        let composition_time = packet
            .has_composition_time(codec)
            .then(|| c.i24_be(f.composition_time))
            .transpose()?;
        let payload = bounded.then(|| c.remaining_bytes(f.track_payload));
        Ok(VideoTrackInfo {
            codec,
            composition_time,
            payload,
        })
    }

    fn read_after_flags(
        c: &mut impl ByteCursor,
        frame_type: FrameTypeFLV,
        mut packet_type: VideoPacketType,
    ) -> Result<Self, FLVError> {
        let f = &Self::F;
        let mut packet_mod_ex = VideoModifiers::default();
        while packet_type == VideoPacketType::ModEx {
            packet_type = c.scope_indexed(f.mod_ex, packet_mod_ex.entries().len() as u32, |c| {
                Self::read_mod_ex(c, &mut packet_mod_ex)
            })?;
        }

        let mut tracks = HashMap::new();
        if frame_type == FrameTypeFLV::CommandFrame && packet_type != VideoPacketType::Metadata {
            let command = c.try_map_u8(f.video_command, VideoCommand::try_from)?;
            return Ok(Self {
                packet_type,
                frame_type,
                packet_mod_ex,
                track_type: None,
                video_command: Some(command),
                tracks,
            });
        }

        let track_type = if packet_type == VideoPacketType::Multitrack {
            let (mode, next) =
                c.msb_fields::<1, _, _, _, _>(f.multitrack_flags, Self::read_multitrack)?;
            packet_type = next;
            Some(mode)
        } else {
            None
        };
        match track_type {
            None | Some(AvMultiTrackType::OneTrack) => {
                let codec = c.try_map_u32_be(VideoTrackInfo::F.codec, VideoFourCC::try_from)?;
                let id = if track_type.is_some() {
                    c.u8(f.track_id)?
                } else {
                    0
                };
                tracks.insert(id, Self::read_track(c, packet_type, codec, false)?);
            }
            Some(mode) => {
                let shared = (mode == AvMultiTrackType::ManyTracks)
                    .then(|| c.try_map_u32_be(VideoTrackInfo::F.codec, VideoFourCC::try_from))
                    .transpose()?;
                // A multitrack packet must contain at least one complete entry.
                while tracks.is_empty() || c.has_remaining() {
                    let (id, track) = c.scope_indexed(f.track, tracks.len() as u32, |entry| {
                        let codec = match shared {
                            Some(codec) => codec,
                            None => entry
                                .try_map_u32_be(VideoTrackInfo::F.codec, VideoFourCC::try_from)?,
                        };
                        let id = entry.try_map_u8(f.track_id, |id| {
                            if tracks.contains_key(&id) {
                                return Err(FLVError::DuplicateVideoTrackId(id));
                            }
                            Ok(id)
                        })?;
                        let track = entry.length_prefixed(
                            f.track_data_size,
                            LengthPrefix::U24Be,
                            f.track_data,
                            |data| Self::read_track(data, packet_type, codec, true),
                        )?;
                        Ok::<_, FLVError>((id, track))
                    })?;
                    tracks.insert(id, track);
                }
            }
        }

        Ok(Self {
            packet_type,
            frame_type,
            packet_mod_ex,
            track_type,
            video_command: None,
            tracks,
        })
    }
}

impl WireInspect for ExVideoTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let (frame, packet) =
            cursor.msb_fields::<1, _, _, _, _>(Self::F.flags, Self::read_flags)?;
        Self::read_after_flags(cursor, frame, packet)
    }
}

impl WireDecode for ExVideoTagHeader {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

/// The caller already consumed the first byte. Validate it using the same
/// grammar, without assigning any of its bits to the remaining input.
impl WireInspectWith<u8> for ExVideoTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(cursor: &mut C, header: u8) -> Result<Self, Self::Error> {
        let (frame, packet) = Self::read_flags(&mut MsbBitReader::new(&[header]))?;
        Self::read_after_flags(cursor, frame, packet)
    }
}

impl WireDecodeWith<u8> for ExVideoTagHeader {
    type Error = FLVError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: u8,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}
