use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    BitRead, ByteCursor, ByteReader, MsbBitReader, StructSchema, WireDecodeWith, WireInspectWith,
};

use crate::codec::mpeg4_generic::{errors::RtpMpeg4Error, parameters::rfc3640::RtpMpeg4Fmtp};

use super::AuxiliaryData;

impl WireInspectWith<&RtpMpeg4Fmtp> for AuxiliaryData {
    type Error = RtpMpeg4Error;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        param: &RtpMpeg4Fmtp,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let auxiliary_data_size_length = param.auxiliary_width()?;
        if auxiliary_data_size_length == 0 {
            return Err(RtpMpeg4Error::AuxiliaryDataEmpty);
        }

        let len_bits = auxiliary_data_size_length as usize;
        let init_bytes_len = len_bits.div_ceil(8);
        let first_part = cursor.bytes(f.auxiliary_data_size, init_bytes_len)?;
        let auxiliary_data_size = {
            let mut br = MsbBitReader::new(&first_part);
            br.read_bits(auxiliary_data_size_length)?
        };

        let total_bits = usize::try_from(auxiliary_data_size)
            .ok()
            .and_then(|size| size.checked_add(len_bits))
            .ok_or_else(|| RtpMpeg4Error::SyntaxError("auxiliary data length overflow".into()))?;
        let total_bytes_len = total_bits.div_ceil(8);
        let rest = cursor.bytes(f.data, total_bytes_len - init_bytes_len)?;
        let mut raw_section = Vec::with_capacity(total_bytes_len);
        raw_section.extend_from_slice(&first_part);
        raw_section.extend_from_slice(&rest);

        let mut br = MsbBitReader::new(&raw_section);
        br.skip_bits(len_bits as u32)?;
        let bytes_cnt = (auxiliary_data_size / 8) as usize;
        let remaining_bits = (auxiliary_data_size % 8) as u32;
        let mut data = br.read_bytes_vec(bytes_cnt)?;
        if remaining_bits > 0 {
            data.push(br.read_u8(remaining_bits)?);
        }

        Ok(Self {
            auxiliary_data_size,
            data: Bytes::from(data),
        })
    }
}

impl WireDecodeWith<&RtpMpeg4Fmtp> for AuxiliaryData {
    type Error = RtpMpeg4Error;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        param: &RtpMpeg4Fmtp,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, param)
    }
}

#[test]
fn rejects_invalid_width_overflow_and_truncated_auxiliary_data() {
    for (width, bytes) in [
        (65, &[0u8; 8][..]),
        (64, &[255u8; 8][..]),
        (16, &[0u8, 16][..]),
    ] {
        let param = RtpMpeg4Fmtp {
            auxiliary_data_size_length: Some(width),
            ..Default::default()
        };
        assert!(AuxiliaryData::decode_with(&mut ByteReader::new(bytes), &param).is_err());
    }
}
