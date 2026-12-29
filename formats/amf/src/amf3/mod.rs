//! @see: [Action Message Format -- AMF 3](https://rtmp.veriskope.com/pdf/amf3-file-format-spec.pdf)
use core::time;

use bytes::Buf;
use wire_codec::{ByteReader, WireDecodeWith, WireSchema};

mod reader;
mod reader_test;
mod writer;
mod writer_test;

use crate::errors::AmfResult;

pub use self::reader::Amf3DecodeContext;

mod amf3_marker {
    amf_markers! {
        "amf3.marker", media_standards::AMF3, "3.1",
        [
            (UNDEFINED = 0x00, Assigned, "Undefined", "The undefined value with no payload."),
            (NULL = 0x01, Assigned, "Null", "The null value with no payload."),
            (FALSE = 0x02, Assigned, "False", "Boolean false with no payload."),
            (TRUE = 0x03, Assigned, "True", "Boolean true with no payload."),
            (INTEGER = 0x04, Assigned, "Integer", "A signed 29-bit integer encoded as U29."),
            (DOUBLE = 0x05, Assigned, "Double", "An IEEE 754 double-precision number."),
            (STRING = 0x06, Assigned, "String", "Inline UTF-8 text or a string reference."),
            (XML_DOCUMENT = 0x07, Assigned, "XML document", "A legacy XMLDocument value or object reference."),
            (DATE = 0x08, Assigned, "Date", "UTC milliseconds or an object reference."),
            (ARRAY = 0x09, Assigned, "Array", "Associative and dense entries or an object reference."),
            (OBJECT = 0x0a, Assigned, "Object", "An object with inline or referenced traits, or an object reference."),
            (XML = 0x0b, Assigned, "XML", "An ActionScript XML value or object reference."),
            (BYTE_ARRAY = 0x0c, Assigned, "ByteArray", "A sequence of bytes or an object reference."),
            (VECTOR_INT = 0x0d, Assigned, "Vector<int>", "A vector of signed 32-bit integers or an object reference."),
            (VECTOR_UINT = 0x0e, Assigned, "Vector<uint>", "A vector of unsigned 32-bit integers or an object reference."),
            (VECTOR_DOUBLE = 0x0f, Assigned, "Vector<double>", "A vector of double-precision numbers or an object reference."),
            (VECTOR_OBJECT = 0x10, Assigned, "Vector<object>", "A vector with a declared element type or an object reference."),
            (DICTIONARY = 0x11, Assigned, "Dictionary", "Key and value pairs with optional weak keys, or an object reference."),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "amf3_value", spec = media_standards::AMF3, syntax = "3")]
#[wire_transient(
    marker,
    hex,
    values = amf3_marker::Marker,
    doc = "Leading AMF 3 type marker byte (0x00..=0x11) selecting the value representation that follows."
)]
#[wire_transient(
    u29,
    domain = Contextual,
    doc = "A byte of a 1-to-4-byte U29. The value marker and position select a signed integer or a header encoding a reference, inline length, count or object traits."
)]
#[wire_transient(
    double,
    domain = Numeric,
    doc = "IEEE 754 big-endian 64-bit floating-point payload for an AMF 3 Double value."
)]
#[wire_transient(
    string,
    domain = Text,
    doc = "UTF-8 bytes of an inline AMF 3 String, XML, XMLDocument, trait class name, or property key whose byte length comes from its U29 header."
)]
#[wire_transient(
    date_timestamp,
    domain = Numeric,
    unit = "ms",
    doc = "IEEE 754 big-endian 64-bit float milliseconds since the Unix epoch for an inline AMF 3 Date value."
)]
#[wire_transient(
    byte_array,
    domain = Bytes,
    doc = "Raw binary payload bytes of an inline AMF 3 ByteArray whose length is encoded in its U29 header."
)]
#[wire_transient(
    is_fixed,
    domain = Flag,
    doc = "AMF 3 Vector length flag (1 = fixed, 0 = variable)."
)]
#[wire_transient(
    is_weak,
    domain = Flag,
    doc = "1-byte flag in an AMF 3 Dictionary header indicating weak-key references (1) versus strong keys (0)."
)]
#[wire_transient(
    entry_val,
    domain = Numeric,
    doc = "Big-endian numeric element encoded as i32, u32 or f64 according to the AMF 3 Vector marker."
)]
#[wire_scope(
    entry,
    doc = "Indexed nested AMF 3 value scope for array elements, object property values, vector objects, or alternating dictionary key/value slots."
)]
pub enum Value {
    /// @see: 3.2 undefined Type
    Undefined,
    /// @see: 3.3 null Type
    Null,
    /// @see: 3.4 false Type, 3.5 true type
    Boolean(bool),
    /// @see: 3.6 integer type
    Integer(i32),
    /// @see: 3.7 double type
    Double(f64),
    /// @see: 3.8 String type
    String(String),
    /// @see: 3.9 XMLDocument type
    XMLDocument(String),
    /// @see: 3.10 Date type
    Date {
        millis_timestamp: time::Duration,
    },
    /// @see: 3.11 Array type
    Array {
        assoc_entries: Vec<(String, Value)>,
        dense_entries: Vec<Value>,
    },
    /// @see: 3.12 Object type
    Object {
        name: Option<String>,
        sealed_fields_count: usize,
        entries: Vec<(String, Value)>,
    },
    /// @see: 3.13 XML type
    XML(String),
    /// @see: 3.14 ByteArray type
    ByteArray(Vec<u8>),
    /// @see: 3.15 Vector Type
    I32Vector {
        is_fixed: bool,
        entries: Vec<i32>,
    },
    U32Vector {
        is_fixed: bool,
        entries: Vec<u32>,
    },
    DoubleVector {
        is_fixed: bool,
        entries: Vec<f64>,
    },
    ObjectVector {
        is_fixed: bool,
        class_name: Option<String>,
        entries: Vec<Value>,
    },

