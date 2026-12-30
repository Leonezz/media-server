//! Track processing requirements inside one RFC 6381 codecs list item.
//! MPEG w25931 K.2.3. The separate MIME parameter in K.7 has a different
//! grammar and does not identify a codec.

use std::{fmt, str::FromStr};

use wire_codec::{
    DelimitedFields, FieldSpec, InspectLabel, StructSchema, TextCursor, TextFieldError,
    TextInspect, WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficientsV4, CicpTransferCharacteristics},
};

#[cfg(feature = "av2")]
use crate::av2_codec::Av2CodecString;

const DESCRIPTOR: &str = "desc";
const CODEC: &str = "codec";
const COLOUR: &str = "colr";
const USE_CASE: &str = "usecase";
const SUBSAMPLE: &str = "subsample";
const SEPARATOR: char = '+';
const EQUALS: char = '=';

wire_codec::value_table! {
    CodecAttribute, "mp4.codec_attribute", media_standards::MPEG_W25931, "Table K.1",
    [
        (Text(CODEC), Assigned, "Codec", "A component codec identifier."),
        (Text(COLOUR), Assigned, "Colour", "Colour primaries, transfer characteristics and matrix coefficients."),
        (Text(SUBSAMPLE), Assigned, "Subsampling", "Subsampling method token."),
        (Text(USE_CASE), Assigned, "Use case", "Intended use of the coded media."),
    ]
}

/// The CICP triplet has no range flag. The sample entry supplies that
/// separate property when resolving the presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "codec_colour", spec = media_standards::MPEG_W25931, syntax = "Annex K.2.3.1", semantics = "Table K.1")]
#[wire_transient(dot, domain = Fixed, doc = "Period separating two decimal code points.")]
pub struct CodecColour {
    /// Chromaticity coordinates of the primaries.
    #[wire(
        values = wire_codec::cicp::CicpColorPrimariesV4,
        reference(spec = media_standards::H273_V4, role = semantics, clause = "8.1"),
    )]
    pub colour_primaries: CicpColorPrimaries,
    /// Opto-electronic transfer characteristics.
    #[wire(
        values = wire_codec::cicp::CicpTransferCharacteristicsV4,
        reference(spec = media_standards::H273_V4, role = semantics, clause = "8.2"),
    )]
    pub transfer_characteristics: CicpTransferCharacteristics,
    /// Matrix coefficients converting between colour representations.
    #[wire(
        values = wire_codec::cicp::CicpMatrixCoefficientsV4,
        reference(spec = media_standards::H273_V4, role = semantics, clause = "8.3"),
    )]
    pub matrix_coefficients: CicpMatrixCoefficientsV4,
}

impl CodecColour {
    /// Future assignments remain inspectable but cannot establish compatibility.
    pub fn is_defined(self) -> bool {
        !matches!(self.colour_primaries, CicpColorPrimaries::FutureReserved(_))
            && !matches!(
                self.transfer_characteristics,
                CicpTransferCharacteristics::FutureReserved(_)
            )
            && !matches!(
                self.matrix_coefficients,
                CicpMatrixCoefficientsV4::FutureReserved(_)
            )
    }
}

impl TextInspect for CodecColour {
    type Error = TextFieldError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        fn decimal<'a, T: InspectLabel + TryFrom<u8>>(
            c: &mut impl TextCursor<'a>,
            field: FieldSpec,
            token: &'a str,
        ) -> Result<T, TextFieldError> {
            let root = c.root_str();
            c.map_decimal_byte(field, token, |code| {
                T::try_from(code).map_err(|_| TextFieldError::invalid(field, root, token))
            })
        }
        let f = Self::F;
        let mut fields = DelimitedFields::new(c.remaining_str(), '.', f.dot);
        let primaries = fields.required(c);
        let colour_primaries = decimal(c, f.colour_primaries, primaries)?;
        let transfer = fields.required(c);
        let transfer_characteristics = decimal(c, f.transfer_characteristics, transfer)?;
        let matrix = fields.required(c);
        let matrix_coefficients = decimal(c, f.matrix_coefficients, matrix)?;
        fields.finish(c, f.matrix_coefficients)?;
        Ok(Self {
            colour_primaries,
            transfer_characteristics,
            matrix_coefficients,
        })
    }
}

