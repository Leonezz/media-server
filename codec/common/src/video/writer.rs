use wire_codec::{
    ByteWriter, NaluPackaging, WireCodecError, WireEncode, WireEncodeWith,
    nalu::write_annexb_start_code,
};

use crate::errors::CodecCommonError;

use super::VideoFrameUnit;

/// Validate the entire access unit before appending its first length field.
/// A codec error later in the batch must also roll back any earlier NALs.
fn write_nalus<'a, T: WireEncode + 'a>(
    writer: &mut ByteWriter<'_>,
    packaging: NaluPackaging,
    units: impl Iterator<Item = &'a T> + Clone,
    encoded_len: impl Fn(&T) -> usize,
    requires_zero: impl Fn(usize, &T) -> bool,
) -> Result<(), CodecCommonError>
where
    CodecCommonError: From<T::Error>,
{
    if let NaluPackaging::LengthPrefixed { len_bytes } = packaging {
        let max = match len_bytes {
            1 => u8::MAX as usize,
            2 => u16::MAX as usize,
            4 => u32::MAX as usize,
            _ => {
                return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
                    len_bytes.wrapping_sub(1),
                ));
            }
        };
        if let Some(value) = units.clone().map(&encoded_len).find(|&size| size > max) {
            return Err(CodecCommonError::Wire(WireCodecError::LengthOverflow {
                value,
                max,
            }));
        }
    }
    writer.transaction(|writer| {
        for (index, unit) in units.enumerate() {
            match packaging {
                NaluPackaging::AnnexB {
                    four_byte_start_code,
                } => write_annexb_start_code(
                    writer,
                    four_byte_start_code || requires_zero(index, unit),
                ),
                NaluPackaging::LengthPrefixed { len_bytes } => writer
                    .write_uint_be(len_bytes as usize, encoded_len(unit) as u64)
                    .map_err(CodecCommonError::Wire)?,
            }
            unit.encode(writer)?;
        }
        Ok(())
    })
}

impl WireEncodeWith<NaluPackaging> for VideoFrameUnit {
    type Error = CodecCommonError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        packaging: NaluPackaging,
    ) -> Result<(), Self::Error> {
        match self {
            Self::H264 { nal_units } => write_nalus(
                writer,
                packaging,
                nal_units.iter(),
                |n| n.encoded_len(),
                |_, _| false,
            )?,
            Self::Hevc { nal_units } => write_nalus(
                writer,
                packaging,
                nal_units.iter(),
                |n| n.encoded_len(),
                |_, _| false,
            )?,
            Self::Vvc { unit } => write_nalus(
                writer,
                packaging,
                unit.units().iter().map(|(nal, ())| nal),
                codec_vvc::VvcNalUnit::encoded_len,
                |index, nal| nal.header().nal_unit_type.requires_zero_byte(index == 0),
            )?,
            Self::Av2 { unit } => writer.transaction(|w| {
                for located in unit.obus() {
                    located.obu.encode(w)?;
                }
                Ok::<_, CodecCommonError>(())
            })?,
            Self::Av1 { frame } | Self::Vp8 { frame } | Self::Vp9 { frame } => {
                writer.write_slice(frame);
            }
        }
        Ok(())
    }

    fn encoded_size_hint_with(&self, ctx: &NaluPackaging) -> usize {
        let delim = match ctx {
            NaluPackaging::AnnexB {
                four_byte_start_code: true,
            } => 4,
            NaluPackaging::AnnexB {
                four_byte_start_code: false,
            } => 3,
            NaluPackaging::LengthPrefixed { len_bytes } => *len_bytes as usize,
        };
        self.bytes_cnt(delim)
    }
}

/// Default `WireEncode` writes Annex-B (`00 00 01` start codes).
impl WireEncode for VideoFrameUnit {
    type Error = CodecCommonError;

    #[inline]
    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.encode_with(
            writer,
            NaluPackaging::AnnexB {
                four_byte_start_code: false,
            },
        )
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.bytes_cnt(3)
    }
}
