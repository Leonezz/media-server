use core::time;

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, FieldSpec, StructSchema, WireDecode, WireDecodeWith, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::errors::{AmfError, AmfResult};

use super::{Value, amf0_marker, amf3};

#[derive(WireSchema)]
#[wire(name = "amf0_value")]
#[wire_transient(marker, hex)]
#[wire_transient(number)]
#[wire_transient(boolean)]
#[wire_transient(length)]
#[wire_transient(string)]
#[wire_transient(key_length)]
#[wire_transient(key)]
#[wire_transient(reference_index)]
#[wire_transient(ecma_count)]
#[wire_transient(array_count)]
#[wire_transient(date_timestamp)]
#[wire_transient(time_zone)]
#[wire_transient(class_name)]
#[wire_scope(entry)]
#[wire_scope(avmplus)]
struct Amf0ValueSchema;

/// Object reference table maintained across nested/sequential AMF0 values.
#[derive(Debug, Default)]
pub struct Amf0DecodeContext {
    objects: Vec<Value>,
}

fn read_utf8<C: ByteCursor>(cursor: &mut C, field: FieldSpec, len: usize) -> AmfResult<String> {
    let buffer = cursor.bytes(field, len)?;
    Ok(String::from_utf8(buffer.to_vec())?)
}

fn read_key_value_pairs<C: ByteCursor>(
    cursor: &mut C,
    ctx: &mut Amf0DecodeContext,
) -> AmfResult<Vec<(String, Value)>> {
    let f = &Amf0ValueSchema::F;
    let mut result: Vec<(String, Value)> = Vec::new();
    let mut idx = 0u32;
    loop {
        let len: u16 = cursor.u16_be(f.key_length)?;
        let key = read_utf8(cursor, f.key, len as usize)?;
        let value =
            cursor.scope_indexed(f.entry, idx, |c| Value::decode_wire_with(c, &mut *ctx))?;
        if matches!(value, Value::ObjectEnd) {
            break;
        }
        result.push((key, value));
        idx += 1;
    }
    Ok(result)
}

fn read_and_record_referenceable<C: ByteCursor, F>(
    cursor: &mut C,
    ctx: &mut Amf0DecodeContext,
    f: F,
) -> AmfResult<Value>
where
    F: FnOnce(&mut C, &mut Amf0DecodeContext) -> AmfResult<Value>,
{
    let len = ctx.objects.len();
    ctx.objects.push(Value::Null);
    let result = f(cursor, ctx)?;
    ctx.objects[len] = result.clone();
    Ok(result)
}