/// The use cases defined for the descriptor extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
#[inspect(table = "mp4.codec_use_case", spec = media_standards::MPEG_W25931, clause = "Table K.1")]
pub enum CodecUseCase {
    /// Video or image with alpha.
    #[inspect(value = "valpha", label = "Alpha")]
    Alpha,
    /// Stereo pair.
    #[inspect(value = "vstereo", label = "Stereo")]
    Stereo,
    /// Stereo pair with alpha for each view.
    #[inspect(value = "valphastereo", label = "Stereo with alpha")]
    AlphaStereo,
}

/// A codec layer or stream in bitstream order.
#[derive(Clone, PartialEq, Eq)]
pub enum CodecIdentifier {
    #[cfg(feature = "av2")]
    Av2(Av2CodecString),
    /// A codec-specific identifier outside the available syntax modules.
    Other(Box<str>),
}

impl fmt::Debug for CodecIdentifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "av2")]
            Self::Av2(codec) => codec.fmt(f),
            Self::Other(value) => f
                .debug_struct("Other")
                .field("bytes", &value.len())
                .finish(),
        }
    }
}

/// One track-level declaration. Repeated codec identifiers preserve the
/// signalled layer order. A descriptor alone does not prove track support.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "codec_descriptor", spec = media_standards::MPEG_W25931, syntax = "Annex K.2.3.1", semantics = "Annex K.2.3")]
#[wire_transient(
    prefix,
    domain = Fixed,
    doc = "Literal desc FourCC and period introducing the attributes."
)]
#[wire_transient(separator, domain = Fixed, doc = "Plus sign separating adjacent attributes.")]
#[wire_scope(attribute, doc = "One processing requirement in declaration order.")]
#[wire_transient(key, values = CodecAttribute, doc = "Attribute name selecting the value syntax.")]
#[wire_transient(equals, domain = Fixed, doc = "Equals sign between name and value.")]
pub struct CodecDescriptor {
    /// Identifiers of the associated coded layers or streams.
    #[wire(domain = Structure, rename = "codec")]
    codecs: Vec<CodecIdentifier>,
    /// Colour of the texture layer.
    #[wire(domain = Structure, rename = "colr")]
    colour: Option<CodecColour>,
    /// Intended processing for the media resource.
    #[wire(rename = "usecase", values = CodecUseCase)]
    use_case: Option<CodecUseCase>,
    /// Original subsampling method token.
    #[wire(domain = Text)]
    subsample: Option<Box<str>>,
}

impl fmt::Debug for CodecDescriptor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CodecDescriptor")
            .field("codecs", &self.codecs)
            .field("colour", &self.colour)
            .field("use_case", &self.use_case)
            .field("has_subsample", &self.subsample.is_some())
            .finish()
    }
}

impl CodecDescriptor {
    /// Local parser budgets per list item, including delimiters.
    pub const MAX_BYTES: usize = 16 * 1024;
    pub const MAX_ATTRIBUTES: usize = 256;

    pub fn codecs(&self) -> &[CodecIdentifier] {
        &self.codecs
    }

    pub fn colour(&self) -> Option<CodecColour> {
        self.colour
    }

    pub fn use_case(&self) -> Option<CodecUseCase> {
        self.use_case
    }

    pub fn subsample(&self) -> Option<&str> {
        self.subsample.as_deref()
    }

    /// Identify a descriptor candidate without accepting its spelling or
    /// treating a missing codec attribute as an ordinary codec identifier.
    pub fn is_descriptor_token(token: &str) -> bool {
        token
            .split_once('.')
            .map_or(token, |(id, _)| id)
            .eq_ignore_ascii_case(DESCRIPTOR)
    }

    /// Recognize candidate AV2 declarations before choosing or validating a
    /// video representation. Malformed case and spacing cannot bypass checks.
    #[cfg(feature = "av2")]
    pub fn mentions_av2(token: &str) -> bool {
        let Some((prefix, body)) = token.split_once('.') else {
            return false;
        };
        prefix.eq_ignore_ascii_case(DESCRIPTOR)
            && body.split(SEPARATOR).any(|pair| {
                pair.split_once(EQUALS).is_some_and(|(key, value)| {
                    key.trim().eq_ignore_ascii_case(CODEC)
                        && Av2CodecString::is_av2_token(value.trim_start())
                })
            })
    }