    /// @see: 3.16 Dictionary Type
    Dictionary {
        is_weak: bool,
        entries: Vec<(Value, Value)>,
    },
}

#[derive(Debug, Clone)]
pub struct Amf3Trait {
    class_name: Option<String>,
    is_dynamic: bool,
    fields: Vec<String>,
}

impl Value {
    pub fn read_all<B: Buf + Clone>(reader: &mut ByteReader<B>) -> AmfResult<Vec<Self>> {
        let mut ctx = Amf3DecodeContext::default();
        let mut result = Vec::new();
        while reader.has_remaining() {
            let forked = reader.fork();
            match Self::decode_with(reader, &mut ctx) {
                Ok(value) => result.push(value),
                Err(_) => {
                    *reader = forked;
                    break;
                }
            }
        }
        Ok(result)
    }

    pub fn try_as_str(&self) -> Option<&str> {
        match *self {
            Value::String(ref str) => Some(str),
            Value::XMLDocument(ref str) => Some(str),
            Value::XML(ref str) => Some(str),
            _ => None,
        }
    }

    pub fn try_as_f64(&self) -> Option<f64> {
        match *self {
            Value::Integer(v) => Some(v as f64),
            Value::Double(v) => Some(v),
            _ => None,
        }
    }

    pub fn try_as_bool(&self) -> Option<bool> {
        match *self {
            Value::Boolean(v) => Some(v),
            _ => None,
        }
    }

    pub fn try_into_values(self) -> Result<Box<dyn Iterator<Item = Value>>, Self> {
        match self {
            Value::Array { dense_entries, .. } => Ok(Box::new(dense_entries.into_iter())),
            Value::I32Vector { entries, .. } => {
                Ok(Box::new(entries.into_iter().map(Value::Integer)))
            }
            Value::U32Vector { entries, .. } => Ok(Box::new(
                entries.into_iter().map(|v| Value::Double(v as f64)),
            )),
            Value::DoubleVector { entries, .. } => {
                Ok(Box::new(entries.into_iter().map(Value::Double)))
            }
            Value::ObjectVector { entries, .. } => Ok(Box::new(entries.into_iter())),
            _ => Err(self),
        }
    }

    pub fn try_into_pairs(self) -> Result<Box<dyn Iterator<Item = (String, Value)>>, Self> {
        match self {
            Value::Array { assoc_entries, .. } => Ok(Box::new(assoc_entries.into_iter())),
            Value::Object { entries, .. } => Ok(Box::new(entries.into_iter())),
            _ => Err(self),
        }
    }
}

/// Makes a `String` value.
pub fn string<T>(t: T) -> Value
where
    String: From<T>,
{
    Value::String(From::from(t))
}

/// Makes a `Number` value.
pub fn number<T>(t: T) -> Value
where
    f64: From<T>,
{
    Value::Double(From::from(t))
}

/// Makes a `Bool` value.
pub fn bool<T>(t: T) -> Value
where
    bool: From<T>,
{
    Value::Boolean(From::from(t))
}
/// Makes an anonymous `Object` value.
pub fn object<I, K>(entries: I) -> Value
where
    I: Iterator<Item = (K, Value)>,
    String: From<K>,
{
    Value::Object {
        name: None,
        sealed_fields_count: 0,
        entries: entries.map(|(k, v)| (From::from(k), v)).collect(),
    }
}
