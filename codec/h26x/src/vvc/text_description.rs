//! H.274 V4 §§6.3 and 8.35. A description is a purpose-scoped
//! update with one translation per language. Text retention is optional.
use super::text::{TextCursor, TextField};
use std::collections::BTreeSet;
use wire_codec::{BitRead, InspectLabel, WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, InspectLabel)]
#[inspect(table="h274.tdi_descr_purpose", spec=media_standards::H274_V4, clause="Table 31")]
pub enum VvcTextPurpose {
    #[inspect(value = 0)]
    Application,
    #[inspect(value = 1)]
    Copyright,
    #[inspect(value = 2)]
    AiMarking,
    #[inspect(value = 3)]
    Comment,
    /// Original CTA-766-D rating text. No rating classification is inferred.
    #[inspect(value = 4)]
    ContentAdvisory,
    /// Original RFC 4151 tag text, identifying a bitstream.
    #[inspect(value = 5)]
    TagUri,
    #[inspect(value = 6)]
    Encoder,
    #[inspect(range = 7..=255, status = reserved)]
    Reserved(u8),
}

impl From<u8> for VvcTextPurpose {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Application,
            1 => Self::Copyright,
            2 => Self::AiMarking,
            3 => Self::Comment,
            4 => Self::ContentAdvisory,
            5 => Self::TagUri,
            6 => Self::Encoder,
            code => Self::Reserved(code),
        }
    }
}

impl From<VvcTextPurpose> for u8 {
    fn from(value: VvcTextPurpose) -> Self {
        match value {
            VvcTextPurpose::Application => 0,
            VvcTextPurpose::Copyright => 1,
            VvcTextPurpose::AiMarking => 2,
            VvcTextPurpose::Comment => 3,
            VvcTextPurpose::ContentAdvisory => 4,
            VvcTextPurpose::TagUri => 5,
            VvcTextPurpose::Encoder => 6,
            VvcTextPurpose::Reserved(code) => code,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="text_description_info",spec=media_standards::H274_V4,syntax="8.35.1",semantics="8.35.2")]
#[wire_transient(
    tdi_purpose_cancel_flag,
    domain = Flag,
    doc = "Cancels the entire purpose. No identifier follows."
)]
#[wire_transient(
    tdi_id_cancel_flag,
    domain = Flag,
    doc = "Cancels only the specified identifier. No content follows."
)]
pub struct VvcTextDescriptionInfo {
    /// Text interpretation and namespace for the identifier.
    #[wire(values=VvcTextPurpose)]
    pub tdi_descr_purpose: VvcTextPurpose,
    /// Absent for a purpose-wide cancellation.
    #[wire(domain = Identifier)]
    pub tdi_descr_id: Option<u16>,
    /// Absent for either kind of cancellation.
    #[wire(domain = Structure)]
    pub content: Option<VvcTextContent>,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="tdi_content",spec=media_standards::H274_V4,syntax="8.35.1",semantics="8.35.2")]
