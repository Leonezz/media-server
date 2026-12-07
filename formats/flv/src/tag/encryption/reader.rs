use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode};

use crate::errors::FLVError;

use super::{EncryptionFilterParams, EncryptionTagHeader, SelectiveEncryptionFilterParams};

impl WireDecode for EncryptionTagHeader {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let num_filters = reader.read_u8()?;
        let name = amf_formats::amf0::Value::decode(reader)?;
        let filter_name = match name {
            amf_formats::amf0::Value::String(str) => str,
            _ => {
                return Err(FLVError::UnexpectedValue(format!(
                    "expect string for encryption tag header filter name, got {:?} instead",
                    name
                )));
            }
        };

        let length = reader.read_u24_be()?;
        Ok(EncryptionTagHeader {
            num_filters,
            filter_name,
            length,
        })
    }
}

impl WireDecode for EncryptionFilterParams {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let iv = reader.read_array::<16>()?;
        Ok(Self { iv })
    }
}

impl WireDecode for SelectiveEncryptionFilterParams {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let byte = reader.read_u8()?;
        let au = ((byte >> 7) & 0b1) != 0;
        if au {
            let iv = reader.read_array::<16>()?;
            return Ok(Self { iv: Some(iv) });
        }
        Ok(SelectiveEncryptionFilterParams { iv: None })
    }
}
