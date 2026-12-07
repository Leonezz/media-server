use core::time;

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecode, WireDecodeWith};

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
}

fn read_u29<B: Buf + Clone>(reader: &mut ByteReader<B>) -> AmfResult<u32> {
    let mut result: u32 = 0;
    for _ in 0..3 {
        let byte = reader.read_u8()?;
        result = (result << 7) | ((byte as u32) & 0b0111_1111);
        if (byte & 0b1000_0000) == 0 {
            return Ok(result);
        }
    }
    let byte = reader.read_u8()?;
    Ok((result << 8) | (byte as u32))
}

fn read_size_or_index<B: Buf + Clone>(reader: &mut ByteReader<B>) -> AmfResult<SizeOrIndex> {
    let u29 = read_u29(reader)? as usize;
    if (u29 & 0b01) == 0 {
        Ok(SizeOrIndex::Index(u29 >> 1))
    } else {
        Ok(SizeOrIndex::Size(u29 >> 1))
    }
}

fn read_utf8<B: Buf + Clone>(reader: &mut ByteReader<B>, len: usize) -> AmfResult<String> {
    let buf = reader.read_vec(len)?;
    Ok(String::from_utf8(buf)?)
}

fn read_and_record_utf8<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &mut Amf3DecodeContext,
) -> AmfResult<String> {
    match read_size_or_index(reader)? {
        SizeOrIndex::Index(index) => {
            let result = ctx
                .strings
                .get(index)
                .ok_or(AmfError::OutOfRangeReference { index })?;
            Ok(result.clone())
        }
        SizeOrIndex::Size(size) => {
            let str = read_utf8(reader, size)?;
            if !str.is_empty() {
                ctx.strings.push(str.clone());
            }
            Ok(str)
        }
    }
}

fn read_and_record_object<B: Buf + Clone, F>(
    reader: &mut ByteReader<B>,
    ctx: &mut Amf3DecodeContext,
    f: F,
) -> AmfResult<Value>
where
    F: FnOnce(&mut ByteReader<B>, &mut Amf3DecodeContext, usize) -> AmfResult<Value>,
{
    match read_size_or_index(reader)? {
        SizeOrIndex::Index(index) => ctx
            .objects
            .get(index)
            .ok_or(AmfError::OutOfRangeReference { index })
            .and_then(|v| {
                if *v == Value::Null {
                    Err(AmfError::CircularReference { index })
                } else {
                    Ok(v.clone())
                }
            }),
        SizeOrIndex::Size(size) => {
            let index = ctx.objects.len();
            ctx.objects.push(Value::Null);
            let result = f(reader, ctx, size)?;
            ctx.objects[index] = result.clone();
            Ok(result)
        }
    }
}

fn read_trait<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &mut Amf3DecodeContext,
    size: usize,
) -> AmfResult<Amf3Trait> {
    if (size & 0b1) == 0 {
        let index = size >> 1;
        let result = ctx
            .traits
            .get(index)
            .ok_or(AmfError::OutOfRangeReference { index })?;
        return Ok(result.clone());
    }

    if (size & 0b10) != 0 {
        let class_name = read_and_record_utf8(reader, ctx)?;
        return Err(AmfError::UnsupportedExternalizable { name: class_name });
    }

    let is_dynamic = (size & 0b100) != 0;
    let field_num = size >> 3;
    let class_name = read_and_record_utf8(reader, ctx)?;
    let fields = (0..field_num)
        .map(|_| read_and_record_utf8(reader, ctx))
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

fn read_and_record_trait<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &mut Amf3DecodeContext,
    size: usize,
) -> AmfResult<Amf3Trait> {
    let result = read_trait(reader, ctx, size)?;
    ctx.traits.push(result.clone());
    Ok(result)
}

fn read_pairs<B: Buf + Clone>(
    reader: &mut ByteReader<B>,
    ctx: &mut Amf3DecodeContext,
) -> AmfResult<Vec<(String, Value)>> {
    let mut result = Vec::new();
    loop {
        let key = read_and_record_utf8(reader, ctx)?;
        if key.is_empty() {
            return Ok(result);
        }
        let value = Value::decode_with(reader, &mut *ctx)?;
        result.push((key, value));
    }
}

