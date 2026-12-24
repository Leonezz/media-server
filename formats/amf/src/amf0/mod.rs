//!@see: [Action Message Format -- AMF 0](https://rtmp.veriskope.com/pdf/amf0-file-format-specification.pdf).

use core::time;

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecodeWith, WireSchema};

pub use self::reader::Amf0DecodeContext;
use crate::amf3;
use crate::errors::AmfResult;

mod reader;
mod writer;

/// @see: 2.1 Types Overview
mod amf0_marker {
    pub const NUMBER: u8 = 0x00;
    pub const BOOLEAN: u8 = 0x01;
    pub const STRING: u8 = 0x02;
    pub const OBJECT: u8 = 0x03;
    pub const MOVIECLIP: u8 = 0x04; // reserved, not supported
    pub const NULL: u8 = 0x05;
    pub const UNDEFINED: u8 = 0x06;
    pub const REFERENCE: u8 = 0x07;
    pub const ECMA_ARRAY: u8 = 0x08;
    pub const OBJECT_END: u8 = 0x09;
    pub const STRICT_ARRAY: u8 = 0x0a;
    pub const DATE: u8 = 0x0b;
    pub const LONG_STRING: u8 = 0x0c;
    pub const UNSUPPORTED: u8 = 0x0d;
    pub const RECORDSET: u8 = 0x0e; // reserved, not supported
    pub const XML_DOCUMENT: u8 = 0x0f;
    pub const TYPED_OBJECT: u8 = 0x10;
    pub const AVMPLUS_OBJECT: u8 = 0x11;
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "amf0_value", spec = media_standards::AMF0, syntax = "2")]
#[wire_transient(
    marker,
    hex,
    doc = "Leading AMF 0 type marker byte (0x00..=0x11) selecting the payload encoding that follows."
)]
#[wire_transient(
    number,
    doc = "IEEE 754 big-endian 64-bit floating-point payload for an AMF 0 Number value."
)]
#[wire_transient(
    boolean,
    doc = "1-byte AMF 0 Boolean payload where 0 is false and any nonzero value is true."
)]
#[wire_transient(
    length,
    doc = "UTF-8 byte length encoded as a big-endian u16 for strings and typed object class names or a u32 for long strings and XML documents."
)]
#[wire_transient(
    string,
    doc = "UTF-8 text bytes for AMF 0 String, Long String, or XML Document bounded by the preceding length."
)]
#[wire_transient(
    key_length,
    doc = "Big-endian 16-bit byte length of this AMF 0 property name. A zero length alone can also introduce an empty key."
)]
#[wire_transient(
    key,
    doc = "UTF-8 property name bytes for an AMF 0 Object, Typed Object, or ECMA Array entry."
)]
#[wire_transient(
    object_end,
    hex,
    doc = "3-byte object terminator sequence (0x00 0x00 0x09) closing an AMF 0 Object, Typed Object, or ECMA Array property list."
)]
#[wire_transient(
    reference_index,
    doc = "Big-endian 16-bit zero-based index into the AMF 0 object reference table for an already-decoded complex value."
)]
#[wire_transient(
    ecma_count,
    doc = "Big-endian 32-bit approximate entry count hint preceding an AMF 0 ECMA Array's object-end-terminated property list."
)]
#[wire_transient(
    array_count,
    doc = "Big-endian 32-bit exact element count for an AMF 0 Strict Array."
)]
#[wire_transient(
    date_timestamp,
    doc = "IEEE 754 big-endian 64-bit float milliseconds since the Unix epoch for an AMF 0 Date value."
)]
#[wire_transient(
    time_zone,
    doc = "Reserved signed 16-bit time-zone field following an AMF 0 date. YAMS requires zero."
)]
#[wire_transient(
    class_name,
    doc = "UTF-8 class name string for an AMF 0 Typed Object whose byte length is given by the preceding u16 length."
)]
#[wire_scope(
    property,
    doc = "Indexed key-value property entry within an AMF 0 Object, Typed Object, or ECMA Array containing key_length, key, and nested value."
)]
#[wire_scope(
    entry,
    doc = "Indexed element scope within an AMF 0 Strict Array (0..array_count) holding a nested AMF 0 value."
)]
#[wire_scope(
    avmplus,
    doc = "Nested AMF 3 value decoded after an AMF 0 AVM+ Object marker (0x11) switches the wire encoding to AMF 3."
)]
pub enum Value {
    /// @see: 2.2 Number Type
    Number(f64),
    /// @see: 2.3 Boolean Type
    Boolean(bool),
    /// @see: 2.4 String Type
    /// @see: 2.14 Long String Type
    String(String),
    /// @see: 2.5 Object Type, 2.18 Typed Object Type
    Object {
        name: Option<String>,
        entries: Vec<(String, Value)>,
    },
    /// @see: 2.7 null Type
    Null,
    /// @see: 2.8 undefined Type
    Undefined,
    /// @see: 2.9 Reference Type
    Reference { index: u16 },
    /// @see: 2.10 ECMA Array Type
    ECMAArray(Vec<(String, Value)>),
    /// @see: 2.11 Object End Type
    ObjectEnd,
    /// @see: 2.12 Strict Array Type
    StrictArray(Vec<Value>),
    // @see: 2.13 Date Type
    Date {
        ///NOTE - this is reserved, should always be 0x0000, otherwise it will be unexpected
        time_zone: i16,
        millis_timestamp: time::Duration,
    },
    /// @see: 2.17 XML Document Type
    XMLDocument(String),
    /// @see: 3.1 AVM+ Type Marker
    AVMPlus(amf3::Value),
}

