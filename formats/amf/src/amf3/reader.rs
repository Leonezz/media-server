use core::time;

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, FieldSpec, StructSchema, WireDecode, WireDecodeWith, WireInspect,
    WireInspectWith,
};

use crate::errors::{AmfError, AmfResult};

use super::{Amf3Trait, Value, amf3_marker};

enum SizeOrIndex {
    Size(usize),
    Index(usize),
}

/// String, object, and trait reference tables maintained across nested/sequential AMF3 values.
#[derive(Debug, Default)]
pub struct Amf3DecodeContext {
    traits: Vec<Amf3Trait>,
    strings: Vec<String>,
    objects: Vec<Value>,
    pub(crate) budget: crate::ExpansionBudget,
    depth: usize,
}

fn read_u29<C: ByteCursor>(cursor: &mut C, field: FieldSpec) -> AmfResult<u32> {
    let mut result: u32 = 0;
    for _ in 0..3 {
        let byte = cursor.u8(field)?;
        result = (result << 7) | ((byte as u32) & 0b0111_1111);
        if (byte & 0b1000_0000) == 0 {
            return Ok(result);
        }
    }
    let byte = cursor.u8(field)?;
    Ok((result << 8) | (byte as u32))
}

fn read_size_or_index<C: ByteCursor>(cursor: &mut C) -> AmfResult<SizeOrIndex> {
    let u29 = read_u29(cursor, Value::F.u29)? as usize;
    if (u29 & 0b01) == 0 {
        Ok(SizeOrIndex::Index(u29 >> 1))
    } else {
        Ok(SizeOrIndex::Size(u29 >> 1))
    }
}

fn read_utf8<C: ByteCursor>(cursor: &mut C, len: usize) -> AmfResult<String> {
    let buf = cursor.bytes(Value::F.string, len)?;
    Ok(std::str::from_utf8(&buf)?.to_owned())
}

fn read_and_record_utf8<C: ByteCursor>(
    cursor: &mut C,
    ctx: &mut Amf3DecodeContext,
) -> AmfResult<String> {
    match read_size_or_index(cursor)? {
        SizeOrIndex::Index(index) => {
            let result = ctx
                .strings
                .get(index)
                .ok_or(AmfError::OutOfRangeReference { index })?;
            ctx.budget.charge(0, result.len())?;
            Ok(result.clone())
        }
        SizeOrIndex::Size(size) => {
            let str = read_utf8(cursor, size)?;
            if !str.is_empty() {
                ctx.budget.charge(1, str.len())?;
                ctx.strings.push(str.clone());
            }
            Ok(str)
        }
    }
}

fn read_and_record_object<C: ByteCursor, F>(
    cursor: &mut C,
    ctx: &mut Amf3DecodeContext,
    f: F,
) -> AmfResult<Value>
where
    F: FnOnce(&mut C, &mut Amf3DecodeContext, usize) -> AmfResult<Value>,
{
    match read_size_or_index(cursor)? {
        SizeOrIndex::Index(index) => ctx
            .objects
            .get(index)
            .ok_or(AmfError::OutOfRangeReference { index })
            .and_then(|v| {
                if *v == Value::Null {
                    Err(AmfError::CircularReference { index })
                } else {
                    ctx.budget.copy(v, ctx.depth)
                }
            }),
        SizeOrIndex::Size(size) => {
            if ctx.depth >= crate::MAX_NESTING {
                return Err(AmfError::NestingTooDeep);
            }
            let index = ctx.objects.len();
            ctx.objects.push(Value::Null);
            ctx.depth += 1;
            let result = f(cursor, ctx, size);
            ctx.depth -= 1;
            let result = result?;
            ctx.objects[index] = ctx.budget.copy(&result, ctx.depth)?;
            Ok(result)
        }
    }
}

