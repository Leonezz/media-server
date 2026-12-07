use std::collections::HashMap;

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecodeWith};

use crate::errors::FLVError;

use super::OnMetaData;

impl WireDecodeWith<amf_formats::Version> for OnMetaData {
    type Error = FLVError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: amf_formats::Version,
    ) -> Result<Self, Self::Error> {
        let name = amf_formats::Value::decode_with(reader, header)?;
        let name_valid = match name.try_as_str() {
            None => false,
            Some(name) => name == "@setDataFrame",
        };
        if !name_valid {
            return Err(FLVError::InvalidOnMetaData(format!(
                "expect @setDataFrame, got: {:?}",
                name
            )));
        }
        let name = amf_formats::Value::decode_with(reader, header)?;
        let name_valid = match name.try_as_str() {
            None => false,
            Some(name) => name == "onMetaData",
        };

        if !name_valid {
            return Err(FLVError::InvalidOnMetaData(format!(
                "expect onMetaData, got: {:?}",
                name
            )));
        }

        let key_value_pairs = amf_formats::Value::decode_with(reader, header)?.try_into_pairs();

        match key_value_pairs {
            Err(value) => Err(FLVError::InvalidOnMetaData(format!(
                "expect key value pairs, got {:?}",
                value
            ))),
            Ok(pairs) => {
                let mut value_map: HashMap<String, amf_formats::Value> = HashMap::new();
                for (k, v) in pairs {
                    value_map.insert(k, v);
                }
                Ok(value_map.into())
            }
        }
    }
}
