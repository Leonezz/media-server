use codec_h264::{nalu::NalUnit, nalu_header::NaluHeader};
use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecodeWith, WireEncode};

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
#[derive(Debug)]
pub struct SingleNalUnit(pub NalUnit);

impl SingleNalUnit {
    #[inline]
    pub fn encoded_len(&self) -> usize {
        self.0.encoded_len()
    }
}

impl WireDecodeWith<u8> for SingleNalUnit {
    type Error = RtpH264Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: u8,
    ) -> Result<Self, Self::Error> {
        let nal_header: NaluHeader = header.try_into()?;
        Ok(Self(NalUnit::decode_with(reader, nal_header)?))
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
