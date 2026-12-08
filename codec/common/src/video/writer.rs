use wire_codec::{
    ByteWriter, NaluPackaging, WireEncode, WireEncodeWith, nalu::write_annexb_start_code,
};

use crate::errors::CodecCommonError;

use super::VideoFrameUnit;

impl WireEncodeWith<NaluPackaging> for VideoFrameUnit {
    type Error = CodecCommonError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        packaging: NaluPackaging,
    ) -> Result<(), Self::Error> {
        match self {
            Self::H264 { nal_units } => match packaging {
                NaluPackaging::AnnexB {
                    four_byte_start_code,
                } => {
                    for unit in nal_units {
                        write_annexb_start_code(writer, four_byte_start_code);
                        unit.encode(writer)?;
                    }
                }
                NaluPackaging::LengthPrefixed { len_bytes } => {
                    if !matches!(len_bytes, 1 | 2 | 4) {
                        return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
                            len_bytes.wrapping_sub(1),
                        ));
                    }
                    for unit in nal_units {
                        writer.write_uint_be(len_bytes as usize, unit.encoded_len() as u64)?;
                        unit.encode(writer)?;
                    }
                }
            },
            Self::Hevc { nal_units } => match packaging {
                NaluPackaging::AnnexB {
                    four_byte_start_code,
                } => {
                    for unit in nal_units {
                        write_annexb_start_code(writer, four_byte_start_code);
                        unit.encode(writer)?;
                    }
                }
                NaluPackaging::LengthPrefixed { len_bytes } => {
                    if !matches!(len_bytes, 1 | 2 | 4) {
                        return Err(CodecCommonError::InvalidNaluSizeLengthMinueOne(
                            len_bytes.wrapping_sub(1),
                        ));
                    }
                    for unit in nal_units {
                        writer.write_uint_be(len_bytes as usize, unit.encoded_len() as u64)?;
                        unit.encode(writer)?;
                    }
                }
            },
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
