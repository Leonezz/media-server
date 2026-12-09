use tokio_util::bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect, WireInspectWith,
    WireSchema,
};

use crate::{errors::FLVError, tag::enhanced::ex_video::ex_video_header::ExVideoTagHeader};

use super::{
    AVCPacketType, CodecID, FrameTypeFLV, LegacyVideoTagHeader, VideoCommand, VideoTagHeader,
};

#[derive(WireSchema)]
#[wire(name = "video_tag_header")]
#[wire_transient(enhanced)]
struct VideoTagHeaderSchema;

impl WireInspect for VideoTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &VideoTagHeaderSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let mut first = [0u8; 1];
        if c.peek_up_to(&mut first) == 0 {
            return Err(FLVError::Wire(wire_codec::WireCodecError::eof_bytes(1, 0)));
        }
        let is_ex_header = ((first[0] >> 7) & 0b1) == 0b1;
        if is_ex_header {
            let ex_header = c.scope(VideoTagHeaderSchema::F.enhanced, |ec| {
                let header = ec.u8(VideoTagHeaderSchema::F.enhanced)?;
                ExVideoTagHeader::decode_wire_with(ec, header)
            })?;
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
                let time = c.u24_be(lf.composition_time)?;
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
