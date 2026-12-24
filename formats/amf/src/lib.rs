use std::{collections::HashMap, mem::size_of_val};

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use errors::{AmfError, AmfResult};

pub mod amf0;
pub mod amf3;
pub mod errors;

// Bound recursive containers in both AMF0 and embedded AVM+ data.
const MAX_NESTING: usize = 32;

/// Charge every materialized node, including copies held by reference tables.
/// Wire nesting alone cannot bound the height or cost of a referenced tree.
#[derive(Debug, Default)]
struct ExpansionBudget {
    nodes: usize,
    bytes: usize,
}

impl ExpansionBudget {
    fn charge(&mut self, nodes: usize, bytes: usize) -> AmfResult<()> {
        self.nodes = self.nodes.saturating_add(nodes);
        self.bytes = self.bytes.saturating_add(bytes);
        if self.nodes > 262_144 || self.bytes > 32 * 1024 * 1024 {
            return Err(AmfError::ExpansionLimit);
        }
        Ok(())
    }

    fn copy<T: ExpandedValue>(&mut self, value: &T, depth: usize) -> AmfResult<T> {
        value.account(self, depth)?;
        Ok(value.clone())
    }

    fn pairs<T: ExpandedValue>(&mut self, entries: &[(String, T)], depth: usize) -> AmfResult<()> {
        for (name, value) in entries {
            self.charge(0, name.len())?;
            value.account(self, depth)?;
        }
        Ok(())
    }

    fn items<T: ExpandedValue>(&mut self, entries: &[T], depth: usize) -> AmfResult<()> {
        for value in entries {
            value.account(self, depth)?;
        }
        Ok(())
    }
}

trait ExpandedValue: Clone {
    fn account(&self, budget: &mut ExpansionBudget, depth: usize) -> AmfResult<()>;
}

impl ExpandedValue for amf0::Value {
    fn account(&self, budget: &mut ExpansionBudget, depth: usize) -> AmfResult<()> {
        if depth > MAX_NESTING {
            return Err(AmfError::NestingTooDeep);
        }
        budget.charge(1, 0)?;
        match self {
            Self::String(s) | Self::XMLDocument(s) => budget.charge(0, s.len()),
            Self::Object { name, entries } => {
                budget.charge(0, name.as_ref().map_or(0, String::len))?;
                budget.pairs(entries, depth + 1)
            }
            Self::ECMAArray(entries) => budget.pairs(entries, depth + 1),
            Self::StrictArray(entries) => budget.items(entries, depth + 1),
            Self::AVMPlus(value) => value.account(budget, depth),
            _ => Ok(()),
        }
    }
}

impl ExpandedValue for amf3::Value {
    fn account(&self, budget: &mut ExpansionBudget, depth: usize) -> AmfResult<()> {
        if depth > MAX_NESTING {
            return Err(AmfError::NestingTooDeep);
        }
        budget.charge(1, 0)?;
        match self {
            Self::String(s) | Self::XMLDocument(s) | Self::XML(s) => budget.charge(0, s.len()),
            Self::Object { name, entries, .. } => {
                budget.charge(0, name.as_ref().map_or(0, String::len))?;
                budget.pairs(entries, depth + 1)
            }
            Self::Array {
                assoc_entries,
                dense_entries,
            } => {
                budget.pairs(assoc_entries, depth + 1)?;
                budget.items(dense_entries, depth + 1)
            }
            Self::ObjectVector {
                class_name,
                entries,
                ..
            } => {
                budget.charge(0, class_name.as_ref().map_or(0, String::len))?;
                budget.items(entries, depth + 1)
            }
            Self::Dictionary { entries, .. } => {
                for (key, value) in entries {
                    key.account(budget, depth + 1)?;
                    value.account(budget, depth + 1)?;
                }
                Ok(())
            }
            Self::ByteArray(bytes) => budget.charge(0, bytes.len()),
            Self::I32Vector { entries, .. } => budget.charge(0, size_of_val(entries.as_slice())),
            Self::U32Vector { entries, .. } => budget.charge(0, size_of_val(entries.as_slice())),
            Self::DoubleVector { entries, .. } => budget.charge(0, size_of_val(entries.as_slice())),
            _ => Ok(()),
        }
    }
}

/// Local version-dispatched union view over AMF 0 and AMF 3 wire values.
#[derive(Debug, Clone, WireSchema)]
#[wire(name = "amf_value", local)]
#[wire_scope(
    amf0,
    direct_only,
    doc = "AMF 0 encoded value decoded when Version::Amf0 is selected.",
    spec = media_standards::AMF0,
    syntax = "2"
)]
#[wire_scope(
    amf3,
    direct_only,
    doc = "AMF 3 encoded value decoded when Version::Amf3 is selected.",
    spec = media_standards::AMF3,
    syntax = "3"
)]
pub enum Value {
    AMF0Value(amf0::Value),
    AMF3Value(amf3::Value),
}

