//!@see: [Action Message Format -- AMF 0](https://rtmp.veriskope.com/pdf/amf0-file-format-specification.pdf).

use core::time;

use bytes::Buf;
use wire_codec::{ByteReader, WireDecodeWith, WireSchema};

pub use self::reader::Amf0DecodeContext;
use crate::amf3;
use crate::errors::AmfResult;

mod reader;
mod writer;

mod amf0_marker {
    amf_markers! {
        "amf0.marker", media_standards::AMF0, "2.1",
        [
            (NUMBER = 0x00, Assigned, "Number", "An IEEE 754 double-precision number."),
            (BOOLEAN = 0x01, Assigned, "Boolean", "A Boolean encoded in the following byte."),
            (STRING = 0x02, Assigned, "String", "UTF-8 text with a 16-bit byte length."),
            (OBJECT = 0x03, Assigned, "Object", "An anonymous object with named properties."),
            (MOVIECLIP = 0x04, Reserved, "Movie clip", "Reserved for the MovieClip type."),
            (NULL = 0x05, Assigned, "Null", "The null value with no payload."),
            (UNDEFINED = 0x06, Assigned, "Undefined", "The undefined value with no payload."),
            (REFERENCE = 0x07, Assigned, "Reference", "A 16-bit index of an earlier complex object."),
            (ECMA_ARRAY = 0x08, Assigned, "ECMA array", "An associative array of named properties."),
            (OBJECT_END = 0x09, Assigned, "Object end", "Ends a property list after an empty name."),
            (STRICT_ARRAY = 0x0a, Assigned, "Strict array", "A counted sequence of AMF 0 values."),
            (DATE = 0x0b, Assigned, "Date", "UTC milliseconds followed by a reserved offset."),
            (LONG_STRING = 0x0c, Assigned, "Long string", "UTF-8 text with a 32-bit byte length."),
            (UNSUPPORTED = 0x0d, Assigned, "Unsupported", "A placeholder for an unserializable value."),
            (RECORDSET = 0x0e, Reserved, "Record set", "Reserved for the RecordSet type."),
            (XML_DOCUMENT = 0x0f, Assigned, "XML document", "An XML document encoded as a long string."),
            (TYPED_OBJECT = 0x10, Assigned, "Typed object", "A class name followed by named properties."),
            (AVMPLUS_OBJECT = 0x11, Assigned, "AVM+ object", "The next value uses AMF 3 encoding."),
        ]
    }
}

#[derive(Debug, Clone, PartialEq, WireSchema)]
#[wire(name = "amf0_value", spec = media_standards::AMF0, syntax = "2")]
#[wire_transient(
    marker,
    hex,
    values = amf0_marker::Marker,
    doc = "Leading AMF 0 type marker byte (0x00..=0x11) selecting the payload encoding that follows."
)]
#[wire_transient(
    number,
    domain = Numeric,
    doc = "IEEE 754 big-endian 64-bit floating-point payload for an AMF 0 Number value."
)]
#[wire_transient(
    boolean,
    domain = Flag,
    doc = "1-byte AMF 0 Boolean payload where 0 is false and any nonzero value is true."
)]
#[wire_transient(
    length,
    quantity = PayloadBytes,
    doc = "UTF-8 byte length encoded as a big-endian u16 for strings and typed object class names or a u32 for long strings and XML documents."
)]
#[wire_transient(
    string,
    domain = Text,
    doc = "UTF-8 text bytes for AMF 0 String, Long String, or XML Document bounded by the preceding length."
)]
#[wire_transient(
    key_length,
    quantity = PayloadBytes,
    doc = "Big-endian 16-bit byte length of this AMF 0 property name. A zero length alone can also introduce an empty key."
)]
#[wire_transient(
    key,
    domain = Text,
    doc = "UTF-8 property name bytes for an AMF 0 Object, Typed Object, or ECMA Array entry."
)]
#[wire_transient(
    object_end,
    domain = Fixed,
    hex,
    doc = "3-byte object terminator sequence (0x00 0x00 0x09) closing an AMF 0 Object, Typed Object, or ECMA Array property list."
)]
#[wire_transient(
    reference_index,
    domain = Numeric,
    doc = "Big-endian 16-bit zero-based index into the AMF 0 object reference table for an already-decoded complex value."
)]
#[wire_transient(
    ecma_count,
    domain = Numeric,
    doc = "Big-endian 32-bit approximate entry count hint preceding an AMF 0 ECMA Array's object-end-terminated property list."
)]
#[wire_transient(
    array_count,
    domain = Numeric,
    doc = "Big-endian 32-bit exact element count for an AMF 0 Strict Array."
)]
#[wire_transient(
    date_timestamp,
    domain = Numeric,
    unit = "ms",
    doc = "IEEE 754 big-endian 64-bit float milliseconds since the Unix epoch for an AMF 0 Date value."
)]
#[wire_transient(
    time_zone,
    domain = Reserved,
    doc = "Reserved signed 16-bit offset. It should be zero and does not modify the UTC date."
)]
#[wire_transient(
    class_name,
    domain = Text,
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
    Reference {
        index: u16,
    },
    /// @see: 2.10 ECMA Array Type
    ECMAArray(Vec<(String, Value)>),
    /// @see: 2.11 Object End Type
    ObjectEnd,
    /// @see: 2.12 Strict Array Type
    StrictArray(Vec<Value>),
    // @see: 2.13 Date Type
    Date {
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
