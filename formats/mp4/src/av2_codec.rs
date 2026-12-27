//! AV2-ISOBMFF working draft 5e2d7a3 §6, basic RFC 6381 parameter.
//! These are advertised limits. They do not select a sequence header.

use std::{fmt, str::FromStr};

use codec_av2::seq::{Av2Level, Av2Profile, defined_av2_limits};
use wire_codec::{
    FieldSpec, InspectLabel, StructSchema, TextCursor, TextFieldError, TextInspect, WireSchema,
};

use crate::{
    boxes::{Av2CodecConfiguration, Av2SampleEntryKind},
    fourcc::FourCC,
};

const DIGITS: &[u8; 32] = b"0123456789ABCDEFGHIJKLMNOPQRSTUV";
const HEX_DIGITS: usize = 16;
const VERSION: &str = "0";
const SEPARATOR: &str = ".";
const DESCRIPTOR_PREFIX: &str = "desc.";
const CODEC_PROPERTY: &str = "codec=";

/// Tier suffix in the AV2 codecs parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "mp4.av2_codec_tier", spec = media_standards::AV2_ISOBMFF_20261221, clause = "6")]
pub enum Av2Tier {
    /// Main tier (max_tier equal to zero).
    #[inspect(value = "M", label = "Main")]
    Main,
    /// High tier (max_tier equal to one).
    #[inspect(value = "H", label = "High")]
    High,
}

impl From<bool> for Av2Tier {
    fn from(high: bool) -> Self {
        if high { Self::High } else { Self::Main }
    }
}

/// One complete AV2 codec token, including its sample entry type. The
/// five-bit code spaces include reservations, preserved for inspection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "av2_codec_string", spec = media_standards::AV2_ISOBMFF_20261221, syntax = "6", semantics = "3.2.2.4")]
#[wire_transient(
    separator,
    doc = "Period separating the FourCC from the parameter digits."
)]
#[wire_transient(version, rename = "VERSION", doc = "Only version zero is defined.")]
#[wire_transient(unused, doc = "One ignored hexadecimal digit, written as zero.")]
pub struct Av2CodecString {
    /// Out-of-band av02 or in-band au02 sample entry.
    #[wire(values = Av2SampleEntryKind)]
    pub sample_entry_4cc: Av2SampleEntryKind,
    /// Advertised profile, encoded as one base-32 digit.
    #[wire(values = Av2Profile)]
    pub max_profile_idc: Av2Profile,
    /// Advertised level index, encoded as one base-32 digit.
    #[wire(values = Av2Level)]
    pub max_level_idx: Av2Level,
    /// Advertised tier, encoded as M or H.
    #[wire(values = Av2Tier)]
    pub max_tier: Av2Tier,
}

impl Av2CodecString {
    /// Resolve one unambiguous declaration. An au2C declares its own limits.
    /// The single-sequence av2C plan can use that sequence's fields. Do not
    /// choose the first of several candidates or order profiles numerically.
    pub fn from_configuration(config: &Av2CodecConfiguration) -> Option<Self> {
        let (max_profile_idc, max_level_idx, high) = if let Some(limits) = config.in_band() {
            (
                limits.max_profile_idc,
                limits.max_level_idx,
                limits.max_tier,
            )
        } else {
            // §3.2.2.4 bounds SH and MSDO. Additional LCR, OPS, atlas or
            // metadata records do not make one sequence ambiguous.
            if config.obus().iter().any(|o| o.msdo().is_some()) {
                return None;
            }
            let mut sequences = config.obus().iter().filter_map(|o| o.sequence_header());
            let seq = sequences.next()?;
            if sequences.next().is_some() {
                return None;
            }
            (seq.seq_profile_idc, seq.seq_level_idx, seq.seq_tier)
        };
        Some(Self {
            sample_entry_4cc: config.kind(),
            max_profile_idc,
            max_level_idx,
            max_tier: high.into(),
        })
    }

    /// An unassigned profile or level cannot prove decoder compatibility.
    pub fn has_defined_limits(self) -> bool {
        defined_av2_limits(self.max_profile_idc, self.max_level_idx)
    }