#[wire_transient(
    tdi_num_strings_minus1,
    domain = Numeric,
    doc = "Number of language and description pairs minus one."
)]
pub struct VvcTextContent {
    /// Continue for this layer, purpose and identifier in output order.
    #[wire(domain = Flag)]
    pub tdi_persistence_flag: bool,
    /// One to 256 translations in bitstream order.
    #[wire(domain = Structure)]
    pub strings: VvcTextStrings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcTextStrings {
    Retained(Box<[VvcDescriptionString]>),
    /// All strings were validated. The original payload is still locatable.
    Omitted {
        count: u16,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="tdi_string",spec=media_standards::H274_V4,syntax="8.35.1",semantics="8.35.2")]
pub struct VvcDescriptionString {
    /// RFC 5646 tag as transmitted, including case.
    #[wire(domain = Text)]
    pub tdi_descr_string_lang: Box<str>,
    /// UTF-8 description, excluding the terminating NUL. May be empty.
    #[wire(domain = Text)]
    pub tdi_descr_string: Box<str>,
}

/// A compact operation used when text or its enclosing message was omitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcTextOperation {
    /// Cancels previous information for a purpose, or just one ID if present.
    Cancelled,
    Signalled {
        persistent: bool,
        count: u16,
        omitted: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcTextDescriptionSignal {
    pub purpose: VvcTextPurpose,
    /// None denotes a purpose-wide cancellation.
    pub id: Option<u16>,
    pub operation: VvcTextOperation,
}

impl VvcTextDescriptionSignal {
    pub fn ignored(self) -> bool {
        reserved(self.purpose, self.id)
    }

    pub(super) fn omit(mut self) -> Self {
        if let VvcTextOperation::Signalled { omitted, .. } = &mut self.operation {
            *omitted = true;
        }
        self
    }
}

/// The declaration at a logical RBSP payload offset. A retained message
/// can itself have omitted strings when its details exceed the text budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcTextDescriptionRef<'a> {
    Detail(&'a VvcTextDescriptionInfo),
    Omitted(VvcTextDescriptionSignal),
}

impl VvcTextDescriptionRef<'_> {
    pub fn signal(self) -> VvcTextDescriptionSignal {
        match self {
            Self::Detail(info) => info.signal(),
            Self::Omitted(signal) => signal,
        }
    }
}

fn reserved(purpose: VvcTextPurpose, id: Option<u16>) -> bool {
    matches!(purpose, VvcTextPurpose::Reserved(_)) || matches!(id, Some(0 | 8064..))
}

impl VvcTextDescriptionInfo {
    pub const PAYLOAD_TYPE: u32 = 219;

    pub fn signal(&self) -> VvcTextDescriptionSignal {
        let operation = if let Some(content) = &self.content {
            let (count, omitted) = match &content.strings {
                VvcTextStrings::Retained(strings) => (strings.len() as u16, false),
                VvcTextStrings::Omitted { count } => (*count, true),
            };
            VvcTextOperation::Signalled {
                persistent: content.tdi_persistence_flag,
                count,
                omitted,
            }
        } else {
            VvcTextOperation::Cancelled
        };
        VvcTextDescriptionSignal {
            purpose: self.tdi_descr_purpose,
            id: self.tdi_descr_id,
            operation,
        }
    }

    /// Reserved purposes and identifiers do not update or cancel any state.
    pub fn ignored(&self) -> bool {
        reserved(self.tdi_descr_purpose, self.tdi_descr_id)
    }

    pub(super) fn decode(b: &mut impl TextCursor, budget: usize) -> WireCodecResult<Self> {
        let f = Self::F;
        let mut info = Self {
            tdi_descr_purpose: VvcTextPurpose::from(b.u8_bits(f.tdi_descr_purpose, 8)?),
            tdi_descr_id: None,
            content: None,
        };
        if !b.bit(f.tdi_purpose_cancel_flag)? {
            info.tdi_descr_id = Some(b.u16_bits(f.tdi_descr_id, 13)?);
            if !b.bit(f.tdi_id_cancel_flag)? {
                info.content = Some(b.scope(f.content, |b| {
                    VvcTextContent::decode(
                        b,
                        budget,
                        (!info.ignored()).then_some(info.tdi_descr_purpose),
                    )
                })?);
            }
        }
        Ok(info)
    }