impl From<amf0::Value> for Value {
    fn from(value: amf0::Value) -> Self {
        Value::AMF0Value(value)
    }
}

impl From<amf3::Value> for Value {
    fn from(value: amf3::Value) -> Self {
        Value::AMF3Value(value)
    }
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Version {
    #[default]
    Amf0 = 0,
    Amf3 = 3,
}

impl WireInspectWith<Version> for Value {
    type Error = AmfError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        version: Version,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        match version {
            Version::Amf0 => cursor
                .scope(f.amf0, amf0::Value::decode_wire)
                .map(Value::AMF0Value),
            Version::Amf3 => cursor
                .scope(f.amf3, amf3::Value::decode_wire)
                .map(Value::AMF3Value),
        }
    }
}

impl WireDecodeWith<Version> for Value {
    type Error = AmfError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        version: Version,
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, version)
    }
}

impl WireEncode for Value {
    type Error = AmfError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Value::AMF0Value(v) => v.encode(writer),
            Value::AMF3Value(v) => v.encode(writer),
        }
    }

    #[inline]
    fn encoded_size_hint(&self) -> usize {
        match self {
            Value::AMF0Value(v) => v.encoded_len(),
            Value::AMF3Value(v) => v.encoded_len(),
        }
    }
}

impl Value {
    pub fn read_string<C: ByteCursor>(
        cursor: &mut C,
        version: Version,
    ) -> AmfResult<Option<String>> {
        let value = Value::decode_wire_with(cursor, version)?;
        Ok(value.try_as_str().map(|v| v.to_owned()))
    }

    pub fn read_null<C: ByteCursor>(cursor: &mut C, version: Version) -> AmfResult<Option<()>> {
        let value = Value::decode_wire_with(cursor, version)?;
        match value {
            Value::AMF0Value(value) => {
                if matches!(value, amf0::Value::Null) {
                    Ok(Some(()))
                } else {
                    Ok(None)
                }
            }
            Value::AMF3Value(value) => {
                if matches!(value, amf3::Value::Null) {
                    Ok(Some(()))
                } else {
                    Ok(None)
                }
            }
        }
    }

    pub fn read_number<C: ByteCursor>(cursor: &mut C, version: Version) -> AmfResult<Option<f64>> {
        let value = Value::decode_wire_with(cursor, version)?;
        Ok(value.try_as_f64())
    }

    pub fn read_object<C: ByteCursor>(
        cursor: &mut C,
        version: Version,
    ) -> AmfResult<Option<HashMap<String, Value>>> {
        let value = Value::decode_wire_with(cursor, version)?;
        match value.try_into_pairs() {
            Ok(iter) => Ok(Some(iter.collect::<HashMap<String, Value>>())),
            _ => Ok(None),
        }
    }

    pub fn read_bool<C: ByteCursor>(cursor: &mut C, version: Version) -> AmfResult<Option<bool>> {
        let value = Value::decode_wire_with(cursor, version)?;
        Ok(value.try_as_bool())
    }

