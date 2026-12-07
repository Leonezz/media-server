use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode, WireDecodeWith};

use crate::{errors::FLVError, tag::enhanced::ex_audio::ex_audio_header::ExAudioTagHeader};

use super::{
    AACPacketType, AudioTagHeader, LegacyAudioTagHeader, SoundFormat, SoundRate, SoundSize,
    SoundType,
};

impl WireDecode for AudioTagHeader {
    type Error = FLVError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let first_byte = reader.read_u8()?;

        if ((first_byte >> 4) & 0b1111) == 9 {
            let ex_header = ExAudioTagHeader::decode_with(reader, first_byte)?;
            return Ok(AudioTagHeader::Enhanced(ex_header));
        }

        let sound_format: SoundFormat = ((first_byte >> 4) & 0b1111).try_into()?;
        let sound_rate: SoundRate = ((first_byte >> 2) & 0b11).try_into()?;
        let sound_size: SoundSize = ((first_byte >> 1) & 0b1).into();
        let sound_type: SoundType = (first_byte & 0b1).into();
        let mut aac_packet_type: Option<AACPacketType> = None;
        if sound_format == SoundFormat::AAC {
            let aac_type_byte = reader.read_u8()?;
            aac_packet_type = Some(aac_type_byte.into());
        }
        Ok(AudioTagHeader::Legacy(LegacyAudioTagHeader {
            sound_format,
            sound_rate,
            sound_size,
            sound_type,
            aac_packet_type,
        }))
    }
}