    pub(super) fn detail_bytes(&self) -> usize {
        match self.content.as_ref().map(|v| &v.strings) {
            Some(VvcTextStrings::Retained(strings)) => {
                size_of_val(strings.as_ref())
                    + strings
                        .iter()
                        .map(|v| v.tdi_descr_string_lang.len() + v.tdi_descr_string.len())
                        .sum::<usize>()
            }
            _ => 0,
        }
    }
}

impl VvcTextContent {
    fn decode(
        b: &mut impl TextCursor,
        budget: usize,
        purpose: Option<VvcTextPurpose>,
    ) -> WireCodecResult<Self> {
        let f = Self::F;
        let tdi_persistence_flag = b.bit(f.tdi_persistence_flag)?;
        let count = u16::from(b.u8_bits(f.tdi_num_strings_minus1, 8)?) + 1;
        let mut available =
            budget.checked_sub(usize::from(count) * size_of::<VvcDescriptionString>());
        let mut kept = Vec::new();
        let mut seen = BTreeSet::new();
        for index in 0..count {
            b.scope_indexed(f.strings, index.into(), |b| -> WireCodecResult<()> {
                let e = VvcDescriptionString::F;
                let lang = b.sei_text(
                    e.tdi_descr_string_lang,
                    Language {
                        seen: &mut seen,
                        applicable: purpose.is_some(),
                    },
                )?;
                available = available.and_then(|n| n.checked_sub(lang.len()));
                let body = b.sei_text(
                    e.tdi_descr_string,
                    Description {
                        available,
                        tag_uri: purpose == Some(VvcTextPurpose::TagUri),
                    },
                )?;
                if let (Some(left), Some(body)) = (available, body) {
                    available = Some(left - body.len());
                    kept.push(VvcDescriptionString {
                        tdi_descr_string_lang: lang,
                        tdi_descr_string: body,
                    });
                } else {
                    available = None;
                }
                Ok(())
            })?;
        }
        let strings = if available.is_some() {
            VvcTextStrings::Retained(kept.into_boxed_slice())
        } else {
            VvcTextStrings::Omitted { count }
        };
        Ok(Self {
            tdi_persistence_flag,
            strings,
        })
    }
}

const MAX_LANGUAGE: usize = 49;
struct Language<'a> {
    seen: &'a mut BTreeSet<[u8; MAX_LANGUAGE]>,
    applicable: bool,
}

impl TextField for Language<'_> {
    type Value = Box<str>;

    fn retained(value: &Self::Value) -> Option<&str> {
        Some(value)
    }

    fn read(self, b: &mut impl BitRead) -> WireCodecResult<Self::Value> {
        let mut bytes = [0; MAX_LANGUAGE];
        let mut n = 0;
        loop {
            let byte = b.read_u8(8)?;
            if byte == 0 {
                break;
            }
            *bytes
                .get_mut(n)
                .ok_or(WireCodecError::InvalidData("TDI language exceeds 49 bytes"))? = byte;
            n += 1;
        }
        let value = std::str::from_utf8(&bytes[..n])
            .map_err(|_| WireCodecError::InvalidData("invalid UTF-8 in TDI language"))?;
        if self.applicable {
            if !wire_codec::language::is_well_formed(value) {
                return Err(WireCodecError::InvalidData("invalid TDI language tag"));
            }
            // RFC 5646 §2.1. Case is insignificant for comparison only.
            let mut key = bytes;
            key.make_ascii_lowercase();
            if !self.seen.insert(key) {
                return Err(WireCodecError::InvalidData("repeated TDI language tag"));
            }
        }
        Ok(value.into())
    }
}

// No per-description length limit is specified. Validate the entire
// st(v), including when its owner or text has exceeded a retention limit.
struct Description {
    available: Option<usize>,
    tag_uri: bool,
}

impl TextField for Description {
    type Value = Option<Box<str>>;

    fn retained(value: &Self::Value) -> Option<&str> {
        value.as_deref()
    }

    fn read(self, b: &mut impl BitRead) -> WireCodecResult<Self::Value> {
        let mut uri = self.tag_uri.then(wire_codec::uri::UriValidator::tag);
        let text = super::text::utf8(b, self.available, "invalid UTF-8 in TDI text", |s| {
            if let Some(v) = uri.as_mut() {
                // Failure is sticky. Still consume the complete st(v) for
                // the physical span and termination diagnostics.
                for byte in s.bytes() {
                    if !v.push(byte) {
                        break;
                    }
                }
            }
        })?;
        if uri.is_some_and(|v| !v.finish()) {
            return Err(WireCodecError::InvalidData("invalid TDI tag URI"));
        }
        Ok(text)
    }
}
