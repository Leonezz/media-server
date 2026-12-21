//! Leading syntax of an externally delimited AAC raw_data_block().
//! ISO/IEC 13818-7 §8.2.1. Remaining elements require entropy decoding.
use tokio_util::bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, StructSchema, WireDecode, WireInspect, WireSchema,
};

use crate::errors::{AACCodecError, AACCodecResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "aac_raw_data_block")]
#[wire_scope(first_element)]
#[wire_transient(common_window)]
#[wire_transient(ind_sw_cce_flag)]
#[wire_transient(data_byte_align_flag)]
#[wire_transient(count)]
#[wire_transient(element_data_prefix)]
#[wire_transient(byte_alignment)]
#[wire_transient(coded_data)]
#[wire_transient(trailing_data)]
pub struct RawDataBlockPrefix {
    id_syn_ele: u8,
    pub element_instance_tag: Option<u8>,
}

impl RawDataBlockPrefix {
    pub const ID_BITS: u32 = 3;

    /// Error-resilient object types have their own element ordering.
    pub fn matches_config(
        config: &crate::mpeg4_configuration::audio_specific_config::AudioSpecificConfig,
    ) -> bool {
        use crate::mpeg4_configuration::audio_specific_config::audio_object_type::AudioObjectType;
        matches!(
            config.audio_object_type,
            AudioObjectType::AACMain
                | AudioObjectType::AACLC
                | AudioObjectType::AACSSR
                | AudioObjectType::AACLTP
        )
    }

    pub fn element_name(self) -> &'static str {
        ["SCE", "CPE", "CCE", "LFE", "DSE", "PCE", "FIL", "END"][usize::from(self.id_syn_ele)]
    }

    pub fn starts_with_end(self) -> bool {
        self.id_syn_ele == 7
    }

    fn first_byte<B: BitCursor>(bits: &mut B) -> AACCodecResult<Self> {
        let f = &Self::F;
        let id = bits.u8_bits(f.id_syn_ele, Self::ID_BITS)?;
        let tag = match id {
            7 => {
                bits.u8_bits(f.byte_alignment, 5)?;
                None
            }
            6 => {
                bits.u8_bits(f.count, 4)?;
                bits.bit(f.element_data_prefix)?;
                None
            }
            _ => {
                let tag = bits.u8_bits(f.element_instance_tag, 4)?;
                bits.bit(match id {
                    1 => f.common_window,
                    2 => f.ind_sw_cce_flag,
                    4 => f.data_byte_align_flag,
                    _ => f.element_data_prefix,
                })?;
                Some(tag)
            }
        };
        Ok(Self {
            id_syn_ele: id,
            element_instance_tag: tag,
        })
    }
}

impl WireInspect for RawDataBlockPrefix {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> AACCodecResult<Self> {
        let f = &Self::F;
        let prefix = c.msb_fields::<1, _, _, _, _>(f.first_element, Self::first_byte)?;
        if c.remaining() != 0 {
            let field = if prefix.starts_with_end() {
                f.trailing_data
            } else {
                f.coded_data
            };
            if C::TRACING {
                c.remaining_bytes(field);
            } else {
                c.advance(field, c.remaining())?;
            }
        }
        Ok(prefix)
    }
}

impl WireDecode for RawDataBlockPrefix {
    type Error = AACCodecError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> AACCodecResult<Self> {
        Self::decode_wire(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::bytes::Bytes;
    use wire_codec::{BitHit, BitPos, SyntaxValue};

    #[test]
    fn first_element_and_remainder_cover_the_externally_delimited_block() {
        for (first, label, tag, last) in [
            (0x0a, "SCE", Some(5), "element_data_prefix"),
            (0x27, "CPE", Some(3), "common_window"),
            (0x40, "CCE", Some(0), "ind_sw_cce_flag"),
            (0x61, "LFE", Some(0), "element_data_prefix"),
            (0x89, "DSE", Some(4), "data_byte_align_flag"),
            (0xa2, "PCE", Some(1), "element_data_prefix"),
            (0xc0, "FIL", None, "element_data_prefix"),
            (0xe0, "END", None, "byte_alignment"),
        ] {
            let data = Bytes::copy_from_slice(&[first, 0x2b, 0x44]);
            let plain = RawDataBlockPrefix::decode_exact(data.clone()).unwrap();
            let report = RawDataBlockPrefix::inspect_bytes(data);
            assert_eq!(report.parsed.unwrap(), plain);
            assert_eq!(
                (plain.element_name(), plain.element_instance_tag),
                (label, tag)
            );
            let tree = report.tree;
            let id = tree.find_by_path("first_element.id_syn_ele").unwrap();
            assert_eq!(id.value, SyntaxValue::UInt(u64::from(first >> 5)));
            assert_eq!(id.span.wire_bits(), 3);
            let tail = tree.find_by_path(last).unwrap();
            assert_eq!(tail.span.end, BitPos::new(1, 0));
            assert_eq!(tree.node_at_bit(BitPos::new(0, 7)), BitHit::Node(tail.id));
            let middle = if plain.starts_with_end() {
                None
            } else {
                Some(
                    tree.find_by_path(if tag.is_some() {
                        "element_instance_tag"
                    } else {
                        "count"
                    })
                    .unwrap(),
                )
            };
            if let Some(middle) = middle {
                assert_eq!(id.span.end, middle.span.start);
                assert_eq!(middle.span.end, tail.span.start);
            } else {
                assert_eq!(id.span.end, tail.span.start);
            }
            let rest = if plain.starts_with_end() {
                "trailing_data"
            } else {
                "coded_data"
            };
            assert_eq!(tree.find_by_path(rest).unwrap().span.byte_range(), 1..3);
        }
        let empty = RawDataBlockPrefix::inspect_slice(&[]);
        assert!(RawDataBlockPrefix::decode_exact(&[][..]).is_err());
        assert!(empty.parsed.is_err() && !empty.tree.diagnostics.is_empty());
    }
}
