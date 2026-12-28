//! Little-endian Vorbis comments shared by RFC 7845 §5.2 and RFC 9639
//! §8.6. The enclosing codec owns its signature, suffix and field semantics.
use crate::{
    ByteCursor, ByteWriter, FieldSpec, TextCursor, TextInspect, WireCodecError, WireCodecResult,
};
use std::fmt;

const MAX_COMMENTS: usize = 4_096;

#[derive(Debug, thiserror::Error, Clone, Copy, PartialEq, Eq)]
pub enum CommentIssue {
    #[error("empty field name")]
    EmptyField,
    #[error("field name must be printable ASCII excluding '='")]
    InvalidField,
    #[error("missing '=' delimiter")]
    MissingDelimiter,
}

/// The original Vorbis alphabet ends at '}'. FLAC also admits '~'.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameAlphabet {
    Vorbis,
    Flac,
}

impl NameAlphabet {
    pub fn validate(self, name: &str) -> Result<(), CommentIssue> {
        let last = match self {
            Self::Vorbis => b'}',
            Self::Flac => b'~',
        };
        if name.is_empty() {
            return Err(CommentIssue::EmptyField);
        }
        if !name
            .bytes()
            .all(|b| (b' '..=last).contains(&b) && b != b'=')
        {
            return Err(CommentIssue::InvalidField);
        }
        Ok(())
    }

    /// Record the name and first delimiter. Leave the exact value slice
    /// for the caller to interpret with its codec-specific schema.
    pub fn read_name<'a, E: fmt::Display>(
        self,
        c: &mut impl TextCursor<'a>,
        field: FieldSpec,
        delimiter: FieldSpec,
        error: impl Fn(usize, CommentIssue) -> E,
    ) -> Result<(&'a str, &'a str), E> {
        let input = c.remaining_str();
        let (name, value) = input
            .split_once('=')
            .unwrap_or((input, &input[input.len()..]));
        c.try_map_str(field, name, |s| {
            self.validate(s).map_err(|e| error(s.len(), e))
        })?;
        let separator = &input[name.len()..input.len() - value.len()];
        c.try_map_str(delimiter, separator, |s| {
            if s.is_empty() {
                return Err(error(input.len(), CommentIssue::MissingDelimiter));
            }
            Ok(())
        })?;
        Ok((name, value))
    }
}

/// Field handles supplied by the enclosing codec preserve its native paths
/// and specification references in the shared reader.
pub struct CommentFields {
    pub vendor_length: FieldSpec,
    pub vendor: FieldSpec,
    pub count: FieldSpec,
    pub entries: crate::ScopeSpec,
    pub length: FieldSpec,
    pub data: FieldSpec,
}

#[derive(Clone, Copy, Debug)]
pub enum CommentLocation {
    Vendor {
        bytes: usize,
    },
    /// Offset of the length word, relative to the vendor length word.
    Entry {
        index: usize,
        length_offset: usize,
    },
}

fn checked_count(count: usize) -> WireCodecResult<u32> {
    if count > MAX_COMMENTS {
        return Err(WireCodecError::LengthOverflow {
            value: count,
            max: MAX_COMMENTS,
        });
    }
    Ok(count as u32)
}

impl CommentFields {
    pub fn read<T: TextInspect>(
        &self,
        c: &mut impl ByteCursor,
        context: impl Fn(CommentLocation, T::Error) -> T::Error,
    ) -> Result<(String, Vec<T>), T::Error>
    where
        T::Error: From<WireCodecError>,
    {
        let start = c.remaining();
        let bytes = c.u32_le(self.vendor_length)? as usize;
        let vendor = c
            .try_map_bytes(self.vendor, bytes, |raw| {
                std::str::from_utf8(&raw)
                    .map(str::to_owned)
                    .map_err(WireCodecError::InvalidUtf8)
            })
            .map_err(|e| context(CommentLocation::Vendor { bytes }, e.into()))?;
        let count = c.try_map_u32_le(self.count, |v| checked_count(v as usize))?;
        // A missing length word must still be reported on its own field.
        let mut comments =
            Vec::with_capacity((count as usize).min(c.remaining() / size_of::<u32>()));
        for i in 0..count {
            let length_offset = start - c.remaining();
            let comment = c
                .scope_indexed(self.entries, i, |cc| {
                    let len = cc.u32_le(self.length)? as usize;
                    cc.text::<T>(self.data, len)
                })
                .map_err(|e| {
                    context(
                        CommentLocation::Entry {
                            index: i as usize,
                            length_offset,
                        },
                        e,
                    )
                })?;
            comments.push(comment);
        }
        Ok((vendor, comments))
    }
}

