use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode, WireDecodeWith};

use crate::{errors::H264CodecError, nalu::NalUnit, nalu_header::NaluHeader};

impl WireDecode for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let header = NaluHeader::decode(reader)?;
        let body = reader.read_remaining_bytes();
        Ok(Self { header, body })
    }
}

impl WireDecodeWith<NaluHeader> for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: NaluHeader,
    ) -> Result<Self, Self::Error> {
        let body = reader.read_remaining_bytes();
        Ok(Self { header, body })
    }
}

impl WireDecodeWith<(NaluHeader, usize)> for NalUnit {
    type Error = H264CodecError;

    #[inline]
    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        (header, body_len): (NaluHeader, usize),
    ) -> Result<Self, Self::Error> {
        let body = reader.read_bytes(body_len)?;
        Ok(Self { header, body })
    }
}
