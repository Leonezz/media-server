//! H.274 §§8.18.1–2 and 8.33.1–2 use byte-aligned st(v) with the
//! same length and language rules. The original UTF-8 is retained.
use crate::SeiReader;
use wire_codec::{
    BitCursor, BitRead, FieldSpec, ScopeSpec, SyntaxValue, WireCodecError, WireCodecResult,
};

const MAX_TEXT_BYTES: usize = 255;

#[derive(Clone, Copy)]
pub(super) enum Text {
    MaskLanguage,
    MaskLabel,
    RegionLanguage,
    RegionLabel,
}

impl Text {
    pub(super) fn aligned(
        self,
        b: &mut impl TextCursor,
        scope: ScopeSpec,
        zero: FieldSpec,
        field: FieldSpec,
    ) -> WireCodecResult<Box<str>> {
        let mut index = 0;
        while !b.is_byte_aligned() {
            b.scope_indexed(scope, index, |b| {
                b.try_map_bit(zero, |v| {
                    (!v).then_some(())
                        .ok_or(WireCodecError::InvalidData(match self {
                            Self::MaskLanguage | Self::MaskLabel => "nonzero OMI alignment bit",
                            Self::RegionLanguage | Self::RegionLabel => "nonzero AR alignment bit",
                        }))
                })
            })?;
            index += 1;
        }
        b.sei_text(field, self)
    }
}

impl TextField for Text {
    type Value = Box<str>;

    fn retained(value: &Self::Value) -> Option<&str> {
        Some(value)
    }

    fn read(self, b: &mut impl BitRead) -> WireCodecResult<Self::Value> {
        let mut bytes = [0; MAX_TEXT_BYTES];
        for len in 0..=MAX_TEXT_BYTES {
            let byte = b.read_u8(8)?;
            if byte == 0 {
                let value = std::str::from_utf8(&bytes[..len]).map_err(|_| {
                    WireCodecError::InvalidData(match self {
                        Self::MaskLanguage | Self::MaskLabel => "invalid UTF-8 in OMI text",
                        Self::RegionLanguage | Self::RegionLabel => "invalid UTF-8 in AR text",
                    })
                })?;
                if matches!(self, Self::MaskLanguage | Self::RegionLanguage)
                    && !wire_codec::language::is_well_formed(value)
                {
                    return Err(WireCodecError::InvalidData(match self {
                        Self::MaskLanguage => "invalid OMI language tag",
                        _ => "invalid AR language tag",
                    }));
                }
                return Ok(value.into());
            }
            *bytes
                .get_mut(len)
                .ok_or(WireCodecError::InvalidData(match self {
                    Self::MaskLanguage | Self::MaskLabel => "OMI text exceeds 255 bytes",
                    Self::RegionLanguage | Self::RegionLabel => "AR text exceeds 255 bytes",
                }))? = byte;
        }
        unreachable!()
    }
}

// st(v) is one element, including the NUL. D.9 prefix indications
// cannot stop in the middle of a string, even after detail omission.
pub(super) trait TextField {
    type Value;
    fn read(self, b: &mut impl BitRead) -> WireCodecResult<Self::Value>;
    fn retained(value: &Self::Value) -> Option<&str>;
}

pub(super) trait TextCursor: BitCursor {
    fn sei_text<T: TextField>(&mut self, field: FieldSpec, text: T) -> WireCodecResult<T::Value>;
}

impl TextCursor for SeiReader<'_> {
    fn sei_text<T: TextField>(&mut self, field: FieldSpec, text: T) -> WireCodecResult<T::Value> {
        self.byte_field(
            field,
            |b| text.read(b),
            |s, span| {
                if let Some(text) = T::retained(s) {
                    (SyntaxValue::Text(text.to_owned().into()), None)
                } else {
                    (
                        SyntaxValue::BytesRange {
                            start: span.start.byte,
                            len: span.byte_range().len() as u32,
                        },
                        Some("UTF-8 validated, text omitted by detail budget".into()),
                    )
                }
            },
        )
    }
}

// H.274 §6.3 st(v). The length of TDI and IFM strings is not limited by
// their syntax. Continue validation after the retention budget runs out.
pub(super) fn utf8(
    b: &mut impl BitRead,
    limit: Option<usize>,
    error: &'static str,
    observe: impl FnMut(&str),
) -> WireCodecResult<Option<Box<str>>> {
    utf8_bounded(b, limit, None, error, observe)
}

// A syntax limit is independent of the optional retention budget. It
// includes the NUL. Never borrow that terminator from another syntax region.
pub(super) fn utf8_bounded(
    b: &mut impl BitRead,
    limit: Option<usize>,
    mut region: Option<usize>,
    error: &'static str,
    mut observe: impl FnMut(&str),
) -> WireCodecResult<Option<Box<str>>> {
    let mut output = limit.map(|_| String::new());
    let mut bytes = [0; 256];
    let mut n = 0;
    loop {
        if let Some(left) = region.as_mut() {
            *left = left.checked_sub(1).ok_or(WireCodecError::InvalidData(
                "st(v) exceeds its syntax region",
            ))?;
        }
        let byte = b.read_u8(8)?;
        if byte != 0 {
            bytes[n] = byte;
            n += 1;
            if n < bytes.len() {
                continue;
            }
        }
        let valid = match std::str::from_utf8(&bytes[..n]) {
            Ok(s) => s,
            Err(error) if byte != 0 && error.error_len().is_none() => {
                // Up to three octets of one code point continue in the next chunk.
                std::str::from_utf8(&bytes[..error.valid_up_to()]).expect("validated prefix")
            }
            Err(_) => return Err(WireCodecError::InvalidData(error)),
        };
        observe(valid);
        if let (Some(text), Some(limit)) = (&mut output, limit) {
            if text.len() + valid.len() <= limit {
                text.push_str(valid);
            } else {
                output = None;
            }
        }
        if byte == 0 {
            return Ok(output.map(String::into_boxed_str));
        }
        let end = valid.len();
        bytes.copy_within(end..n, 0);
        n -= end;
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) enum Uri {
    Retained(Box<str>),
    Omitted(u32),
}

impl std::fmt::Debug for Uri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retained(value) => f.debug_tuple("Retained").field(&value.len()).finish(),
            Self::Omitted(len) => f.debug_tuple("Omitted").field(len).finish(),
        }
    }
}

pub(super) struct ReadUri {
    pub(super) budget: usize,
    pub(super) applicable: bool,
    pub(super) invalid_utf8: &'static str,
    pub(super) invalid_uri: &'static str,
}

impl TextField for ReadUri {
    type Value = Uri;
    fn retained(value: &Uri) -> Option<&str> {
        match value {
            Uri::Retained(s) => Some(s),
            Uri::Omitted(_) => None,
        }
    }
    fn read(self, b: &mut impl BitRead) -> WireCodecResult<Uri> {
        let mut validator = wire_codec::uri::UriValidator::new();
        let mut valid = true;
        let mut len = 0u32;
        let text = utf8(b, Some(self.budget), self.invalid_utf8, |s| {
            len += s.len() as u32;
            if self.applicable && valid {
                valid = s.bytes().all(|byte| validator.push(byte));
            }
        })?;
        if self.applicable && !(valid && validator.finish()) {
            return Err(WireCodecError::InvalidData(self.invalid_uri));
        }
        Ok(text.map_or(Uri::Omitted(len), Uri::Retained))
    }
}
