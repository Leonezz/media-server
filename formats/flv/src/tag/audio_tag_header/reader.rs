use tokio_util::bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect, WireInspectWith,
    WireSchema,
};

use crate::{errors::FLVError, tag::enhanced::ex_audio::ex_audio_header::ExAudioTagHeader};

use super::{AudioTagHeader, LegacyAudioTagHeader, SoundFormat, SoundRate, SoundSize, SoundType};

#[derive(WireSchema)]
#[wire(name = "audio_tag_header")]
#[wire_transient(enhanced)]
struct AudioTagHeaderSchema;

impl WireInspect for AudioTagHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &AudioTagHeaderSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let mut first = [0u8; 1];
        if c.peek_up_to(&mut first) == 0 {
            return Err(FLVError::Wire(wire_codec::WireCodecError::eof_bytes(1, 0)));
        }
        if ((first[0] >> 4) & 0b1111) == 9 {
            let ex_header = c.scope(AudioTagHeaderSchema::F.enhanced, |ec| {
                let header = ec.u8(AudioTagHeaderSchema::F.enhanced)?;
                ExAudioTagHeader::decode_wire_with(ec, header)
            })?;
            return Ok(AudioTagHeader::Enhanced(ex_header));
        }

        let lf = &LegacyAudioTagHeader::F;
        let (sound_format, sound_rate, sound_size, sound_type) = c
            .msb_fields::<1, _, _, FLVError, _>(lf.flags, |b| {
                let fmt = b.try_map_bits(lf.sound_format, 4, |v| SoundFormat::try_from(v as u8))?;
                let rate = b.try_map_bits(lf.sound_rate, 2, |v| SoundRate::try_from(v as u8))?;
                let size = b.try_map_bit(lf.sound_size, |bit| {
                    Ok::<_, FLVError>(SoundSize::from(u8::from(bit)))
                })?;
                let st = b.try_map_bit(lf.sound_type, |bit| {
                    Ok::<_, FLVError>(SoundType::from(u8::from(bit)))
                })?;
                Ok((fmt, rate, size, st))
            })?;

        let aac_packet_type = if sound_format == SoundFormat::AAC {
            Some(c.try_map_u8(lf.aac_packet_type, |b| Ok::<_, FLVError>(b.into()))?)
        } else {
            None
        };
        Ok(AudioTagHeader::Legacy(LegacyAudioTagHeader {
            sound_format,
            sound_rate,
            sound_size,
            sound_type,
            aac_packet_type,
        }))
    }
}

impl WireDecode for AudioTagHeader {
    type Error = FLVError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}