// The equals sign is part of the length on the wire. Use the same
// length diagnostic for an oversized component and an oversized pair.
fn field_length(name: usize, value: usize) -> WireCodecResult<u32> {
    let bytes = name
        .checked_add(1)
        .and_then(|n| n.checked_add(value))
        .ok_or(WireCodecError::LengthOverflow {
            value: usize::MAX,
            max: u32::MAX as usize,
        })?;
    length(bytes)
}

fn length(n: usize) -> WireCodecResult<u32> {
    u32::try_from(n).map_err(|_| WireCodecError::LengthOverflow {
        value: n,
        max: u32::MAX as usize,
    })
}

/// Emit the vendor and count together after checking both lengths.
pub fn write_header(w: &mut ByteWriter<'_>, vendor: &str, count: usize) -> WireCodecResult<()> {
    let count = checked_count(count)?;
    let len = length(vendor.len())?;
    w.write_u32_le(len);
    w.write_slice(vendor.as_bytes());
    w.write_u32_le(count);
    Ok(())
}

impl NameAlphabet {
    /// Validate a single pair before committing its length word.
    pub fn write_field<E: From<WireCodecError>>(
        self,
        w: &mut ByteWriter<'_>,
        name: &str,
        value: &str,
        error: impl FnOnce(usize, CommentIssue) -> E,
    ) -> Result<(), E> {
        self.validate(name).map_err(|e| error(name.len(), e))?;
        let len = field_length(name.len(), value.len())?;
        w.write_u32_le(len);
        w.write_slice(name.as_bytes());
        w.write_u8(b'=');
        w.write_slice(value.as_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;

    #[test]
    fn field_length_counts_the_delimiter_and_preserves_overflow_diagnostics() {
        let half = (u32::MAX / 2) as usize;
        assert_eq!(field_length(half, half).unwrap(), u32::MAX);
        for (name, value) in [(half, half + 1), (1, u32::MAX as usize), (usize::MAX, 1)] {
            assert!(
                matches!(field_length(name,value), Err(WireCodecError::LengthOverflow{value:actual,max}) if max==u32::MAX as usize && actual==name.saturating_add(1).saturating_add(value))
            );
        }
    }

    #[test]
    fn names_follow_the_container_alphabet_and_checked_writes_are_atomic() {
        for byte in 0..=127u8 {
            let name = char::from(byte).to_string();
            for (alphabet, last) in [(NameAlphabet::Vorbis, 0x7d), (NameAlphabet::Flac, 0x7e)] {
                assert_eq!(
                    alphabet.validate(&name).is_ok(),
                    (0x20..=last).contains(&byte) && byte != b'='
                );
            }
        }
        let mut dst = BytesMut::from(&b"prefix"[..]);
        let mut writer = ByteWriter::new(&mut dst);
        assert!(write_header(&mut writer, "v", MAX_COMMENTS + 1).is_err());
        assert!(
            NameAlphabet::Vorbis
                .write_field(&mut writer, "~", "private", |_, _| {
                    WireCodecError::InvalidData("name")
                })
                .is_err()
        );
        assert_eq!(&dst[..], b"prefix");
        let mut writer = ByteWriter::new(&mut dst);
        write_header(&mut writer, "v", 1).unwrap();
        NameAlphabet::Flac
            .write_field(&mut writer, "~", "=", |_, _| {
                WireCodecError::InvalidData("name")
            })
            .unwrap();
        assert_eq!(&dst[6..], b"\x01\0\0\0v\x01\0\0\0\x03\0\0\0~==");
    }
}