    /// Recognize the namespace before validating the mandatory suffix.
    /// Case variants must fail parsing rather than bypass the AV2 checks.
    pub fn is_av2_token(token: &str) -> bool {
        [FourCC::AV02, FourCC::AU02].iter().any(|code| {
            token
                .as_bytes()
                .get(..code.as_bytes().len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(code.as_bytes()))
        })
    }

    /// §6.1 can signal capabilities in addition to the base codec. An
    /// implementation of §6 alone must not erase them and accept the track.
    pub fn is_av2_descriptor(token: &str) -> bool {
        token
            .strip_prefix(DESCRIPTOR_PREFIX)
            .is_some_and(|properties| {
                properties.split('+').any(|property| {
                    property
                        .strip_prefix(CODEC_PROPERTY)
                        .is_some_and(Self::is_av2_token)
                })
            })
    }
}

impl fmt::Display for Av2CodecString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let tier = match self.max_tier {
            Av2Tier::Main => 'M',
            Av2Tier::High => 'H',
        };
        write!(
            f,
            "{}{SEPARATOR}{VERSION}0{}{}{tier}",
            self.sample_entry_4cc.fourcc(),
            char::from(DIGITS[usize::from(self.max_profile_idc.as_u8())]),
            char::from(DIGITS[usize::from(self.max_level_idx.as_u8())]),
        )
    }
}

impl FromStr for Av2CodecString {
    type Err = TextFieldError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::parse_text(text)
    }
}

// Split at character boundaries even on malformed non-ASCII input. A missing
// field gets the zero-length slice at the actual end of the input.
fn take<'a>(rest: &mut &'a str, width: usize) -> &'a str {
    let size = rest
        .char_indices()
        .nth(width)
        .map_or(rest.len(), |(i, _)| i);
    let (token, remaining) = rest.split_at(size);
    *rest = remaining;
    token
}

fn digit<'a, T: InspectLabel>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    token: &'a str,
    alphabet: &[u8],
    convert: impl FnOnce(u8) -> Option<T>,
) -> Result<T, TextFieldError> {
    let root = c.root_str();
    c.try_map_uint_str(field, token, |s| {
        let invalid = || TextFieldError::invalid(field, root, s);
        let [byte] = s.as_bytes() else {
            return Err(invalid());
        };
        let raw = alphabet
            .iter()
            .position(|d| d == byte)
            .ok_or_else(invalid)? as u8;
        Ok((u64::from(raw), convert(raw).ok_or_else(invalid)?))
    })
}

impl TextInspect for Av2CodecString {
    type Error = TextFieldError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        let root = c.root_str();
        let mut rest = c.remaining_str();
        let sample_entry_4cc = c.try_map_uint_str(f.sample_entry_4cc, take(&mut rest, 4), |s| {
            let kind = <[u8; 4]>::try_from(s.as_bytes())
                .ok()
                .and_then(|bytes| Av2SampleEntryKind::from_fourcc(FourCC::new(bytes)))
                .ok_or_else(|| TextFieldError::invalid(f.sample_entry_4cc, root, s))?;
            Ok::<_, TextFieldError>((u64::from(kind.fourcc().to_be_u32()), kind))
        })?;
        for (field, literal) in [(f.separator, SEPARATOR), (f.version, VERSION)] {
            c.try_map_str(field, take(&mut rest, 1), |s| {
                (s == literal)
                    .then_some(())
                    .ok_or_else(|| TextFieldError::invalid(field, root, s))
            })?;
        }
        digit(c, f.unused, take(&mut rest, 1), &DIGITS[..HEX_DIGITS], Some)?;
        let max_profile_idc = digit(c, f.max_profile_idc, take(&mut rest, 1), DIGITS, |v| {
            Av2Profile::try_from(v).ok()
        })?;
        let max_level_idx = digit(c, f.max_level_idx, take(&mut rest, 1), DIGITS, |v| {
            Av2Level::try_from(v).ok()
        })?;
        let max_tier = c.try_map_str(f.max_tier, rest, |s| match s {
            "M" => Ok(Av2Tier::Main),
            "H" => Ok(Av2Tier::High),
            _ => Err(TextFieldError::invalid(f.max_tier, root, s)),
        })?;
        Ok(Self {
            sample_entry_4cc,
            max_profile_idc,
            max_level_idx,
            max_tier,
        })
    }
}