    fn attribute<'a>(
        &mut self,
        c: &mut impl TextCursor<'a>,
        index: usize,
    ) -> Result<(), TextFieldError> {
        let f = Self::F;
        let root = c.root_str();
        let raw = c.remaining_str();
        let (key, rest) = raw.split_at(raw.find(EQUALS).unwrap_or(raw.len()));
        let (equals, value) = rest.split_at(usize::from(!rest.is_empty()));
        c.try_map_str(f.key, key, |k| {
            let available = match k {
                CODEC => true,
                COLOUR => self.colour.is_none(),
                USE_CASE => self.use_case.is_none(),
                SUBSAMPLE => self.subsample.is_none(),
                _ => false,
            };
            (index < Self::MAX_ATTRIBUTES && available)
                .then_some(())
                .ok_or_else(|| TextFieldError::invalid(f.key, root, k))
        })?;
        c.try_map_str(f.equals, equals, |eq| {
            (!eq.is_empty())
                .then_some(())
                .ok_or_else(|| TextFieldError::invalid(f.equals, root, eq))
        })?;
        match key {
            CODEC => {
                let codec = identifier(c, f.codecs, value)?;
                self.codecs.push(codec);
            }
            COLOUR => self.colour = Some(c.scope_str(f.colour, value, CodecColour::decode_text)?),
            USE_CASE => {
                self.use_case = Some(c.try_map_str(f.use_case, value, |s| match s {
                    "valpha" => Ok(CodecUseCase::Alpha),
                    "vstereo" => Ok(CodecUseCase::Stereo),
                    "valphastereo" => Ok(CodecUseCase::AlphaStereo),
                    _ => Err(TextFieldError::invalid(f.use_case, root, s)),
                })?);
            }
            SUBSAMPLE => {
                self.subsample = Some(
                    c.try_map_str(f.subsample, value, |s| {
                        token(s)
                            .then_some(s)
                            .ok_or_else(|| TextFieldError::invalid(f.subsample, root, s))
                    })?
                    .into(),
                );
            }
            _ => unreachable!("checked attribute name"),
        }
        Ok(())
    }
}

// RFC 6381 §3.2 unencoded element, using RFC 2045 TOKEN characters.
// Plus is already an attribute boundary at this level.
fn token(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_graphic() && !br#"()<>@,;:\"/[]?="#.contains(&b))
}

fn identifier<'a>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    value: &'a str,
) -> Result<CodecIdentifier, TextFieldError> {
    #[cfg(feature = "av2")]
    if Av2CodecString::is_av2_token(value) {
        return c
            .scope_str(field, value, Av2CodecString::decode_text)
            .map(CodecIdentifier::Av2);
    }
    let root = c.root_str();
    let other = c.try_map_str(field, value, |s| {
        let mut components = s.split('.');
        let first = components
            .next()
            .expect("split always produces a component");
        (first.len() == 4 && token(first) && components.all(token))
            .then_some(s)
            .ok_or_else(|| TextFieldError::invalid(field, root, s))
    })?;
    Ok(CodecIdentifier::Other(other.into()))
}

impl TextInspect for CodecDescriptor {
    type Error = TextFieldError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let root = c.root_str();
        let raw = c.remaining_str();
        if raw.len() > Self::MAX_BYTES {
            return c.try_map_redacted_str(f.prefix, raw, |s| {
                Err(TextFieldError::invalid(f.prefix, root, s))
            });
        }
        let (prefix, body) = raw.split_at(raw.find('.').map_or(raw.len(), |n| n + 1));
        c.try_map_str(f.prefix, prefix, |s| {
            (s.strip_suffix('.') == Some(DESCRIPTOR))
                .then_some(())
                .ok_or_else(|| TextFieldError::invalid(f.prefix, root, s))
        })?;
        let mut result = Self {
            codecs: Vec::new(),
            colour: None,
            use_case: None,
            subsample: None,
        };
        let mut pairs = DelimitedFields::new(body, SEPARATOR, f.separator);
        let mut index = 0;
        while let Some(pair) = pairs.next(c) {
            c.scope_str_indexed(f.attribute, index as u32, pair, |c| {
                result.attribute(c, index)
            })?;
            index += 1;
        }
        if result.codecs.is_empty() || result.codecs.len() == index {
            let field = if result.codecs.is_empty() {
                f.codecs
            } else {
                f.key
            };
            c.try_map_str::<(), _, _>(field, &raw[raw.len()..], |s| {
                Err(TextFieldError::invalid(field, root, s))
            })?;
        }
        Ok(result)
    }
}

impl FromStr for CodecDescriptor {
    type Err = TextFieldError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::parse_text(value)
    }
}