impl WireDecodeWith<&mut Amf3DecodeContext> for Value {
    type Error = AmfError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        ctx: &mut Amf3DecodeContext,
    ) -> Result<Self, Self::Error> {
        let marker = reader.read_u8()?;
        match marker {
            amf3_marker::UNDEFINED => Ok(Value::Undefined),
            amf3_marker::NULL => Ok(Value::Null),
            amf3_marker::FALSE => Ok(Value::Boolean(false)),
            amf3_marker::TRUE => Ok(Value::Boolean(true)),
            amf3_marker::INTEGER => {
                let raw = read_u29(reader)? as i32;
                let signed = if raw >= (1 << 28) {
                    raw - (1 << 29)
                } else {
                    raw
                };
                Ok(Value::Integer(signed))
            }
            amf3_marker::DOUBLE => Ok(Value::Double(reader.read_f64_be()?)),
            amf3_marker::STRING => read_and_record_utf8(reader, ctx).map(Value::String),
            amf3_marker::XML_DOCUMENT => read_and_record_object(reader, ctx, |r, _, size| {
                read_utf8(r, size).map(Value::XMLDocument)
            }),
            amf3_marker::DATE => read_and_record_object(reader, ctx, |r, _, _| {
                let millis_timestamp = r.read_f64_be()?;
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
            amf3_marker::ARRAY => read_and_record_object(reader, ctx, |r, c, size| {
                let assoc_entries = read_pairs(r, c)?;
                let dense_entries = (0..size)
                    .map(|_| Value::decode_with(r, &mut *c))
                    .collect::<AmfResult<_>>()?;
                Ok(Value::Array {
                    assoc_entries,
                    dense_entries,
                })
            }),
            amf3_marker::OBJECT => read_and_record_object(reader, ctx, |r, c, size| {
                let amf3_trait = read_and_record_trait(r, c, size)?;
                let mut entries = amf3_trait
                    .fields
                    .iter()
                    .map(|key| {
                        let value = Value::decode_with(r, &mut *c)?;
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
                read_and_record_object(reader, ctx, |r, _, len| read_utf8(r, len).map(Value::XML))
            }
            amf3_marker::BYTE_ARRAY => read_and_record_object(reader, ctx, |r, _, len| {
                Ok(Value::ByteArray(r.read_vec(len)?))
            }),
            amf3_marker::VECTOR_INT => read_and_record_object(reader, ctx, |r, _, count| {
                let is_fixed = r.read_u8()? != 0;
                let entries = (0..count)
                    .map(|_| r.read_i32_be())
                    .collect::<Result<_, _>>()?;
                Ok(Value::I32Vector { is_fixed, entries })
            }),
            amf3_marker::VECTOR_UINT => read_and_record_object(reader, ctx, |r, _, count| {
                let is_fixed = r.read_u8()? != 0;
                let entries = (0..count)
                    .map(|_| r.read_u32_be())
                    .collect::<Result<_, _>>()?;
                Ok(Value::U32Vector { is_fixed, entries })
            }),
            amf3_marker::VECTOR_DOUBLE => read_and_record_object(reader, ctx, |r, _, count| {
                let is_fixed = r.read_u8()? != 0;
                let entries = (0..count)
                    .map(|_| r.read_f64_be())
                    .collect::<Result<_, _>>()?;
                Ok(Value::DoubleVector { is_fixed, entries })
            }),
            amf3_marker::VECTOR_OBJECT => read_and_record_object(reader, ctx, |r, c, count| {
                let is_fixed = r.read_u8()? != 0;
                let class_name = read_and_record_utf8(r, c)?;
                let entries = (0..count)
                    .map(|_| Value::decode_with(r, &mut *c))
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
            amf3_marker::DICTIONARY => read_and_record_object(reader, ctx, |r, c, count| {
                let is_weak = r.read_u8()? == 1;
                let entries = (0..count)
                    .map(|_| {
                        let key = Value::decode_with(r, &mut *c)?;
                        let value = Value::decode_with(r, &mut *c)?;
                        Ok((key, value))
                    })
                    .collect::<AmfResult<_>>()?;
                Ok(Value::Dictionary { is_weak, entries })
            }),
            _ => Err(AmfError::Unknown { marker }),
        }
    }
}

impl WireDecode for Value {
    type Error = AmfError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let mut ctx = Amf3DecodeContext::default();
        Self::decode_with(reader, &mut ctx)
    }
}