fn read_trait<C: ByteCursor>(
    cursor: &mut C,
    ctx: &mut Amf3DecodeContext,
    size: usize,
) -> AmfResult<Amf3Trait> {
    if (size & 0b1) == 0 {
        let index = size >> 1;
        let result = ctx
            .traits
            .get(index)
            .ok_or(AmfError::OutOfRangeReference { index })?;
        ctx.budget.charge(
            result.fields.len(),
            result.fields.iter().map(String::len).sum::<usize>()
                + result.class_name.as_ref().map_or(0, String::len),
        )?;
        return Ok(result.clone());
    }

    if (size & 0b10) != 0 {
        let class_name = read_and_record_utf8(cursor, ctx)?;
        return Err(AmfError::UnsupportedExternalizable {
            name_bytes: class_name.len(),
        });
    }

    let is_dynamic = (size & 0b100) != 0;
    let field_num = size >> 3;
    let class_name = read_and_record_utf8(cursor, ctx)?;
    let fields = (0..field_num)
        .map(|_| read_and_record_utf8(cursor, ctx))
        .collect::<AmfResult<_>>()?;
    Ok(Amf3Trait {
        class_name: if class_name.is_empty() {
            None
        } else {
            Some(class_name)
        },
        is_dynamic,
        fields,
    })
}

fn read_and_record_trait<C: ByteCursor>(
    cursor: &mut C,
    ctx: &mut Amf3DecodeContext,
    size: usize,
) -> AmfResult<Amf3Trait> {
    let result = read_trait(cursor, ctx, size)?;
    if size & 1 != 0 {
        ctx.traits.push(result.clone());
    }
    Ok(result)
}

fn read_pairs<C: ByteCursor>(
    cursor: &mut C,
    ctx: &mut Amf3DecodeContext,
) -> AmfResult<Vec<(String, Value)>> {
    let f = &Value::F;
    let mut result = Vec::new();
    let mut idx = 0u32;
    loop {
        let key = read_and_record_utf8(cursor, ctx)?;
        if key.is_empty() {
            return Ok(result);
        }
        let value =
            cursor.scope_indexed(f.entry, idx, |c| Value::decode_wire_with(c, &mut *ctx))?;
        result.push((key, value));
        idx += 1;
    }
}

