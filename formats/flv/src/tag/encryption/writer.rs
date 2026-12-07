use wire_codec::{ByteWriter, WireEncode};

use crate::errors::FLVError;

use super::{EncryptionFilterParams, EncryptionTagHeader, SelectiveEncryptionFilterParams};

impl WireEncode for EncryptionTagHeader {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.num_filters);
        amf_formats::amf0::Value::write_string(writer, &self.filter_name)?;
        writer.write_u24_be(self.length)?;
        Ok(())
    }
}

impl WireEncode for EncryptionFilterParams {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&self.iv);
        Ok(())
    }
}

impl WireEncode for SelectiveEncryptionFilterParams {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if let Some(iv) = self.iv {
            writer.write_u8(0b1000_0000);
            writer.write_slice(&iv);
        } else {
            writer.write_u8(0);
        }
        Ok(())
    }
}
