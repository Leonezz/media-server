use wire_codec::{BitEncode, BitWrite};

use crate::errors::H264CodecError;

use super::ScalingListRaw;

impl<const C: usize> BitEncode for ScalingListRaw<C> {
    type Error = H264CodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        for delta in self.delta_scale.iter().flatten() {
            writer.write_se(*delta)?;
        }
        Ok(())
    }
}