impl WireInspectWith<&mut Amf3DecodeContext> for Value {
    type Error = AmfError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        ctx: &mut Amf3DecodeContext,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        ctx.budget.charge(1, 0)?;
        let marker = cursor.u8(f.marker)?;
        match marker {
            amf3_marker::UNDEFINED => Ok(Value::Undefined),
            amf3_marker::NULL => Ok(Value::Null),
            amf3_marker::FALSE => Ok(Value::Boolean(false)),
            amf3_marker::TRUE => Ok(Value::Boolean(true)),
            amf3_marker::INTEGER => {
                let raw = read_u29(cursor, f.u29)? as i32;
                let signed = if raw >= (1 << 28) {
                    raw - (1 << 29)
                } else {
                    raw
                };
                Ok(Value::Integer(signed))
            }
            amf3_marker::DOUBLE => Ok(Value::Double(f64::from_be_bytes(
                cursor.array::<8>(f.double)?,
            ))),
            amf3_marker::STRING => read_and_record_utf8(cursor, ctx).map(Value::String),
            amf3_marker::XML_DOCUMENT => read_and_record_object(cursor, ctx, |r, _, size| {
                read_utf8(r, size).map(Value::XMLDocument)
            }),
            amf3_marker::DATE => read_and_record_object(cursor, ctx, |r, _, _| {
                let millis_timestamp = f64::from_be_bytes(r.array::<8>(f.date_timestamp)?);
                if !(millis_timestamp.is_finite() && millis_timestamp.is_sign_positive()) {
                    Err(AmfError::InvalidDate {
                        milliseconds: millis_timestamp,
                    })
                } else {
                    Ok(Value::Date {
                        millis_timestamp: time::Duration::from_millis(millis_timestamp as u64),
                    })
                }
            }),
            amf3_marker::ARRAY => read_and_record_object(cursor, ctx, |r, c, size| {
                let assoc_entries = read_pairs(r, c)?;
                let dense_entries = (0..size)
                    .map(|idx| {
                        r.scope_indexed(f.entry, idx as u32, |c2| {
                            Value::decode_wire_with(c2, &mut *c)
                        })
                    })
                    .collect::<AmfResult<_>>()?;
                Ok(Value::Array {
                    assoc_entries,
                    dense_entries,
                })
            }),
            amf3_marker::OBJECT => read_and_record_object(cursor, ctx, |r, c, size| {
                let amf3_trait = read_and_record_trait(r, c, size)?;
                let mut entries = amf3_trait
                    .fields
                    .iter()
                    .enumerate()
                    .map(|(idx, key)| {
                        let value = r.scope_indexed(f.entry, idx as u32, |c2| {
                            Value::decode_wire_with(c2, &mut *c)
                        })?;
                        Ok((key.clone(), value))
                    })
                    .collect::<AmfResult<Vec<_>>>()?;
                if amf3_trait.is_dynamic {
                    entries.extend(read_pairs(r, c)?);
                }
                Ok(Value::Object {
                    name: amf3_trait.class_name,
                    sealed_fields_count: amf3_trait.fields.len(),
                    entries,
                })
            }),
            amf3_marker::XML => {
                read_and_record_object(cursor, ctx, |r, _, len| read_utf8(r, len).map(Value::XML))
            }
            amf3_marker::BYTE_ARRAY => read_and_record_object(cursor, ctx, |r, _, len| {
                Ok(Value::ByteArray(r.bytes(f.byte_array, len)?.to_vec()))
            }),
            amf3_marker::VECTOR_INT => read_and_record_object(cursor, ctx, |r, _, count| {
                let is_fixed = r.u8(f.is_fixed)? != 0;
                let entries = (0..count)
                    .map(|_| Ok(i32::from_be_bytes(r.array::<4>(f.entry_val)?)))
                    .collect::<AmfResult<_>>()?;
                Ok(Value::I32Vector { is_fixed, entries })
            }),
            amf3_marker::VECTOR_UINT => read_and_record_object(cursor, ctx, |r, _, count| {
                let is_fixed = r.u8(f.is_fixed)? != 0;
                let entries = (0..count)
                    .map(|_| r.u32_be(f.entry_val))
                    .collect::<Result<_, _>>()?;
                Ok(Value::U32Vector { is_fixed, entries })
            }),
            amf3_marker::VECTOR_DOUBLE => read_and_record_object(cursor, ctx, |r, _, count| {
                let is_fixed = r.u8(f.is_fixed)? != 0;
                let entries = (0..count)
                    .map(|_| Ok(f64::from_be_bytes(r.array::<8>(f.entry_val)?)))
                    .collect::<AmfResult<_>>()?;
                Ok(Value::DoubleVector { is_fixed, entries })
            }),
            amf3_marker::VECTOR_OBJECT => read_and_record_object(cursor, ctx, |r, c, count| {
                let is_fixed = r.u8(f.is_fixed)? != 0;
                let class_name = read_and_record_utf8(r, c)?;
                let entries = (0..count)
                    .map(|idx| {
                        r.scope_indexed(f.entry, idx as u32, |c2| {
                            Value::decode_wire_with(c2, &mut *c)
                        })
                    })
                    .collect::<AmfResult<_>>()?;
                Ok(Value::ObjectVector {
                    is_fixed,
                    entries,
                    class_name: if class_name.is_empty() {
                        None
                    } else {
                        Some(class_name)
                    },
                })
            }),
            amf3_marker::DICTIONARY => read_and_record_object(cursor, ctx, |r, c, count| {
                let is_weak = r.u8(f.is_weak)? == 1;
                let entries = (0..count)
                    .map(|idx| {
                        let key = r.scope_indexed(f.entry, (idx * 2) as u32, |c2| {
                            Value::decode_wire_with(c2, &mut *c)
                        })?;
                        let value = r.scope_indexed(f.entry, (idx * 2 + 1) as u32, |c2| {
                            Value::decode_wire_with(c2, &mut *c)
                        })?;
                        Ok((key, value))
                    })
                    .collect::<AmfResult<_>>()?;
                Ok(Value::Dictionary { is_weak, entries })
            }),
            _ => Err(AmfError::Unknown { marker }),
        }
    }
}

impl WireDecodeWith<&mut Amf3DecodeContext> for Value {
    type Error = AmfError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: &mut Amf3DecodeContext,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, ctx)
    }
}

impl WireInspect for Value {
    type Error = AmfError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(cursor: &mut C) -> Result<Self, Self::Error> {
        let mut ctx = Amf3DecodeContext::default();
        Self::decode_wire_with(cursor, &mut ctx)
    }
}

impl WireDecode for Value {
    type Error = AmfError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

#[test]
fn references_charge_descendants_before_copying() {
    let mut ctx = Amf3DecodeContext::default();
    ctx.objects.push(Value::Array {
        assoc_entries: vec![],
        dense_entries: vec![Value::Null],
    });
    ctx.budget.charge(262_142, 0).unwrap();
    let mut reader = ByteReader::new(&[amf3_marker::ARRAY, 0][..]);
    assert!(matches!(
        Value::decode_with(&mut reader, &mut ctx),
        Err(AmfError::ExpansionLimit)
    ));
}