impl WireInspectWith<&mut Amf0DecodeContext> for Value {
    type Error = AmfError;
    const SCHEMA: &'static StructSchema = &Amf0ValueSchema::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        ctx: &mut Amf0DecodeContext,
    ) -> Result<Self, Self::Error> {
        let f = &Amf0ValueSchema::F;
        let marker = cursor.u8(f.marker)?;
        match marker {
            amf0_marker::NUMBER => Ok(Value::Number(f64::from_be_bytes(
                cursor.array::<8>(f.number)?,
            ))),
            amf0_marker::BOOLEAN => Ok(Value::Boolean(cursor.u8(f.boolean)? != 0)),
            amf0_marker::STRING => {
                let len = cursor.u16_be(f.length)? as usize;
                read_utf8(cursor, f.string, len).map(Value::String)
            }
            amf0_marker::OBJECT => read_and_record_referenceable(cursor, ctx, |r, c| {
                let entries = read_key_value_pairs(r, c)?;
                Ok(Value::Object {
                    name: None,
                    entries,
                })
            }),
            amf0_marker::MOVIECLIP => Err(AmfError::Unsupported { marker }),
            amf0_marker::NULL => Ok(Value::Null),
            amf0_marker::UNDEFINED => Ok(Value::Undefined),
            amf0_marker::REFERENCE => {
                let index = cursor.u16_be(f.reference_index)? as usize;
                ctx.objects
                    .get(index)
                    .ok_or(AmfError::OutOfRangeReference { index })
                    .and_then(|v| match *v {
                        Value::Null => Err(AmfError::CircularReference { index }),
                        _ => Ok(v.clone()),
                    })
            }
            amf0_marker::ECMA_ARRAY => read_and_record_referenceable(cursor, ctx, |r, c| {
                let _len = r.u32_be(f.ecma_count)? as usize;
                let pairs = read_key_value_pairs(r, c)?;
                Ok(Value::ECMAArray(pairs))
            }),
            amf0_marker::OBJECT_END => Ok(Value::ObjectEnd),
            amf0_marker::STRICT_ARRAY => read_and_record_referenceable(cursor, ctx, |r, c| {
                let len = r.u32_be(f.array_count)? as usize;
                let values = (0..len)
                    .map(|idx| {
                        r.scope_indexed(f.entry, idx as u32, |c2| {
                            Value::decode_wire_with(c2, &mut *c)
                        })
                    })
                    .collect::<AmfResult<_>>()?;
                Ok(Value::StrictArray(values))
            }),
            amf0_marker::DATE => {
                let timestamp = f64::from_be_bytes(cursor.array::<8>(f.date_timestamp)?);
                if !(timestamp.is_finite() && timestamp.is_sign_positive()) {
                    return Err(AmfError::InvalidDate {
                        milliseconds: timestamp,
                    });
                }
                let time_zone = cursor.i16_be(f.time_zone)?;
                if time_zone != 0x0000 {
                    return Err(AmfError::UnexpectedTimeZone { offset: time_zone });
                }
                Ok(Value::Date {
                    time_zone,
                    millis_timestamp: time::Duration::from_millis(timestamp as u64),
                })
            }
            amf0_marker::LONG_STRING => {
                let len = cursor.u32_be(f.length)? as usize;
                read_utf8(cursor, f.string, len).map(Value::String)
            }
            amf0_marker::UNSUPPORTED | amf0_marker::RECORDSET => {
                Err(AmfError::Unsupported { marker })
            }
            amf0_marker::XML_DOCUMENT => {
                let len = cursor.u32_be(f.length)? as usize;
                read_utf8(cursor, f.string, len).map(Value::XMLDocument)
            }
            amf0_marker::TYPED_OBJECT => read_and_record_referenceable(cursor, ctx, |r, c| {
                let name_len = r.u16_be(f.length)? as usize;
                let name = read_utf8(r, f.class_name, name_len)?;
                let entries = read_key_value_pairs(r, c)?;
                Ok(Value::Object {
                    name: Some(name),
                    entries,
                })
            }),
            amf0_marker::AVMPLUS_OBJECT => Ok(Value::AVMPlus(
                cursor.scope(f.avmplus, amf3::Value::decode_wire)?,
            )),
            _ => Err(AmfError::Unknown { marker }),
        }
    }
}

impl WireDecodeWith<&mut Amf0DecodeContext> for Value {
    type Error = AmfError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: &mut Amf0DecodeContext,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspect for Value {
    type Error = AmfError;
    const SCHEMA: &'static StructSchema = &Amf0ValueSchema::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let mut ctx = Amf0DecodeContext::default();
        Self::decode_wire_with(cursor, &mut ctx)
    }
}

impl WireDecode for Value {
    type Error = AmfError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

#[cfg(test)]
mod tests {
    use core::time;

    use wire_codec::{WireCodecError, WireDecode};

    use crate::{
        amf0::{Value, amf0_marker},
        amf3,
        errors::AmfError,
    };

    macro_rules! decode {
        ($file:expr) => {{
            let data = include_bytes!($file);
            Value::decode_from_slice(&data[..])
        }};
    }

