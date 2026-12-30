use std::{collections::HashMap, mem::size_of_val};

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecodeWith, WireEncode, WireInspectWith,
    WireSchema,
};

use errors::{AmfError, AmfResult};

// Keep the byte constants used by both codecs and the inspection table on
// one list. A marker need not correspond one-to-one to a decoded Value.
macro_rules! amf_markers {
    ($name:literal, $spec:path, $clause:literal, [
        $(($constant:ident = $byte:literal, $status:ident, $label:literal, $summary:literal)),+ $(,)?
    ]) => {
        $(pub(super) const $constant: u8 = $byte;)+

        wire_codec::value_table! {
            pub(super) Marker, $name, $spec, $clause,
            [ $((Exact($constant as u64), $status, $label, $summary)),+ ]
        }
    };
}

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

/// Reference tables for successive values in one AMF message.
pub enum DecodeContext {
    Amf0(amf0::Amf0DecodeContext),
    Amf3(amf3::Amf3DecodeContext),
}

/// The AMF type of a textual value survives reference resolution and AVM+ dispatch.
#[derive(PartialEq, Eq)]
pub enum Text {
    String(String),
    XmlDocument(String),
    Xml(String),
}

impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        match self {
            Self::String(text) | Self::XmlDocument(text) | Self::Xml(text) => text,
        }
    }
}

impl From<Text> for String {
    fn from(value: Text) -> Self {
        match value {
            Text::String(text) | Text::XmlDocument(text) | Text::Xml(text) => text,
        }
    }
}

impl DecodeContext {
    pub fn new(version: Version) -> Self {
        match version {
            Version::Amf0 => Self::Amf0(amf0::Amf0DecodeContext::default()),
            Version::Amf3 => Self::Amf3(amf3::Amf3DecodeContext::default()),
        }
    }

    pub fn version(&self) -> Version {
        match self {
            Self::Amf0(_) => Version::Amf0,
            Self::Amf3(_) => Version::Amf3,
        }
    }

    pub fn read_value<C: ByteCursor>(&mut self, cursor: &mut C) -> AmfResult<Value> {
        let f = &Value::F;
        match self {
            Self::Amf0(ctx) => cursor
                .scope(f.amf0, |c| amf0::Value::decode_wire_with(c, ctx))
                .map(Value::AMF0Value),
            Self::Amf3(ctx) => cursor
                .scope(f.amf3, |c| amf3::Value::decode_wire_with(c, ctx))
                .map(Value::AMF3Value),
        }
    }

    pub fn read_text<C: ByteCursor>(&mut self, cursor: &mut C) -> AmfResult<Option<Text>> {
        use amf0::Value as V0;
        use amf3::Value as V3;

        Ok(match self.read_value(cursor)? {
            Value::AMF0Value(V0::String(text)) => Some(Text::String(text)),
            Value::AMF0Value(V0::XMLDocument(text)) => Some(Text::XmlDocument(text)),
            Value::AMF0Value(V0::AVMPlus(v)) | Value::AMF3Value(v) => match v {
                V3::String(text) => Some(Text::String(text)),
                V3::XMLDocument(text) => Some(Text::XmlDocument(text)),
                V3::XML(text) => Some(Text::Xml(text)),
                _ => None,
            },
            _ => None,
        })
    }
}

