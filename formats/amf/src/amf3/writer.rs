use wire_codec::{ByteWriter, WireEncode};

use crate::errors::{AmfError, AmfResult};

use super::{Value, amf3_marker};

#[inline]
const fn u29_encoded_len(u29: u32) -> usize {
    if u29 < 0x80 {
        1
    } else if u29 < 0x4000 {
        2
    } else if u29 < 0x20_0000 {
        3
    } else {
        4
    }
}

#[inline]
const fn size_encoded_len(size: usize) -> usize {
    u29_encoded_len(((size << 1) | 1) as u32)
}

#[inline]
const fn utf8_encoded_len(s: &str) -> usize {
    size_encoded_len(s.len()) + s.len()
}

fn pairs_encoded_len(pairs: &[(String, Value)]) -> usize {
    pairs
        .iter()
        .map(|(k, v)| utf8_encoded_len(k) + v.encoded_len())
        .sum::<usize>()
        + utf8_encoded_len("")
}

fn trait_encoded_len(
    class_name: &Option<String>,
    entries: &[(String, Value)],
    sealed_count: usize,
) -> usize {
    let is_dynamic = (sealed_count < entries.len()) as usize;
    let u28 = (sealed_count << 3) | (is_dynamic << 2) | 1;
    size_encoded_len(u28)
        + utf8_encoded_len(class_name.as_deref().unwrap_or(""))
        + entries
            .iter()
            .take(sealed_count)
            .map(|(k, _)| utf8_encoded_len(k))
            .sum::<usize>()
}

fn write_u29(writer: &mut ByteWriter<'_>, u29: u32) -> AmfResult<()> {
    match u29 {
        i if i < 0x80 => {
            writer.write_u8(i as u8);
        }
        i if i < 0x4000 => {
            writer.write_u8(((u29 >> 7) | 0b1000_0000) as u8);
            writer.write_u8((u29 & 0b0111_1111) as u8);
        }
        i if i < 0x20_0000 => {
            writer.write_u8(((u29 >> 14) | 0b1000_0000) as u8);
            writer.write_u8(((u29 >> 7) | 0b1000_0000) as u8);
            writer.write_u8((u29 & 0b0111_1111) as u8);
        }
        i if i < 0x4000_0000 => {
            writer.write_u8(((u29 >> 22) | 0b1000_0000) as u8);
            writer.write_u8(((u29 >> 15) | 0b1000_0000) as u8);
            writer.write_u8(((u29 >> 8) | 0b1000_0000) as u8);
            writer.write_u8((u29 & 0b1111_1111) as u8);
        }
        _ => return Err(AmfError::U29OutOfRange { value: u29 }),
    }
    Ok(())
}

fn write_size(writer: &mut ByteWriter<'_>, size: usize) -> AmfResult<()> {
    if size >= (1 << 28) {
        return Err(AmfError::SizeOutOfRange { value: size });
    }
    write_u29(writer, ((size << 1) | 1) as u32)
}

fn write_utf8(writer: &mut ByteWriter<'_>, value: &str) -> AmfResult<()> {
    write_size(writer, value.len())?;
    writer.write_slice(value.as_bytes());
    Ok(())
}

fn write_pairs(writer: &mut ByteWriter<'_>, pairs: &[(String, Value)]) -> AmfResult<()> {
    for (key, value) in pairs {
        write_utf8(writer, key)?;
        value.encode(writer)?;
    }
    write_utf8(writer, "")
}

fn write_trait(
    writer: &mut ByteWriter<'_>,
    class_name: &Option<String>,
    entries: &[(String, Value)],
    sealed_count: usize,
) -> AmfResult<()> {
    if sealed_count > entries.len() {
        return Err(AmfError::Amf3TraitInvalid {
            entries: Vec::from(entries),
            sealed_count,
        });
    }
    let not_reference_bit = 1_usize;
    let is_externalizable = false as usize;
    let is_dynamic = (sealed_count < entries.len()) as usize;
    let u28 =
        (sealed_count << 3) | (is_dynamic << 2) | (is_externalizable << 1) | not_reference_bit;
    write_size(writer, u28)?;
    write_utf8(writer, class_name.as_deref().unwrap_or(""))?;
    for (key, _) in entries.iter().take(sealed_count) {
        write_utf8(writer, key)?;
    }
    Ok(())
}

