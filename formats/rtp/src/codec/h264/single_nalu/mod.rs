use bytes::Buf;
use codec_h264::{nalu::NalUnit, nalu_header::NaluHeader};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspectWith,
    WireSchema,
};

use super::errors::RtpH264Error;

// @see: RFC 6184 5.6. Single NAL Unit Packet
/// ```text
///  0                    1                  2                   3
///  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |F|NRI|  Type   |                                               |
/// +-+-+-+-+-+-+-+-+                                               |
/// |                                                               |
/// |               Bytes 2..n of a single NAL unit                 |
/// |                                                               |
/// |                               +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// |                               :...OPTIONAL RTP padding        |
/// +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
/// ```
#[derive(Debug, WireSchema)]
#[wire(name = "rtp_h264_single_nal_unit", spec = media_standards::RFC6184, syntax = "5.6")]
pub struct SingleNalUnit(
    #[wire(
        name = "nal_unit",
        domain = Opaque,
        doc = "Remaining bytes of the single H.264 NAL unit following its leading 1-byte NAL header."
    )]
    pub NalUnit,
);

impl SingleNalUnit {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.0.encoded_len()
    }
}

impl WireInspectWith<u8> for SingleNalUnit {
    type Error = RtpH264Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(cursor: &mut C, header: u8) -> Result<Self, Self::Error> {
        let nal_header: NaluHeader = header.try_into()?;
        let bytes = cursor.remaining_bytes(Self::F.nal_unit);
        let mut r = ByteReader::new(bytes);
        Ok(Self(NalUnit::decode_with(&mut r, nal_header)?))
    }
}

impl WireDecodeWith<u8> for SingleNalUnit {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: u8,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}

impl WireEncode for SingleNalUnit {
    type Error = RtpH264Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.0.encode(writer)?;
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
