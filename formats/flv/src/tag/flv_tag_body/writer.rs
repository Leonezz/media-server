use tokio_util::either::Either;
use wire_codec::{ByteWriter, WireEncode};

use crate::errors::FLVError;

use super::Filter;

impl WireEncode for Filter {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.encryption_header.encode(writer)?;
        match &self.filter_params.filter_params {
            Either::Left(encryption_params) => {
                encryption_params.encode(writer)?;
            }
            Either::Right(se_params) => {
                se_params.encode(writer)?;
            }
        }
        Ok(())
    }
}