    macro_rules! assert_eof {
        ($file:expr) => {
            let err = decode!($file).unwrap_err();
            assert!(
                matches!(err, AmfError::Wire(WireCodecError::UnexpectedEof { .. })),
                "expected UnexpectedEof, got {err:?}"
            );
        };
    }
    #[test]
    fn number() {
        assert_eq!(
            decode!("../../test_data/amf0-number.bin").unwrap(),
            Value::Number(3.5)
        );
        assert_ne!(
            decode!("../../test_data/amf0-number.bin").unwrap(),
            Value::Number(1.)
        );
        assert_ne!(
            decode!("../../test_data/amf0-number.bin").unwrap(),
            Value::Null
        );
        assert_eq!(
            decode!("../../test_data/amf0-number-negative-infinity.bin").unwrap(),
            Value::Number(f64::NEG_INFINITY)
        );
        assert_eq!(
            decode!("../../test_data/amf0-number-positive-infinity.bin").unwrap(),
            Value::Number(f64::INFINITY)
        );

        assert_eof!("../../test_data/amf0-number-partial.bin");

        let is_nan = |v| match v {
            Value::Number(inner) => f64::is_nan(inner),
            _ => false,
        };
        assert!(is_nan(
            decode!("../../test_data/amf0-number-quiet-nan.bin").unwrap()
        ));
        assert!(is_nan(
            decode!("../../test_data/amf0-number-signaling-nan.bin").unwrap()
        ));
    }

    #[test]
    fn boolean() {
        assert_eq!(
            decode!("../../test_data/amf0-boolean-true.bin").unwrap(),
            Value::Boolean(true)
        );
        assert_eq!(
            decode!("../../test_data/amf0-boolean-false.bin").unwrap(),
            Value::Boolean(false)
        );

        assert_eof!("../../test_data/amf0-boolean-partial.bin");
    }

    #[test]
    fn string() {
        assert_eq!(
            decode!("../../test_data/amf0-string.bin").unwrap(),
            Value::String("this is a テスト".to_string())
        );
        assert_ne!(
            decode!("../../test_data/amf0-string.bin").unwrap(),
            Value::String("random utf8 字".to_string())
        );
        assert_eof!("../../test_data/amf0-strict-array-partial.bin");
    }

    #[test]
    fn long_string() {
        assert_eq!(
            decode!("../../test_data/amf0-long-string.bin").unwrap(),
            Value::String("a".repeat(0x10013))
        );

        assert_eof!("../../test_data/amf0-long-string-partial.bin");
    }

    #[test]
    fn xml() {
        assert_eq!(
            decode!("../../test_data/amf0-xml-doc.bin").unwrap(),
            Value::XMLDocument("<parent><child prop=\"test\" /></parent>".to_string())
        );

        assert_eof!("../../test_data/amf0-xml-document-partial.bin");
    }

    #[test]
    fn object() {
        {
            let pairs = vec![
                ("".to_string(), Value::String("".to_string())),
                ("foo".to_string(), Value::String("baz".to_string())),
                #[allow(clippy::approx_constant)]
                ("bar".to_string(), Value::Number(3.14)),
            ];
            let err = decode!("../../test_data/amf0-object.bin");
            println!("{:?}", err);
            assert_eq!(
                decode!("../../test_data/amf0-object.bin").unwrap(),
                Value::Object {
                    name: None,
                    entries: pairs
                }
            )
        }

        assert_eof!("../../test_data/amf0-object-partial.bin");
    }

    #[test]
    fn movieclip() {
        let err = decode!("../../test_data/amf0-movieclip.bin").unwrap_err();
        match err {
            AmfError::Unsupported { marker } => assert_eq!(marker, amf0_marker::MOVIECLIP),
            _ => panic!("unexpected error: {:?}", err),
        }
    }

    #[test]
    fn null() {
        assert_eq!(
            decode!("../../test_data/amf0-null.bin").unwrap(),
            Value::Null
        )
    }

    #[test]
    fn undefined() {
        assert_eq!(
            decode!("../../test_data/amf0-undefined.bin").unwrap(),
            Value::Undefined
        )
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
        let reference_pairs = vec![("0".to_string(), object.clone()), ("1".to_string(), object)];

        assert_eq!(
            decode!("../../test_data/amf0-ref-test.bin").unwrap(),
            Value::Object {
                name: None,
                entries: reference_pairs
            }
        );

        assert_eof!("../../test_data/amf0-object-partial.bin");
    }

