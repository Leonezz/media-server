use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::TTSSequence;

impl BitEncode for TTSSequence {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(5, self.tts_sequence_id as u64)?;
        writer.write_bits(18, self.language_code as u64)?;
        writer.write_bit(self.gender_enable);
        writer.write_bit(self.age_enable);
        writer.write_bit(self.speech_rate_enable);
        writer.write_bit(self.prosody_enable);
        writer.write_bit(self.video_enable);
        writer.write_bit(self.lip_shape_enable);
        writer.write_bit(self.trick_mode_enable);
        Ok(())
    }
}
