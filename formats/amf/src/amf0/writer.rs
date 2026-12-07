use wire_codec::{ByteWriter, WireEncode};

use crate::errors::{AmfError, AmfResult};

use super::{Value, amf0_marker};

#[inline]
fn write_short_string(writer: &mut ByteWriter<'_>, v: &str) {
    assert!(v.len() < 0xFFFF); // TODO CHECK this
    writer.write_u16_be(v.len() as u16);
    writer.write_slice(v.as_bytes());
}

#[inline]
fn write_long_string(writer: &mut ByteWriter<'_>, v: &str) {
    assert!(v.len() <= 0xFFFF_FFFF);
    writer.write_u32_be(v.len() as u32);
    writer.write_slice(v.as_bytes());
}

fn write_pairs(writer: &mut ByteWriter<'_>, entries: &[(String, Value)]) -> AmfResult<()> {
    for (key, value) in entries {
        write_short_string(writer, key);
        value.encode(writer)?;
    }
    writer.write_u16_be(0);
    writer.write_u8(amf0_marker::OBJECT_END);
    Ok(())
}

#[inline]
fn pairs_encoded_len(entries: &[(String, Value)]) -> usize {
    entries
        .iter()
        .map(|(k, v)| 2 + k.len() + v.encoded_len())
        .sum::<usize>()
        + 3
}

impl Value {
    /// Exact encoded wire byte length of this AMF0 value (zero allocations).
    pub fn encoded_len(&self) -> usize {
        match self {
            Value::Number(_) => 1 + 8,
            Value::Boolean(_) => 1 + 1,
            Value::String(s) => {
                if s.len() < 0xFFFF {
                    1 + 2 + s.len()
                } else {
                    1 + 4 + s.len()
                }
            }
            Value::Object { name, entries } => match name {
                Some(name) => 1 + 2 + name.len() + pairs_encoded_len(entries),
                None => 1 + pairs_encoded_len(entries),
            },
            Value::Null | Value::Undefined | Value::ObjectEnd => 1,
            Value::Reference { .. } => 1 + 2,
            Value::ECMAArray(arr) => 1 + 4 + pairs_encoded_len(arr),
            Value::StrictArray(arr) => 1 + 4 + arr.iter().map(Self::encoded_len).sum::<usize>(),
            Value::Date { .. } => 1 + 8 + 2,
            Value::XMLDocument(xml) => 1 + 4 + xml.len(),
            Value::AVMPlus(v) => 1 + v.encoded_len(),
        }
    }
}

impl WireEncode for Value {
    type Error = AmfError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Value::Number(n) => {
                writer.write_u8(amf0_marker::NUMBER);
                writer.write_f64_be(*n);
            }
            Value::Boolean(b) => {
                writer.write_u8(amf0_marker::BOOLEAN);
                writer.write_u8(*b as u8);
            }
            Value::String(ss) => {
                if ss.len() < 0xFFFF {
                    writer.write_u8(amf0_marker::STRING);
                    write_short_string(writer, ss);
                } else {
                    writer.write_u8(amf0_marker::LONG_STRING);
                    write_long_string(writer, ss);
                }
            }
            Value::Object { name, entries } => {
                assert!(entries.len() <= 0xFFFF_FFFF);
                match name {
                    Some(name) => {
                        writer.write_u8(amf0_marker::TYPED_OBJECT);
                        write_short_string(writer, name);
                        write_pairs(writer, entries)?;
                    }
                    None => {
                        writer.write_u8(amf0_marker::OBJECT);
                        write_pairs(writer, entries)?;
                    }
                }
            }
            Value::Null => writer.write_u8(amf0_marker::NULL),
            Value::Undefined => writer.write_u8(amf0_marker::UNDEFINED),
            Value::Reference { index } => {
                writer.write_u8(amf0_marker::REFERENCE);
                writer.write_u16_be(*index);
            }
            Value::ECMAArray(arr) => {
                assert!(arr.len() <= 0xFFFF_FFFF);
                writer.write_u8(amf0_marker::ECMA_ARRAY);
                writer.write_u32_be(arr.len() as u32);
                write_pairs(writer, arr)?;
            }
            Value::ObjectEnd => writer.write_u8(amf0_marker::OBJECT_END),
            Value::StrictArray(arr) => {
                assert!(arr.len() <= 0xFFFF_FFFF);
                writer.write_u8(amf0_marker::STRICT_ARRAY);
                writer.write_u32_be(arr.len() as u32);
                for v in arr {
                    v.encode(writer)?;
                }
            }
            Value::Date {
                time_zone,
                millis_timestamp: unix_timestamp,
            } => {
                assert!(time_zone.eq(&0x0000));
                writer.write_u8(amf0_marker::DATE);
                writer.write_f64_be(unix_timestamp.as_millis() as f64);
                writer.write_i16_be(0x0000);
            }
            Value::XMLDocument(xml) => {
                writer.write_u8(amf0_marker::XML_DOCUMENT);
                write_long_string(writer, xml);
            }
            Value::AVMPlus(value) => {
                writer.write_u8(amf0_marker::AVMPLUS_OBJECT);
                value.encode(writer)?;
            }
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

#[cfg(test)]
mod tests {
    use core::time;

    use wire_codec::WireEncode;

    use crate::{amf0::Value, amf3};

