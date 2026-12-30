use core::time;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, FieldSpec, InspectValues, StructSchema, SyntaxValue, WireDecode,
    WireDecodeWith, WireInspect, WireInspectWith,
};

use crate::errors::{AmfError, AmfResult};

use super::{Value, amf0_marker, amf3};

/// Object reference table maintained across nested/sequential AMF0 values.
#[derive(Debug, Default)]
pub struct Amf0DecodeContext {
    objects: Vec<Value>,
    // AMF 3 §4.1 keeps these tables across AVM+ markers in the same message.
    avmplus: amf3::Amf3DecodeContext,
    pub(crate) budget: crate::ExpansionBudget,
    depth: usize,
    inspected_values: usize,
}

fn read_utf8<C: ByteCursor>(cursor: &mut C, field: FieldSpec, len: usize) -> AmfResult<String> {
    let buffer = cursor.bytes(field, len)?;
    let text = std::str::from_utf8(&buffer)?.to_owned();
    cursor.annotate_field(field, || (SyntaxValue::Text(text.clone().into()), None));
    Ok(text)
}

fn read_number<C: ByteCursor>(cursor: &mut C, field: FieldSpec) -> AmfResult<f64> {
    let value = f64::from_bits(cursor.u64_be(field)?);
    cursor.annotate_field(field, || (SyntaxValue::Float(value), None));
    Ok(value)
}

fn marker_label(marker: u8) -> &'static str {
    amf0_marker::Marker::TABLE
        .lookup(u64::from(marker))
        .map_or("Unknown", |entry| entry.label)
}