    #[test]
    fn ecma_array() {
        {
            let arr = vec![
                ("0".to_string(), Value::String("a".to_string())),
                ("1".to_string(), Value::String("b".to_string())),
                ("2".to_string(), Value::String("c".to_string())),
                ("3".to_string(), Value::String("d".to_string())),
            ];
            assert_eq!(
                decode!("../../test_data/amf0-ecma-ordinal-array.bin").unwrap(),
                Value::ECMAArray(arr)
            );
        }

        {
            let arr = vec![
                ("c".to_string(), Value::String("d".to_string())),
                ("a".to_string(), Value::String("b".to_string())),
            ];
            assert_eq!(
                decode!("../../test_data/amf0-hash.bin").unwrap(),
                Value::ECMAArray(arr)
            );
        }

        assert_eof!("../../test_data/amf0-ecma-array-partial.bin");
    }

    #[test]
    fn strict_array() {
        let arr = vec![
            Value::Number(1.0),
            Value::String("2".to_string()),
            Value::Number(3.0),
        ];
        assert_eq!(
            decode!("../../test_data/amf0-strict-array.bin").unwrap(),
            Value::StrictArray(arr)
        );

        assert_eof!("../../test_data/amf0-strict-array-partial.bin");
    }

    #[test]
    fn date() {
        assert_eq!(
            decode!("../../test_data/amf0-date.bin").unwrap(),
            Value::Date {
                time_zone: 0,
                millis_timestamp: time::Duration::from_millis(1_590_796_800_000)
            }
        );
        assert_eq!(
            decode!("../../test_data/amf0-time.bin").unwrap(),
            Value::Date {
                time_zone: 0,
                millis_timestamp: time::Duration::from_millis(1_045_112_400_000)
            }
        );
        assert!(matches!(
            decode!("../../test_data/amf0-date-minus.bin"),
            Err(AmfError::InvalidDate { milliseconds: -1.0 })
        ));
        assert!(matches!(
            decode!("../../test_data/amf0-date-invalid.bin"),
            Err(AmfError::InvalidDate {
                milliseconds: f64::INFINITY
            })
        ));

        assert_eof!("../../test_data/amf0-date-partial.bin");
    }

    #[test]
    fn typed_object() {
        let pairs = vec![
            ("foo".to_string(), Value::String("bar".to_string())),
            ("baz".to_string(), Value::Null),
        ];
        assert_eq!(
            decode!("../../test_data/amf0-typed-object.bin").unwrap(),
            Value::Object {
                name: Some("org.amf.ASClass".to_string()),
                entries: pairs
            }
        );

        assert_eof!("../../test_data/amf0-typed-object-partial.bin");
    }

    #[test]
    fn unsupported() {
        assert!(matches!(
            decode!("../../test_data/amf0-movieclip.bin"),
            Err(AmfError::Unsupported {
                marker: amf0_marker::MOVIECLIP
            })
        ));
        assert!(matches!(
            decode!("../../test_data/amf0-recordset.bin"),
            Err(AmfError::Unsupported {
                marker: amf0_marker::RECORDSET
            })
        ));
        assert!(matches!(
            decode!("../../test_data/amf0-unsupported.bin"),
            Err(AmfError::Unsupported {
                marker: amf0_marker::UNSUPPORTED
            })
        ));
    }

    #[test]
    fn unknown() {
        assert_eof!("../../test_data/amf0-empty.bin");
        assert!(matches!(
            decode!("../../test_data/amf0-unknown-marker.bin"),
            Err(AmfError::Unknown { marker: _ })
        ));
    }

    #[test]
    fn avm_plus() {
        assert_eq!(
            decode!("../../test_data/amf0-avmplus-object.bin").unwrap(),
            Value::AVMPlus(amf3::Value::Array {
                assoc_entries: vec![],
                dense_entries: (1..4).map(amf3::Value::Integer).collect()
            })
        );
    }
}