impl WireInspectWith<Version> for Value {
    type Error = AmfError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        version: Version,
    ) -> Result<Self, Self::Error> {
        DecodeContext::new(version).read_value(cursor)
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
        Ok(DecodeContext::new(version)
            .read_text(cursor)?
            .map(String::from))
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
    use wire_codec::{
        BitHit, BitPos, CitationPolicy, NodeStatus, RefRole, SyntaxValue, ValueDomain, ValueStatus,
        WireDecode, WireInspect,
    };

    use super::*;

    #[test]
    fn text_preserves_source_type_without_changing_string_coercion() {
        for (version, raw, expected) in [
            (Version::Amf0, &b"\x02\0\x01x"[..], Text::String("x".into())),
            (Version::Amf0, b"\x0c\0\0\0\x01x", Text::String("x".into())),
            (
                Version::Amf0,
                b"\x0f\0\0\0\x01x",
                Text::XmlDocument("x".into()),
            ),
            (Version::Amf0, b"\x11\x06\x03x", Text::String("x".into())),
            (Version::Amf0, b"\x11\x0b\x03x", Text::Xml("x".into())),
            (Version::Amf3, b"\x06\x03x", Text::String("x".into())),
            (Version::Amf3, b"\x07\x03x", Text::XmlDocument("x".into())),
            (Version::Amf3, b"\x0b\x03x", Text::Xml("x".into())),
        ] {
            let mut context = DecodeContext::new(version);
            let text = context
                .read_text(&mut ByteReader::new(raw))
                .unwrap()
                .unwrap();
            assert!(text == expected);
            let coerced = Value::read_string(&mut ByteReader::new(raw), version).unwrap();
            assert_eq!(coerced.as_deref(), Some(text.as_ref()));
            assert_eq!(
                Value::decode_with_exact(raw, version).unwrap().try_as_str(),
                coerced.as_deref()
            );
        }
    }

    #[test]
    fn avmplus_switches_marker_tables_at_the_nested_value() {
        // The very same byte selects AVM+ in AMF 0 and Dictionary in AMF 3.
        let raw = b"\x11\x11\x01\x00";
        let report = amf0::Value::inspect_slice(raw);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed, amf0::Value::decode_exact(raw.as_slice()).unwrap());
        assert_eq!(parsed.encode_to_vec().unwrap(), raw);
        for (path, offset, label, spec, clause) in [
            ("marker", 0, "AVM+ object", &media_standards::AMF0, "2.1"),
            (
                "avmplus.marker",
                1,
                "Dictionary",
                &media_standards::AMF3,
                "3.1",
            ),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(0x11));
            assert_eq!(node.span.byte_range(), offset..offset + 1);
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(offset)),
                BitHit::Node(node.id)
            );
            assert_eq!(node.value_info().unwrap().label, label);
            let table = node.desc.semantics.values.unwrap();
            assert_eq!(
                table.refs,
                &[spec.reference(RefRole::ValueTable, Some(clause))]
            );
            assert_eq!(table.entries().len(), 18);
            assert!(table.lookup(0x12).is_none());
        }
        for (path, domain) in [
            ("avmplus.u29", ValueDomain::Contextual),
            ("avmplus.is_weak", ValueDomain::Flag),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.desc.semantics.domain, Some(domain));
        }
        let short = amf0::Value::inspect_slice(&raw[..1]);
        assert!(short.parsed.is_err());
        let missing = short.tree.find_by_path("avmplus.marker").unwrap();
        assert_eq!(missing.status, NodeStatus::Truncated);
        assert!(missing.value_info().is_none());
    }

    #[test]
    fn amf3_inline_byte_array_is_a_value_even_when_it_contains_marker_bytes() {
        let raw = b"\x0c\x05\x11\xff";
        let report = amf3::Value::inspect_slice(raw);
        let value = report.parsed.unwrap();
        assert_eq!(value, amf3::Value::ByteArray(vec![0x11, 0xff]));
        assert_eq!(value.encode_to_vec().unwrap(), raw);
        let bytes = report.tree.find_by_path("byte_array").unwrap();
        assert_eq!(bytes.span.byte_range(), 2..4);
        assert_eq!(bytes.desc.semantics.domain, Some(ValueDomain::Bytes));
        assert_eq!(report.tree.coverage().opaque_ranges, 0);
        let unknown = amf3::Value::inspect_slice(&raw[3..]);
        assert!(matches!(
            unknown.parsed,
            Err(AmfError::Unknown { marker: 0xff })
        ));
        let marker = unknown.tree.find_by_path("marker").unwrap();
        assert_eq!(marker.value, SyntaxValue::UInt(0xff));
        assert!(marker.value_info().is_none());
    }

    #[test]
    fn amf0_rejection_does_not_decide_marker_assignment() {
        for (byte, label, expected) in [
            (0x04, "Movie clip", Some(ValueStatus::Reserved)),
            (0x0d, "Unsupported", Some(ValueStatus::Assigned)),
            (0x0e, "Record set", Some(ValueStatus::Reserved)),
            (0xff, "Unknown", None),
        ] {
            let report = amf0::Value::inspect_slice(&[byte]);
            match (expected, report.parsed.unwrap_err()) {
                (Some(_), AmfError::Unsupported { marker })
                | (None, AmfError::Unknown { marker }) => assert_eq!(marker, byte),
                (_, error) => panic!("unexpected marker error: {error:?}"),
            }
            let node = report.tree.find_by_path("marker").unwrap();
            assert_eq!(node.value_info().map(|entry| entry.status), expected);
            assert_eq!(node.meaning.as_deref(), Some(label));
        }
    }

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
