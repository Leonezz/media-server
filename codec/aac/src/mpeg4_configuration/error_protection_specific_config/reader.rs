use wire_codec::{BitCursor, BitDecode, BitDecodeWith, BitRead, BitReadCursor};

use crate::errors::AACCodecError;

use super::{
    ErrorProtectionSpecificConfig, JOINT_REED_SOLOMON, PredefinedSet, PredefinedSetClass,
    REED_SOLOMON, SRCPC,
};

impl PredefinedSetClass {
    fn decode_bits_cursor<C: BitCursor>(
        reader: &mut C,
        header: (u8, u8),
    ) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        let (interleave_type, number_of_concatenated_frame) = header;
        let length_escape = reader.bit(f.length_escape)?;
        let rate_escape = reader.bit(f.rate_escape)?;
        let crclen_escape = reader.bit(f.crclen_escape)?;
        let concatenate_flag = if number_of_concatenated_frame != 1 {
            Some(reader.bit(f.concatenate_flag)?)
        } else {
            None
        };
        let fec_type = reader.u8_bits(f.fec_type, 2)?;
        let termination_switch = if fec_type == SRCPC {
            Some(reader.bit(f.termination_switch)?)
        } else {
            None
        };
        let interleave_switch = if interleave_type == 2 {
            let field = match fec_type {
                SRCPC => f.interleave_switch.when(true),
                REED_SOLOMON | JOINT_REED_SOLOMON => f.interleave_switch.when(false),
                _ => f.interleave_switch.unresolved(),
            };
            Some(reader.u8_bits(field, 2)?)
        } else {
            None
        };
        let class_optional = reader.bit(f.class_optional)?;
        let number_of_bits_for_length = if length_escape {
            Some(reader.u8_bits(f.number_of_bits_for_length, 4)?)
        } else {
            None
        };
        let class_length = if !length_escape {
            Some(reader.u16_bits(f.class_length, 16)?)
        } else {
            None
        };
        let class_rate_7bits = if !rate_escape && fec_type != SRCPC {
            Some(reader.u8_bits(f.class_rate_7bits, 7)?)
        } else {
            None
        };
        let class_rate_5bits = if !rate_escape && fec_type == SRCPC {
            Some(reader.u8_bits(f.class_rate_5bits, 5)?)
        } else {
            None
        };
        let class_crclen = if !crclen_escape {
            Some(reader.u8_bits(f.class_crclen, 5)?)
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

impl PredefinedSet {
    fn decode_bits_cursor<C: BitCursor>(
        reader: &mut C,
        header: (u8, u8),
    ) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        let number_of_class = reader.u8_bits(f.number_of_class, 6)?;
        let mut class = Vec::with_capacity(number_of_class as usize);
        for index in 0..number_of_class {
            class.push(reader.scope_indexed(f.class, u32::from(index), |c| {
                PredefinedSetClass::decode_bits_cursor(c, header)
            })?);
        }
        let class_reordered_output = reader.bit(f.class_reordered_output)?;
        let class_output_order = if class_reordered_output {
            let mut output_order = Vec::with_capacity(number_of_class as usize);
            for index in 0..number_of_class {
                output_order.push(reader.scope_indexed(
                    f.class_output_order,
                    u32::from(index),
                    |c| {
                        c.try_map_bits(f.class_index, 6, |v| {
                            if v >= u64::from(number_of_class) {
                                return Err(AACCodecError::InvalidSyntax(
                                    "invalid protection class index",
                                ));
                            }
                            Ok(v as u8)
                        })
                    },
                )?);
            }
            Some(output_order)
        } else {
            None
        };
        Ok(Self {
            class,
            class_output_order,
        })
    }
}

impl ErrorProtectionSpecificConfig {
    pub(in crate::mpeg4_configuration) fn decode_bits_cursor<C: BitCursor>(
        reader: &mut C,
    ) -> Result<Self, AACCodecError> {
        let f = &Self::F;
        let number_of_predefined_set = reader.u8_bits(f.number_of_predefined_set, 8)?;
        let interleave_type =
            reader.try_map_bits(f.interleave_type, 2, |v| Self::check_interleave(v as u8))?;
        let bit_stuffing = reader.u8_bits(f.bit_stuffing, 3)?;
        let number_of_concatenated_frame =
            reader.try_map_bits(f.number_of_concatenated_frame, 3, |v| {
                Self::check_frame_count(v as u8)
            })?;
        let mut predefined_sets = Vec::with_capacity(number_of_predefined_set as usize);
        for index in 0..number_of_predefined_set {
            predefined_sets.push(reader.scope_indexed(
                f.predefined_sets,
                u32::from(index),
                |c| {
                    PredefinedSet::decode_bits_cursor(
                        c,
                        (interleave_type, number_of_concatenated_frame),
                    )
                },
            )?);
        }
        let header_protection = reader.bit(f.header_protection)?;
        let (header_rate, header_crclen) = if header_protection {
            (
                Some(reader.u8_bits(f.header_rate, 5)?),
                Some(reader.u8_bits(f.header_crclen, 5)?),
            )
        } else {
            (None, None)
        };
        Ok(Self {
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

impl BitDecodeWith<(u8, u8)> for PredefinedSetClass {
    type Error = AACCodecError;
    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        header: (u8, u8),
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader), header)
    }
}

impl BitDecodeWith<(u8, u8)> for PredefinedSet {
    type Error = AACCodecError;
    fn decode_bits_with<R: BitRead + ?Sized>(
        reader: &mut R,
        header: (u8, u8),
    ) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader), header)
    }
}

impl BitDecode for ErrorProtectionSpecificConfig {
    type Error = AACCodecError;
    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        Self::decode_bits_cursor(&mut BitReadCursor::new(reader))
    }
}
