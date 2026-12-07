use tokio_util::either::Either;
use wire_codec::{ByteWriter, WireEncode};

use crate::codec::mpeg4_generic::errors::RtpMpeg4Error;

use super::{AccessUnit, AccessUnitFragment, AccessUnitSection};

impl WireEncode for AccessUnit {
    type Error = RtpMpeg4Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&self.body);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl WireEncode for AccessUnitFragment {
    type Error = RtpMpeg4Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&self.body);
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

impl WireEncode for AccessUnitSection {
    type Error = RtpMpeg4Error;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match &self.access_units_or_fragment {
            Either::Left(aus) => {
                for item in aus {
                    item.encode(writer)?;
                }
            }
            Either::Right(frag) => frag.encode(writer)?,
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