impl Value {
    pub fn read_all<B: Buf + Clone>(reader: &mut ByteReader<B>) -> AmfResult<Vec<Self>> {
        let mut ctx = Amf0DecodeContext::default();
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
            Value::AVMPlus(ref v) => v.try_as_str(),
            _ => None,
        }
    }

    pub fn try_as_f64(&self) -> Option<f64> {
        match *self {
            Value::Number(v) => Some(v),
            Value::AVMPlus(ref v) => v.try_as_f64(),
            _ => None,
        }
    }

    pub fn try_as_bool(&self) -> Option<bool> {
        match *self {
            Value::Boolean(v) => Some(v),
            _ => None,
        }
    }

    pub fn try_into_values(self) -> Result<Box<dyn Iterator<Item = super::Value>>, Self> {
        match self {
            Value::StrictArray(arr) => Ok(Box::new(arr.into_iter().map(super::Value::AMF0Value))),
            Value::AVMPlus(v) => v
                .try_into_values()
                .map(|iter| iter.map(super::Value::AMF3Value))
                .map(super::iter_boxed)
                .map_err(Value::AVMPlus),
            _ => Err(self),
        }
    }

    pub fn try_into_pairs(self) -> Result<Box<dyn Iterator<Item = (String, super::Value)>>, Self> {
        match self {
            Value::ECMAArray(arr) => Ok(Box::new(
                arr.into_iter()
                    .map(|(key, value)| (key, super::Value::AMF0Value(value))),
            )),
            Value::Object { entries, .. } => Ok(Box::new(
                entries
                    .into_iter()
                    .map(|(key, value)| (key, super::Value::AMF0Value(value))),
            )),
            Value::AVMPlus(v) => v
                .try_into_pairs()
                .map(|iter| iter.map(|(key, value)| (key, super::Value::AMF3Value(value))))
                .map(super::iter_boxed)
                .map_err(Value::AVMPlus),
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
    Value::Number(From::from(t))
}

/// Makes an anonymous `Object` value.
pub fn object<I, K>(entries: I) -> Value
where
    I: Iterator<Item = (K, Value)>,
    String: From<K>,
{
    Value::Object {
        name: None,
        entries: entries.map(|(k, v)| (From::from(k), v)).collect(),
    }
}
/// Makes a `Bool` value.
pub fn bool<T>(t: T) -> Value
where
    bool: From<T>,
{
    Value::Boolean(From::from(t))
}
/// Make a strict `Array` value.
pub fn array(entries: Vec<Value>) -> Value {
    Value::StrictArray(entries)
}
