//! @see: [Action Message Format -- AMF 3](https://rtmp.veriskope.com/pdf/amf3-file-format-spec.pdf)
use core::time;

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecodeWith, WireSchema};

mod reader;
mod reader_test;
mod writer;
mod writer_test;

use crate::errors::AmfResult;

pub use self::reader::Amf3DecodeContext;

/// @see: 3.1 Overview
mod amf3_marker {
    pub const UNDEFINED: u8 = 0x00;
    pub const NULL: u8 = 0x01;
    pub const FALSE: u8 = 0x02;
    pub const TRUE: u8 = 0x03;
    pub const INTEGER: u8 = 0x04;
    pub const DOUBLE: u8 = 0x05;
    pub const STRING: u8 = 0x06;
    pub const XML_DOCUMENT: u8 = 0x07;
    pub const DATE: u8 = 0x08;
    pub const ARRAY: u8 = 0x09;
    pub const OBJECT: u8 = 0x0A;
    pub const XML: u8 = 0x0B;
    pub const BYTE_ARRAY: u8 = 0x0C;
    pub const VECTOR_INT: u8 = 0x0D;
    pub const VECTOR_UINT: u8 = 0x0E;
    pub const VECTOR_DOUBLE: u8 = 0x0F;
    pub const VECTOR_OBJECT: u8 = 0x10;
    pub const DICTIONARY: u8 = 0x11;
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "amf3_value", spec = media_standards::AMF3, syntax = "3")]
#[wire_transient(
    marker,
    hex,
    doc = "Leading AMF 3 type marker byte (0x00..=0x11) selecting the value representation that follows."
)]
#[wire_transient(
    u29,
    doc = "AMF 3 variable-length 1-to-4-byte U29 integer encoding signed 29-bit integers or inline-vs-reference headers (low bit 0 = reference, 1 = inline)."
)]
#[wire_transient(
    double,
    doc = "IEEE 754 big-endian 64-bit floating-point payload for an AMF 3 Double value."
)]
#[wire_transient(
    string,
    doc = "UTF-8 bytes of an inline AMF 3 String, XML, XMLDocument, trait class name, or property key whose byte length comes from its U29 header."
)]
#[wire_transient(
    date_timestamp,
    doc = "IEEE 754 big-endian 64-bit float milliseconds since the Unix epoch for an inline AMF 3 Date value."
)]
#[wire_transient(
    byte_array,
    doc = "Raw binary payload bytes of an inline AMF 3 ByteArray whose length is encoded in its U29 header."
)]
#[wire_transient(
    is_fixed,
    doc = "1-byte flag in an AMF 3 Vector header indicating whether the vector has fixed length (nonzero) or variable length (0)."
)]
#[wire_transient(
    is_weak,
    doc = "1-byte flag in an AMF 3 Dictionary header indicating weak-key references (1) versus strong keys (0)."
)]
#[wire_transient(
    entry_val,
    doc = "Fixed-width big-endian numeric element (i32, u32, or f64) within an AMF 3 typed Vector."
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