    pub fn read_all<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        version: Version,
    ) -> AmfResult<Vec<Self>> {
        match version {
            Version::Amf0 => Ok(amf0::Value::read_all(reader)?
                .into_iter()
                .map(Value::from)
                .collect()),
            Version::Amf3 => Ok(amf3::Value::read_all(reader)?
                .into_iter()
                .map(Value::from)
                .collect()),
        }
    }

    pub fn write_str(value: &str, writer: &mut ByteWriter<'_>, version: Version) -> AmfResult<()> {
        let value = match version {
            Version::Amf0 => Value::AMF0Value(amf0::Value::String(value.to_string())),
            Version::Amf3 => Value::AMF3Value(amf3::Value::String(value.to_string())),
        };
        value.encode(writer)
    }

    pub fn write_bool(value: bool, writer: &mut ByteWriter<'_>, version: Version) -> AmfResult<()> {
        let value = match version {
            Version::Amf0 => Value::AMF0Value(amf0::Value::Boolean(value)),
            Version::Amf3 => Value::AMF3Value(amf3::Value::Boolean(value)),
        };
        value.encode(writer)
    }

    pub fn write_number<T: Into<f64>>(
        value: T,
        writer: &mut ByteWriter<'_>,
        version: Version,
    ) -> AmfResult<()> {
        let value = match version {
            Version::Amf0 => Value::AMF0Value(amf0::Value::Number(value.into())),
            Version::Amf3 => Value::AMF3Value(amf3::Value::Double(value.into())),
        };
        value.encode(writer)
    }

    pub fn write_null(writer: &mut ByteWriter<'_>, version: Version) -> AmfResult<()> {
        match version {
            Version::Amf0 => Value::AMF0Value(amf0::Value::Null).encode(writer),
            Version::Amf3 => Value::AMF3Value(amf3::Value::Null).encode(writer),
        }
    }

    pub fn write_nullable_object<T: Into<HashMap<String, Value>>>(
        value: Option<T>,
        writer: &mut ByteWriter<'_>,
        version: Version,
    ) -> AmfResult<()> {
        match value {
            Some(obj) => Self::write_key_value_pairs(obj.into(), writer, version)?,
            None => Self::write_null(writer, version)?,
        }
        Ok(())
    }

    pub fn write_key_value_pairs(
        value: HashMap<String, Value>,
        writer: &mut ByteWriter<'_>,
        version: Version,
    ) -> AmfResult<()> {
        if version == Version::Amf0 {
            let mut pairs: Vec<(String, amf0::Value)> = Vec::new();
            for (k, v) in value {
                match v {
                    Value::AMF0Value(v0_value) => pairs.push((k, v0_value)),
                    Value::AMF3Value(v3_value) => pairs.push((k, amf0::Value::AVMPlus(v3_value))),
                }
            }

            Value::AMF0Value(amf0::Value::Object {
                name: None,
                entries: pairs,
            })
            .encode(writer)
        } else {
            let mut all_v3 = true;
            for v in value.values() {
                if let Value::AMF0Value(_) = v {
                    all_v3 = false;
                }
            }

            if all_v3 {
                let mut pairs: Vec<(String, amf3::Value)> = Vec::new();
                for (k, v) in &value {
                    if let Value::AMF3Value(v3_value) = v {
                        pairs.push((k.clone(), v3_value.clone()));
                    } else {
                        unreachable!("object should be full of v3 value");
                    }
                }
                Value::AMF3Value(amf3::Value::Object {
                    name: None,
                    sealed_fields_count: 0,
                    entries: pairs,
                })
                .encode(writer)
            } else {
                Value::write_key_value_pairs(value, writer, Version::Amf0)
            }
        }
    }

    pub fn try_as_str(&self) -> Option<&str> {
        match *self {
            Value::AMF0Value(ref v) => v.try_as_str(),
            Value::AMF3Value(ref v) => v.try_as_str(),
        }
    }

    pub fn try_as_f64(&self) -> Option<f64> {
        match *self {
            Value::AMF0Value(ref v) => v.try_as_f64(),
            Value::AMF3Value(ref v) => v.try_as_f64(),
        }
    }

    pub fn try_as_bool(&self) -> Option<bool> {
        match *self {
            Value::AMF0Value(ref v) => v.try_as_bool(),
            Value::AMF3Value(ref v) => v.try_as_bool(),
        }
    }

    pub fn try_into_values(self) -> Result<Box<dyn Iterator<Item = Value>>, Self> {
        match self {
            Value::AMF0Value(v) => v.try_into_values().map_err(Value::AMF0Value),
            Value::AMF3Value(v) => v
                .try_into_values()
                .map(|iter| iter.map(Value::AMF3Value))
                .map(iter_boxed)
                .map_err(Value::AMF3Value),
        }
    }

    pub fn try_into_pairs(self) -> Result<Box<dyn Iterator<Item = (String, Value)>>, Self> {
        match self {
            Value::AMF0Value(v) => v.try_into_pairs().map_err(Value::AMF0Value),
            Value::AMF3Value(v) => v
                .try_into_pairs()
                .map(|iter| iter.map(|(key, value)| (key, Value::AMF3Value(value))))
                .map(iter_boxed)
                .map_err(Value::AMF3Value),
        }
    }
}

fn iter_boxed<I, T>(iter: I) -> Box<dyn Iterator<Item = T>>
where
    I: Iterator<Item = T> + 'static,
{
    Box::new(iter)
}

/// Makes a `String` value.
pub fn string<T>(t: T, version: Version) -> Value
where
    String: From<T>,
{
    match version {
        Version::Amf0 => Value::AMF0Value(amf0::string(t)),
        Version::Amf3 => Value::AMF3Value(amf3::string(t)),
    }
}

/// Makes a `Number` value.
pub fn number<T>(t: T, version: Version) -> Value
where
    f64: From<T>,
{
    match version {
        Version::Amf0 => Value::AMF0Value(amf0::number(t)),
        Version::Amf3 => Value::AMF3Value(amf3::number(t)),
    }
}