    macro_rules! encode {
        ($value:expr) => {{
            let v = $value;
            let bytes = v.encode_to_vec().unwrap();
            assert_eq!(bytes.len(), v.encoded_len());
            bytes
        }};
    }

    #[test]
    fn number() {
        assert_eq!(
            encode!(Value::Number(3.5)),
            include_bytes!("../../test_data/amf0-number.bin")
        )
    }

    #[test]
    fn boolean() {
        assert_eq!(
            encode!(Value::Boolean(true)),
            include_bytes!("../../test_data/amf0-boolean-true.bin")
        );
        assert_eq!(
            encode!(Value::Boolean(false)),
            include_bytes!("../../test_data/amf0-boolean-false.bin")
        )
    }

    #[test]
    fn string() {
        assert_eq!(
            encode!(Value::String("this is a テスト".to_string())),
            include_bytes!("../../test_data/amf0-string.bin")
        );
    }

    #[test]
    fn anonymous_object() {
        {
            let arr = vec![
                ("utf".to_string(), Value::String("UTF テスト".to_string())),
                ("zed".to_string(), Value::Number(5.0)),
                (
                    "shift".to_string(),
                    Value::String("Shift テスト".to_string()),
                ),
            ];

            assert_eq!(
                encode!(Value::Object {
                    name: None,
                    entries: arr
                }),
                include_bytes!("../../test_data/amf0-complex-encoded-string.bin")
            );
        }

        {
            let arr = vec![
                ("".to_string(), Value::String("".to_string())),
                ("foo".to_string(), Value::String("baz".to_string())),
                #[allow(clippy::approx_constant)]
                ("bar".to_string(), Value::Number(3.14)),
            ];

            assert_eq!(
                encode!(Value::Object {
                    name: None,
                    entries: arr
                }),
                include_bytes!("../../test_data/amf0-object.bin")
            );
        }

        {
            let pairs = vec![
                ("foo".to_string(), Value::String("bar".to_string())),
                ("baz".to_string(), Value::Null),
            ];

            assert_eq!(
                encode!(Value::Object {
                    name: None,
                    entries: pairs
                }),
                include_bytes!("../../test_data/amf0-untyped-object.bin")
            );
        }
    }

    #[test]
    fn null() {
        assert_eq!(
            encode!(Value::Null),
            include_bytes!("../../test_data/amf0-null.bin")
        );
    }

    #[test]
    fn undefined() {
        assert_eq!(
            encode!(Value::Undefined),
            include_bytes!("../../test_data/amf0-undefined.bin")
        );
    }

    #[test]
    fn reference() {
        let pairs = vec![
            ("foo".to_string(), Value::String("baz".to_string())),
            #[allow(clippy::approx_constant)]
            ("bar".to_string(), Value::Number(3.14)),
        ];
        let object = Value::Object {
            name: None,
            entries: pairs,
        };
        let reference_pairs = vec![
            ("0".to_string(), object.clone()),
            ("1".to_string(), Value::Reference { index: 1 }),
        ];

        assert_eq!(
            encode!(Value::Object {
                name: None,
                entries: reference_pairs
            }),
            include_bytes!("../../test_data/amf0-ref-test.bin")
        )
    }

    #[test]
    fn ecma_array() {
        let arr = vec![
            ("0".to_string(), Value::String("a".to_string())),
            ("1".to_string(), Value::String("b".to_string())),
            ("2".to_string(), Value::String("c".to_string())),
            ("3".to_string(), Value::String("d".to_string())),
        ];
        assert_eq!(
            encode!(Value::ECMAArray(arr)),
            include_bytes!("../../test_data/amf0-ecma-ordinal-array.bin")
        );
    }

    #[test]
    fn strict_array() {
        let arr = vec![
            Value::Number(1.0),
            Value::String("2".to_string()),
            Value::Number(3.0),
        ];
        assert_eq!(
            encode!(Value::StrictArray(arr)),
            include_bytes!("../../test_data/amf0-strict-array.bin")
        );
    }

    #[test]
    fn date() {
        assert_eq!(
            encode!(Value::Date {
                time_zone: 0,
                millis_timestamp: time::Duration::from_millis(1_590_796_800_000)
            }),
            include_bytes!("../../test_data/amf0-date.bin")
        );

        assert_eq!(
            encode!(Value::Date {
                time_zone: 0,
                millis_timestamp: time::Duration::from_millis(1_045_112_400_000)
            }),
            include_bytes!("../../test_data/amf0-time.bin")
        );
    }

    #[test]
    fn xml() {
        assert_eq!(
            encode!(Value::XMLDocument(
                "<parent><child prop=\"test\" /></parent>".to_string()
            )),
            include_bytes!("../../test_data/amf0-xml-doc.bin")
        );
    }

    #[test]
    fn typed_object() {
        let arr = vec![
            ("foo".to_string(), Value::String("bar".to_string())),
            ("baz".to_string(), Value::Null),
        ];

        assert_eq!(
            encode!(Value::Object {
                name: Some("org.amf.ASClass".to_string()),
                entries: arr,
            }),
            include_bytes!("../../test_data/amf0-typed-object.bin")
        );
    }

    #[test]
    fn avm_plus() {
        assert_eq!(
            encode!(Value::AVMPlus(amf3::Value::Array {
                assoc_entries: vec![],
                dense_entries: (1..4).map(amf3::Value::Integer).collect()
            })),
            include_bytes!("../../test_data/amf0-avmplus-object.bin")
        );
    }
}