impl Value {
    /// Exact encoded wire byte length of this AMF3 value (zero allocations).
    pub fn encoded_len(&self) -> usize {
        match self {
            Value::Undefined | Value::Null | Value::Boolean(_) => 1,
            Value::Integer(value) => {
                let u29 = if *value >= 0 {
                    *value as u32
                } else {
                    ((1 << 29) + *value) as u32
                };
                1 + u29_encoded_len(u29)
            }
            Value::Double(_) => 1 + 8,
            Value::String(s) | Value::XMLDocument(s) | Value::XML(s) => 1 + utf8_encoded_len(s),
            Value::Date { .. } => 1 + size_encoded_len(0) + 8,
            Value::Array {
                assoc_entries,
                dense_entries,
            } => {
                1 + size_encoded_len(dense_entries.len())
                    + pairs_encoded_len(assoc_entries)
                    + dense_entries.iter().map(Self::encoded_len).sum::<usize>()
            }
            Value::Object {
                name,
                sealed_fields_count,
                entries,
            } => {
                let sealed = (*sealed_fields_count).min(entries.len());
                let sealed_vals: usize = entries
                    .iter()
                    .take(sealed)
                    .map(|(_, v)| v.encoded_len())
                    .sum();
                let dyn_vals = if entries.len() > sealed {
                    pairs_encoded_len(&entries[sealed..])
                } else {
                    0
                };
                1 + trait_encoded_len(name, entries, sealed) + sealed_vals + dyn_vals
            }
            Value::ByteArray(bytes) => 1 + size_encoded_len(bytes.len()) + bytes.len(),
            Value::I32Vector { entries, .. } => {
                1 + size_encoded_len(entries.len()) + 1 + entries.len() * 4
            }
            Value::U32Vector { entries, .. } => {
                1 + size_encoded_len(entries.len()) + 1 + entries.len() * 4
            }
            Value::DoubleVector { entries, .. } => {
                1 + size_encoded_len(entries.len()) + 1 + entries.len() * 8
            }
            Value::ObjectVector {
                class_name,
                entries,
                ..
            } => {
                1 + size_encoded_len(entries.len())
                    + 1
                    + utf8_encoded_len(class_name.as_deref().unwrap_or(""))
                    + entries.iter().map(Self::encoded_len).sum::<usize>()
            }
            Value::Dictionary { entries, .. } => {
                1 + size_encoded_len(entries.len())
                    + 1
                    + entries
                        .iter()
                        .map(|(k, v)| k.encoded_len() + v.encoded_len())
                        .sum::<usize>()
            }
        }
    }
}

impl WireEncode for Value {
    type Error = AmfError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Value::Undefined => writer.write_u8(amf3_marker::UNDEFINED),
            Value::Null => writer.write_u8(amf3_marker::NULL),
            Value::Boolean(value) => {
                writer.write_u8(if *value {
                    amf3_marker::TRUE
                } else {
                    amf3_marker::FALSE
                });
            }
            Value::Integer(value) => {
                writer.write_u8(amf3_marker::INTEGER);
                let u29 = if *value >= 0 {
                    *value as u32
                } else {
                    ((1 << 29) + *value) as u32
                };
                write_u29(writer, u29)?;
            }
            Value::Double(value) => {
                writer.write_u8(amf3_marker::DOUBLE);
                writer.write_f64_be(*value);
            }
            Value::String(value) => {
                writer.write_u8(amf3_marker::STRING);
                write_utf8(writer, value)?;
            }
            Value::XMLDocument(value) => {
                writer.write_u8(amf3_marker::XML_DOCUMENT);
                write_utf8(writer, value)?;
            }
            Value::Date { millis_timestamp } => {
                writer.write_u8(amf3_marker::DATE);
                write_size(writer, 0)?;
                writer.write_f64_be(millis_timestamp.as_millis() as f64);
            }
            Value::Array {
                assoc_entries,
                dense_entries,
            } => {
                writer.write_u8(amf3_marker::ARRAY);
                write_size(writer, dense_entries.len())?;
                write_pairs(writer, assoc_entries)?;
                for value in dense_entries {
                    value.encode(writer)?;
                }
            }
            Value::Object {
                name,
                sealed_fields_count,
                entries,
            } => {
                writer.write_u8(amf3_marker::OBJECT);
                write_trait(writer, name, entries, *sealed_fields_count)?;
                for (_, value) in entries.iter().take(*sealed_fields_count) {
                    value.encode(writer)?;
                }
                if entries.len() > *sealed_fields_count {
                    write_pairs(writer, &entries[*sealed_fields_count..])?;
                }
            }
            Value::XML(value) => {
                writer.write_u8(amf3_marker::XML);
                write_utf8(writer, value)?;
            }
            Value::ByteArray(value) => {
                writer.write_u8(amf3_marker::BYTE_ARRAY);
                write_size(writer, value.len())?;
                writer.write_slice(value);
            }
            Value::I32Vector { is_fixed, entries } => {
                writer.write_u8(amf3_marker::VECTOR_INT);
                write_size(writer, entries.len())?;
                writer.write_u8(*is_fixed as u8);
                for v in entries {
                    writer.write_i32_be(*v);
                }
            }
            Value::U32Vector { is_fixed, entries } => {
                writer.write_u8(amf3_marker::VECTOR_UINT);
                write_size(writer, entries.len())?;
                writer.write_u8(*is_fixed as u8);
                for v in entries {
                    writer.write_u32_be(*v);
                }
            }
            Value::DoubleVector { is_fixed, entries } => {
                writer.write_u8(amf3_marker::VECTOR_DOUBLE);
                write_size(writer, entries.len())?;
                writer.write_u8(*is_fixed as u8);
                for v in entries {
                    writer.write_f64_be(*v);
                }
            }
            Value::ObjectVector {
                is_fixed,
                class_name,
                entries,
            } => {
                writer.write_u8(amf3_marker::VECTOR_OBJECT);
                write_size(writer, entries.len())?;
                writer.write_u8(*is_fixed as u8);
                write_utf8(writer, class_name.as_deref().unwrap_or(""))?;
                for v in entries {
                    v.encode(writer)?;
                }
            }
            Value::Dictionary { is_weak, entries } => {
                writer.write_u8(amf3_marker::DICTIONARY);
                write_size(writer, entries.len())?;
                writer.write_u8(*is_weak as u8);
                for (key, value) in entries {
                    key.encode(writer)?;
                    value.encode(writer)?;
                }
            }
        }
        Ok(())
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