/// Makes a `Bool` value.
pub fn bool<T>(t: T, version: Version) -> Value
where
    bool: From<T>,
{
    match version {
        Version::Amf0 => Value::AMF0Value(amf0::bool(t)),
        Version::Amf3 => Value::AMF3Value(amf3::bool(t)),
    }
}

pub trait AmfComplexObject {
    fn extract_bool_field(&self, key: &str) -> Option<bool>;
    fn extract_number_field(&self, key: &str) -> Option<f64>;
    fn extract_string_field(&self, key: &str) -> Option<String>;
    fn extract_array_field(&self, key: &str) -> Option<Box<dyn Iterator<Item = Value>>>;
    fn extract_object_field(&self, key: &str) -> Option<Box<dyn Iterator<Item = (String, Value)>>>;
}

impl AmfComplexObject for HashMap<String, Value> {
    fn extract_bool_field(&self, key: &str) -> Option<bool> {
        match self.get(key) {
            Some(value) => value.try_as_bool(),
            None => None,
        }
    }

    fn extract_number_field(&self, key: &str) -> Option<f64> {
        match self.get(key) {
            Some(value) => value.try_as_f64(),
            None => None,
        }
    }

    fn extract_string_field(&self, key: &str) -> Option<String> {
        match self.get(key) {
            Some(value) => value.try_as_str().map(|s| s.to_string()),
            None => None,
        }
    }

    fn extract_array_field(&self, key: &str) -> Option<Box<dyn Iterator<Item = Value>>> {
        match self.get(key).cloned() {
            Some(v) => v.try_into_values().ok(),
            None => None,
        }
    }

    fn extract_object_field(&self, key: &str) -> Option<Box<dyn Iterator<Item = (String, Value)>>> {
        match self.get(key).cloned() {
            Some(v) => v.try_into_pairs().ok(),
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos, CitationPolicy, RefRole, SyntaxValue};

    use super::*;

    #[test]
    fn union_value_preserves_branch_citations_without_cross_inheritance() {
        let amf0_raw = b"\x02\x00\x02hi";
        let r0 = Value::inspect_slice_with(amf0_raw, Version::Amf0);
        assert!(
            matches!(&r0.parsed, Ok(Value::AMF0Value(amf0::Value::String(text))) if text == "hi")
        );
        let root0 = r0.tree.root().unwrap();
        assert!(root0.desc.semantics.summary.is_some());
        assert_eq!(root0.desc.semantics.citation_policy, CitationPolicy::Local);
        assert_eq!(root0.semantics().refs().count(), 0);
        let scope0 = r0.tree.find_by_path("amf0").unwrap();
        assert_eq!(scope0.span.byte_range(), 0..5);
        assert_eq!(
            scope0
                .semantics()
                .refs()
                .map(|r| (r.spec, r.clause, r.role))
                .collect::<Vec<_>>(),
            vec![(&media_standards::AMF0, Some("2"), RefRole::Syntax)]
        );
        let s0 = r0.tree.find_by_path("amf0.string").unwrap();
        assert_eq!(s0.span.byte_range(), 3..5);
        assert_eq!(s0.value, SyntaxValue::Text("hi".into()));
        assert_eq!(
            r0.tree.node_at_bit(BitPos::from_byte(3)),
            BitHit::Node(s0.id)
        );
        assert_eq!(
            s0.semantics().refs().map(|r| r.spec).collect::<Vec<_>>(),
            [&media_standards::AMF0]
        );

        let amf3_raw = b"\x06\x05hi";
        let r3 = Value::inspect_slice_with(amf3_raw, Version::Amf3);
        assert!(
            matches!(&r3.parsed, Ok(Value::AMF3Value(amf3::Value::String(text))) if text == "hi")
        );
        let scope3 = r3.tree.find_by_path("amf3").unwrap();
        assert_eq!(scope3.span.byte_range(), 0..4);
        assert_eq!(
            scope3
                .semantics()
                .refs()
                .map(|r| (r.spec, r.clause, r.role))
                .collect::<Vec<_>>(),
            vec![(&media_standards::AMF3, Some("3"), RefRole::Syntax)]
        );
        let s3 = r3.tree.find_by_path("amf3.string").unwrap();
        assert_eq!(s3.span.byte_range(), 2..4);
        assert_eq!(s3.value, SyntaxValue::BytesRange { start: 2, len: 2 });
        assert_eq!(&amf3_raw[s3.span.byte_range()], b"hi");
        assert_eq!(
            r3.tree.node_at_bit(BitPos::from_byte(2)),
            BitHit::Node(s3.id)
        );
        assert_eq!(
            s3.semantics().refs().map(|r| r.spec).collect::<Vec<_>>(),
            [&media_standards::AMF3]
        );
    }
}