fn read_key_value_pairs<C: ByteCursor>(
    cursor: &mut C,
    ctx: &mut Amf0DecodeContext,
) -> AmfResult<Vec<(String, Value)>> {
    let f = &Value::F;
    let mut result: Vec<(String, Value)> = Vec::new();
    loop {
        // An empty name is legal. Only the complete 00 00 09 sequence is a
        // terminator, not a property with a phantom array index.
        let mut prefix = [0; 3];
        if C::TRACING
            && cursor.peek_up_to(&mut prefix) == 3
            && prefix == [0, 0, amf0_marker::OBJECT_END]
        {
            cursor.u24_be(f.object_end)?;
            break;
        }
        let (key, value) = cursor.scope_indexed(f.property, result.len() as u32, |c| {
            let len = c.u16_be(f.key_length)?;
            let key = read_utf8(c, f.key, len as usize)?;
            c.label_scope(|| key.clone().into());
            let value = Value::decode_wire_with(c, ctx)?;
            Ok::<_, AmfError>((key, value))
        })?;
        if matches!(value, Value::ObjectEnd) {
            break;
        }
        result.push((key, value));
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
    if ctx.depth >= crate::MAX_NESTING {
        return Err(AmfError::NestingTooDeep);
    }
    let len = ctx.objects.len();
    ctx.objects.push(Value::Null);
    ctx.depth += 1;
    let result = f(cursor, ctx);
    ctx.depth -= 1;
    let result = result?;
    ctx.objects[len] = ctx.budget.copy(&result, ctx.depth)?;
    Ok(result)
}

impl WireInspectWith<&mut Amf0DecodeContext> for Value {
    type Error = AmfError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        ctx: &mut Amf0DecodeContext,
    ) -> Result<Self, Self::Error> {
        // A single FLV tag can hold millions of one-byte nulls. Keep the
        // inspection arena bounded independently of normal media decoding.
        if C::TRACING {
            ctx.inspected_values += 1;
            if ctx.inspected_values > 65_536 {
                return Err(AmfError::InspectionLimit);
            }
        }
        let f = &Self::F;
        ctx.budget.charge(1, 0)?;
        let marker = cursor.u8(f.marker)?;
        cursor.annotate_field(f.marker, || {
            (
                SyntaxValue::UInt(marker.into()),
                Some(marker_label(marker).into()),
            )
        });
        match marker {
            amf0_marker::NUMBER => read_number(cursor, f.number).map(Value::Number),
            amf0_marker::BOOLEAN => {
                let boolean = cursor.u8(f.boolean)? != 0;
                cursor.annotate_field(f.boolean, || (SyntaxValue::Bool(boolean), None));
                Ok(Value::Boolean(boolean))
            }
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
                        _ => ctx.budget.copy(v, ctx.depth),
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
                let timestamp = read_number(cursor, f.date_timestamp)?;
                if !(timestamp.is_finite() && timestamp.is_sign_positive()) {
                    return Err(AmfError::InvalidDate {
                        milliseconds: timestamp,
                    });
                }
                // AMF 0 §2.13 reserves the offset. The preceding number is already UTC.
                cursor.i16_be(f.time_zone)?;
                Ok(Value::Date {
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
            amf0_marker::AVMPLUS_OBJECT => {
                std::mem::swap(&mut ctx.avmplus.budget, &mut ctx.budget);
                let value = cursor.scope(f.avmplus, |c| {
                    amf3::Value::decode_wire_with(c, &mut ctx.avmplus)
                });
                std::mem::swap(&mut ctx.avmplus.budget, &mut ctx.budget);
                value.map(Value::AVMPlus)
            }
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
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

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

    use wire_codec::{SyntaxValue, WireCodecError, WireDecode, WireInspect};

    use crate::{
        amf0::{Value, amf0_marker},
        amf3,
        errors::AmfError,
    };

    macro_rules! decode {
        ($file:expr) => {{
            let data = include_bytes!($file);
            Value::decode_exact(&data[..])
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
    fn property_keys_are_utf8_and_indices_disambiguate_repeated_and_empty_names() {
        let bytes = b"\x03\0\0\x05\0\x02\xc3\xa9\x01\x01\0\x02\xc3\xa9\x01\0\0\0\x09";
        let report = Value::inspect_slice(bytes);
        assert_eq!(
            report.parsed.unwrap(),
            Value::decode_exact(bytes.as_slice()).unwrap()
        );
        let tree = report.tree;
        assert_eq!(
            tree.find_by_path("property[0].key").unwrap().value,
            SyntaxValue::Text("".into())
        );
        assert_eq!(
            tree.find_by_path("property[1]").unwrap().meaning.as_deref(),
            Some("é")
        );
        assert_eq!(
            tree.find_by_path("property[2].boolean").unwrap().value,
            SyntaxValue::Bool(false)
        );
        assert_eq!(
            tree.find_by_path("object_end").unwrap().span.byte_range(),
            16..19
        );
    }

    #[test]
    fn excessive_nesting_stops_before_stack_exhaustion() {
        let mut objects = [amf0_marker::OBJECT, 0, 0].repeat(1000);
        objects.push(amf0_marker::NULL);
        let mut avmplus = vec![amf0_marker::AVMPLUS_OBJECT];
        // AMF3 dense array of length one with no associative properties.
        avmplus.extend([0x09, 0x03, 0x01].repeat(1000));
        for bytes in [objects, avmplus] {
            assert!(matches!(
                Value::decode_exact(&bytes[..]),
                Err(AmfError::NestingTooDeep)
            ));
            assert!(matches!(
                Value::inspect_slice(&bytes).parsed,
                Err(AmfError::NestingTooDeep)
            ));
        }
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
    fn date_offset_is_observable_but_does_not_shift_the_utc_instant() {
        use wire_codec::{SyntaxValue, WireEncode, WireInspect};
        let raw = [0x0b, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xc4];
        let report = Value::inspect_slice(&raw);
        let date = report.parsed.unwrap();
        let offset = report.tree.find_by_path("time_zone").unwrap();
        assert_eq!(offset.value, SyntaxValue::Int(-60));
        assert_eq!(offset.span.byte_range(), 9..11);
        let encoded = date.encode_to_vec().unwrap();
        assert_eq!(&encoded[..9], &raw[..9]);
        assert_eq!(&encoded[9..], &[0, 0]);
    }

    #[test]
    fn date() {
        assert_eq!(
            decode!("../../test_data/amf0-date.bin").unwrap(),
            Value::Date {
                millis_timestamp: time::Duration::from_millis(1_590_796_800_000)
            }
        );
        assert_eq!(
            decode!("../../test_data/amf0-time.bin").unwrap(),
            Value::Date {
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

    #[test]
    fn avmplus_string_and_object_references_are_scoped_to_one_message() {
        // An AMF 0 array with two AVM+ strings and two AVM+ XML values. Each
        // reference uses index zero in its own AMF 3 table.
        let raw = b"\x0a\0\0\0\x04\x11\x06\x09live\x11\x06\0\x11\x0b\x09live\x11\x0b\0";
        let report = Value::inspect_slice(raw);
        assert!(report.tree.diagnostics.is_empty());
        for parsed in [report.parsed, Value::decode_exact(raw.as_slice())] {
            let Value::StrictArray(values) = parsed.unwrap() else {
                panic!("expected a strict array");
            };
            assert_eq!(
                values[0],
                Value::AVMPlus(amf3::Value::String("live".into()))
            );
            assert_eq!(values[1], values[0]);
            assert_eq!(values[2], Value::AVMPlus(amf3::Value::XML("live".into())));
            assert_eq!(values[3], values[2]);
        }
        for (index, offset) in [(1, 12), (3, 22)] {
            let path = format!("entry[{index}].avmplus");
            let reference = report.tree.find_by_path(&format!("{path}.u29")).unwrap();
            assert_eq!(reference.span.byte_range(), offset + 2..offset + 3);
            assert_eq!(reference.value, SyntaxValue::UInt(0));
            assert!(
                report
                    .tree
                    .find_by_path(&format!("{path}.string"))
                    .is_none()
            );
            let separate = &raw[offset..offset + 3];
            for result in [
                Value::decode_exact(separate),
                Value::inspect_slice(separate).parsed,
            ] {
                assert!(matches!(
                    result,
                    Err(AmfError::OutOfRangeReference { index: 0 })
                ));
            }
        }
    }
}

#[test]
fn references_charge_descendants_before_copying() {
    let mut ctx = Amf0DecodeContext::default();
    ctx.objects.push(Value::StrictArray(vec![Value::Null]));
    ctx.budget.charge(262_142, 0).unwrap();
    let mut reader = ByteReader::new(&[amf0_marker::REFERENCE, 0, 0][..]);
    assert!(matches!(
        Value::decode_with(&mut reader, &mut ctx),
        Err(AmfError::ExpansionLimit)
    ));
}
