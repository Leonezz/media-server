use std::io;

use tokio_util::bytes::{Buf, Bytes};
use utils::traits::reader::{ReadExactFrom, ReadFrom, ReadRemainingFrom};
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

// Temporary legacy compatibility shims (removed in PR-2 once remaining formats migrate)
impl<R: io::Read> ReadRemainingFrom<NaluHeader, R> for NalUnit {
    type Error = H264CodecError;

    fn read_remaining_from(header: NaluHeader, reader: &mut R) -> Result<Self, Self::Error> {
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes)?;
        Ok(Self {
            header,
            body: Bytes::from(bytes),
        })
    }
}

impl<R: io::Read> ReadRemainingFrom<(NaluHeader, usize), R> for NalUnit {
    type Error = H264CodecError;

    fn read_remaining_from(
        (header, body_size): (NaluHeader, usize),
        reader: &mut R,
    ) -> Result<Self, Self::Error> {
        let mut bytes = vec![0u8; body_size];
        reader.read_exact(&mut bytes)?;
        Ok(Self {
            header,
            body: Bytes::from(bytes),
        })
    }
}

impl<R: io::Read> ReadFrom<R> for NalUnit {
    type Error = H264CodecError;

    fn read_from(reader: &mut R) -> Result<Self, Self::Error> {
        let mut first = [0u8; 1];
        reader.read_exact(&mut first)?;
        let header: NaluHeader = first[0].try_into()?;
        Self::read_remaining_from(header, reader)
    }
}

impl<R: io::Read> ReadExactFrom<R> for NalUnit {
    type Error = H264CodecError;

    fn read_exact_from(length: usize, reader: &mut R) -> Result<Self, Self::Error> {
        if length == 0 {
            return Err(H264CodecError::SyntaxError(
                "empty NALU in read_exact_from".to_owned(),
            ));
        }
        let mut first = [0u8; 1];
        reader.read_exact(&mut first)?;
        let header: NaluHeader = first[0].try_into()?;
        Self::read_remaining_from((header, length - 1), reader)
    }
}
