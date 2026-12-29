//! USAC extension framing. Only complete, locally delimited extension
//! records can contain independently inspectable audio pre-roll syntax.
use super::{
    AACCodecError, AACCodecResult, AudioPreRoll, FrameElement, Placement, UsacConfig, position,
};
use crate::mpeg4_configuration::usac_specific_config::{ExtensionElement, ExtensionType};
use std::{num::NonZeroU32, ops::Range};
use wire_codec::{BitCursor, MsbBitCursor, WireSchema};

const LENGTH_ESCAPE: u8 = u8::MAX;
// Table 25 counts the two extra length octets in the escape prefix.
const EXTENDED_BASE: usize = LENGTH_ESCAPE as usize - size_of::<u16>();

/// The 8- and 24-bit forms overlap at 253 and 254 bytes. Preserve the
/// choice even if both encodings would delimit the same range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LengthCoding {
    Configured,
    Explicit,
    Extended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 25", semantics = "6.2.4")]
pub struct Fragment {
    /// First segment of the extension.
    pub usac_ext_element_start: bool,
    /// Final segment of the extension.
    pub usac_ext_element_stop: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    AudioPreRoll(Box<AudioPreRoll>),
    /// Padding octets, including an explicitly empty fill.
    Fill(Range<usize>),
    /// Other extension families or fragments awaiting reassembly.
    Segment(Range<usize>),
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 25", semantics = "6.2.4")]
#[wire_transient(
    usac_ext_element_use_default_length,
    doc = "Use the configured length instead of an explicit length."
)]
#[wire_transient(
    usac_ext_element_payload_length,
    unit = "bytes",
    doc = "Payload octets or the extended length escape."
)]
#[wire_transient(
    value_add,
    doc = "Length increment including the two extra length octets."
)]
#[wire_transient(fill_byte, doc = "Physical padding octets of a fill extension.")]
#[wire_scope(audio_pre_roll, doc = "Complete audio pre-roll extension.")]
#[wire_opaque(
    usac_ext_element_segment_data,
    doc = "Bounded data for a different extension or a fragment."
)]
pub struct ExtensionData {
    /// How the bitstream delimits the payload.
    #[wire(skip)]
    pub length_coding: LengthCoding,
    /// Fragment flags are absent for empty or unfragmented payloads.
    pub fragment: Option<Fragment>,
    /// Payload syntax or its original range for a separate processor.
    #[wire(skip)]
    pub payload: Payload,
}

impl ExtensionData {
    fn length(
        b: &mut impl BitCursor,
        config: &ExtensionElement,
    ) -> AACCodecResult<(LengthCoding, usize)> {
        let f = &Self::F;
        if b.bit(f.usac_ext_element_use_default_length)? {
            let len = config
                .usac_ext_element_default_length
                .map_or(0, NonZeroU32::get);
            return Ok((LengthCoding::Configured, len as usize));
        }
        let len = b.u8_bits(f.usac_ext_element_payload_length, 8)?;
        if len != LENGTH_ESCAPE {
            return Ok((LengthCoding::Explicit, len as usize));
        }
        let increment = b.u16_bits(f.value_add, 16)?;
        Ok((
            LengthCoding::Extended,
            EXTENDED_BASE + usize::from(increment),
        ))
    }

    fn read(
        b: &mut impl MsbBitCursor,
        ext: &ExtensionElement,
        config: &UsacConfig,
        end: usize,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let (length_coding, len) = Self::length(b, ext)?;
        let fragment = if len != 0 && ext.usac_ext_element_payload_frag {
            Some(b.scope(f.fragment, |b| {
                Ok::<_, AACCodecError>(Fragment {
                    usac_ext_element_start: b.bit(Fragment::F.usac_ext_element_start)?,
                    usac_ext_element_stop: b.bit(Fragment::F.usac_ext_element_stop)?,
                })
            })?)
        } else {
            None
        };
        let complete = fragment.is_none_or(|p| p.usac_ext_element_start && p.usac_ext_element_stop);
        let start = position(b, end);
        // The largest configured length is 255 + 65535 + 1 bytes.
        let count = len * 8;
        let payload = match ext.usac_ext_element_type {
            ExtensionType::AudioPreRoll if len != 0 && complete => {
                b.sub_bits(f.audio_pre_roll, count, |b| {
                    AudioPreRoll::read(b, config, start + count)
                        .map(|p| Payload::AudioPreRoll(Box::new(p)))
                })?
            }
            ExtensionType::Fill => {
                // §6.2.1.1 recommends 0xA5, but does not require it.
                // Even a fragment has no semantics beyond padding.
                if count != 0 {
                    b.bit_range(f.fill_byte, count as u32)?;
                }
                Payload::Fill(start..start + count)
            }
            _ => {
                if count != 0 {
                    b.bit_range(f.usac_ext_element_segment_data, count as u32)?;
                }
                Payload::Segment(start..start + count)
            }
        };
        Ok(Self {
            length_coding,
            fragment,
            payload,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 25", semantics = "6.2.4")]
#[wire_transient(usac_ext_element_present, reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.12.1", role = constraint), doc = "Payload present for this configured extension.")]
pub struct Extension {
    /// Presence flag through the end of the locally bounded payload.
    #[wire(skip)]
    pub bits: Range<usize>,
    /// Extension type from the corresponding configuration element.
    #[wire(skip)]
    pub kind: ExtensionType,
    /// An absent extension differs from a present zero-length payload.
    pub data: Option<ExtensionData>,
}

impl Extension {
    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        ext: &ExtensionElement,
        config: &UsacConfig,
        end: usize,
        placement: Placement,
        index: usize,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let start = position(b, end);
        let kind = ext.usac_ext_element_type;
        let data = if b.bit(f.usac_ext_element_present)? {
            if kind == ExtensionType::AudioPreRoll {
                let invalid = match placement {
                    Placement::PreRoll => Some("recursive USAC audio pre-roll"),
                    Placement::Current if index != 0 => {
                        Some("USAC audio pre-roll must be the first element")
                    }
                    Placement::Current => None,
                };
                if let Some(reason) = invalid {
                    return Err(b.field_error(
                        f.usac_ext_element_present,
                        AACCodecError::InvalidSyntax(reason),
                    ));
                }
            }
            Some(b.scope(f.data, |b| ExtensionData::read(b, ext, config, end))?)
        } else {
            None
        };
        Ok(Self {
            bits: start..position(b, end),
            kind,
            data,
        })
    }

    pub(crate) fn pre_roll(first: Option<&FrameElement>) -> PreRoll<'_> {
        let Some(FrameElement::Extension(Self {
            kind: ExtensionType::AudioPreRoll,
            data: Some(data),
            ..
        })) = first
        else {
            return PreRoll::Absent;
        };
        match &data.payload {
            Payload::AudioPreRoll(roll) => PreRoll::Complete(roll),
            Payload::Segment(range) if !range.is_empty() => PreRoll::Fragment,
            Payload::Segment(_) | Payload::Fill(_) => PreRoll::Absent,
        }
    }
}

/// An unassembled pre-roll may change the configuration or seed new
/// arithmetic models. A zero-length payload has neither effect.
pub(crate) enum PreRoll<'a> {
    Absent,
    Fragment,
    Complete(&'a AudioPreRoll),
}
