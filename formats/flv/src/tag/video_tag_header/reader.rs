use bytes::Buf;
use wire_codec::{BitCursor, ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect};

use crate::{errors::FLVError, tag::enhanced::ex_video::ex_video_header::ExVideoTagHeader};

use super::{
    AVCPacketType, CodecID, FrameTypeFLV, LegacyVideoTagHeader, VideoCommand, VideoTagHeader,
};

impl WireInspect for VideoTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let mut first = [0u8; 1];
        // Look ahead only to dispatch. Let the cursor record a truncated flags
        // byte when the input is empty, before either interpretation succeeds.
        if c.peek_up_to(&mut first) != 0 && first[0] & ExVideoTagHeader::IS_EX_HEADER_BIT != 0 {
            let ex_header = c.scope(Self::F.enhanced, ExVideoTagHeader::decode_wire)?;
            return Ok(VideoTagHeader::Enhanced(ex_header));
        }

        let lf = &LegacyVideoTagHeader::F;
        let (frame_type, codec_id) = c.msb_fields::<1, _, _, FLVError, _>(lf.flags, |b| {
            let ft = b.try_map_bits(lf.frame_type, 4, |v| FrameTypeFLV::try_from(v as u8))?;
            let cid = b.try_map_bits(lf.codec_id, 4, |v| CodecID::try_from(v as u8))?;
            Ok((ft, cid))
        })?;

        let video_command = if frame_type == FrameTypeFLV::CommandFrame {
            Some(c.try_map_u8(lf.video_command, VideoCommand::try_from)?)
        } else {
            None
        };

        let (avc_packet_type, composition_time) =
            if codec_id == CodecID::AVC || codec_id == CodecID::HEVC || codec_id == CodecID::AV1 {
                let pt = c.try_map_u8(lf.avc_packet_type, AVCPacketType::try_from)?;
                let time = c.i24_be(lf.composition_time)?;
                (Some(pt), Some(time))
            } else {
                (None, None)
            };

        Ok(VideoTagHeader::Legacy(LegacyVideoTagHeader {
            frame_type,
            codec_id,
            video_command,
            avc_packet_type,
            composition_time,
        }))
    }
}

impl WireDecode for VideoTagHeader {
    type Error = FLVError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
