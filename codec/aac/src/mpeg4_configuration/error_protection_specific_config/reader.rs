use wire_codec::{BitDecode, BitDecodeWith, BitRead};

use crate::errors::AACCodecError;

use super::{ErrorProtectionSpecificConfig, PredefinedSet, PredefinedSetClass};

impl BitDecodeWith<(u8, u8)> for PredefinedSetClass {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        header: (u8, u8),
    ) -> Result<Self, Self::Error> {
        let (interleave_type, number_of_concatenated_frame) = header;
        let length_escape = reader.read_bit()?;
        let rate_escape = reader.read_bit()?;
        let crclen_escape = reader.read_bit()?;
        let concatenate_flag = if number_of_concatenated_frame != 1 {
            Some(reader.read_bit()?)
        } else {
            None
        };
        let fec_type = reader.read_u8(2)?;
        let termination_switch = if fec_type == 0 {
            Some(reader.read_bit()?)
        } else {
            None
        };
        let interleave_switch = if interleave_type == 2 {
            Some(reader.read_u8(2)?)
        } else {
            None
        };
        let class_optional = reader.read_bit()?;
        let number_of_bits_for_length = if length_escape {
            Some(reader.read_u8(4)?)
        } else {
            None
        };
        let class_length = if !length_escape {
            Some(reader.read_u16(16)?)
        } else {
            None
        };
        let class_rate_7bits = if !rate_escape && fec_type != 0 {
            Some(reader.read_u8(7)?)
        } else {
            None
        };
        let class_rate_5bits = if !rate_escape && fec_type == 0 {
            Some(reader.read_u8(5)?)
        } else {
            None
        };
        let class_crclen = if !crclen_escape {
            Some(reader.read_u8(5)?)
        } else {
            None
        };
        Ok(Self {
            length_escape,
            rate_escape,
            crclen_escape,
            concatenate_flag,
            fec_type,
            termination_switch,
            interleave_switch,
            class_optional,
            number_of_bits_for_length,
            class_length,
            class_rate_7bits,
            class_rate_5bits,
            class_crclen,
        })
    }
}

impl BitDecodeWith<(u8, u8)> for PredefinedSet {
    type Error = AACCodecError;

    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        header: (u8, u8),
    ) -> Result<Self, Self::Error> {
        let number_of_class = reader.read_u8(6)?;
        let mut class = Vec::with_capacity(number_of_class as usize);
        for _ in 0..number_of_class {
            class.push(PredefinedSetClass::decode_bits_with(reader, header)?);
        }
        let class_reordered_output = reader.read_bit()?;
        let class_output_order = if class_reordered_output {
            let mut output_order = Vec::with_capacity(number_of_class as usize);
            for _ in 0..number_of_class {
                output_order.push(reader.read_u8(6)?);
            }
            Some(output_order)
        } else {
            None
        };
        Ok(Self {
            number_of_class,
            class,
            class_reordered_output,
            class_output_order,
        })
    }
}

impl BitDecode for ErrorProtectionSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let number_of_predefined_set = reader.read_u8(8)?;
        let interleave_type = reader.read_u8(2)?;
        let bit_stuffing = reader.read_u8(3)?;
        let number_of_concatenated_frame = reader.read_u8(3)?;
        let mut predefined_sets = Vec::with_capacity(number_of_predefined_set as usize);
        for _ in 0..number_of_predefined_set {
            predefined_sets.push(PredefinedSet::decode_bits_with(
                reader,
                (interleave_type, number_of_concatenated_frame),
            )?);
        }
        let header_protection = reader.read_bit()?;
        let (header_rate, header_crclen) = if header_protection {
            (Some(reader.read_u8(5)?), Some(reader.read_u8(5)?))
        } else {
            (None, None)
        };
        Ok(Self {
            number_of_predefined_set,
            interleave_type,
            bit_stuffing,
            number_of_concatenated_frame,
            predefined_sets,
            header_protection,
            header_rate,
            header_crclen,
        })
    }
}
