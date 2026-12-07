use wire_codec::{ByteWriter, WireEncode};

use crate::errors::FLVError;

use super::ex_audio_body::{
    AudioChannel, AudioChannelOrder, AudioMultichannelConfig, make_channel_masks,
};

impl WireEncode for AudioMultichannelConfig {
    type Error = FLVError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u8(self.channel_order.into());
        writer.write_u8(self.channel_mapping.len() as u8);
        match self.channel_order {
            AudioChannelOrder::Unspecified => {}
            AudioChannelOrder::Custom => {
                for v in &self.channel_mapping {
                    writer.write_u8(<AudioChannel as Into<u8>>::into(*v));
                }
            }
            AudioChannelOrder::Native => {
                let mask = make_channel_masks(&self.channel_mapping);
                writer.write_u32_be(mask);
            }
        }
        Ok(())
    }
}
