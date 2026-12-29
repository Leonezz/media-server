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

    // st(v) is one element, including the NUL. D.9 prefix indications
    // cannot stop in the middle of the string.
    pub(super) fn read(self, b: &mut impl BitRead) -> WireCodecResult<Box<str>> {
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

pub(super) trait TextCursor: BitCursor {
    fn sei_text(&mut self, field: FieldSpec, text: Text) -> WireCodecResult<Box<str>>;
}

impl TextCursor for SeiReader<'_> {
    fn sei_text(&mut self, field: FieldSpec, text: Text) -> WireCodecResult<Box<str>> {
        self.byte_field(
            field,
            |b| text.read(b),
            |s, _| (SyntaxValue::Text(s.to_string().into()), None),
        )
    }
}
