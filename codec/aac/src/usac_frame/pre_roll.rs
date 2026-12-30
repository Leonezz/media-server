//! AudioPreRoll carries its own unaligned octet records. All nested AU
//! offsets remain relative to the original, enclosing access unit.
use super::{
    AACCodecError, AACCodecResult, FrameContext, Placement, UsacConfig, UsacFrame, position,
};
use crate::mpeg4_configuration::usac_specific_config::{Element, ExtensionType};
use std::ops::Range;
use wire_codec::{BitInspect, EscapedValueWidths, MsbBitCursor, WireSchema};

const CONFIG_LENGTH: EscapedValueWidths = EscapedValueWidths::try_new(4, 4, 8).unwrap();
const FRAME_COUNT: EscapedValueWidths = EscapedValueWidths::try_new(2, 4, 0).unwrap();
const AU_LENGTH: EscapedValueWidths = EscapedValueWidths::try_new(16, 16, 0).unwrap();
const MAX_FRAMES: u32 = 3;
// exhale copies the octets containing UsacConfig out of the ASC and
// replaces the leading three ASC bits (11 + 4 + 4 modulo 8) with zeros
// at the tail. At most seven ASC padding bits can precede those zeros.
const MAX_ASC_PADDING: usize = 7 + 3;

/// Both the validated value and its exact physical source. The same
/// configuration may occupy a different byte count after ASC realignment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedConfig {
    pub bits: Range<usize>,
    pub value: UsacConfig,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_3_2020, syntax = "Table 71", semantics = "7.18.2")]
#[wire_transient(
    config_len,
    unit = "bytes",
    doc = "Embedded configuration length, zero to retain the current configuration."
)]
#[wire_transient(num_pre_roll_frames, reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.12.2", role = constraint), doc = "Number of preceding access units.")]
#[wire_scope(frame, doc = "Length and data of one pre-roll access unit.")]
#[wire_transient(au_len, unit = "bytes", doc = "Pre-roll access unit length.")]
#[wire_transient(
    asc_padding,
    local,
    doc = "Zero padding left by realigning an embedded ASC configuration."
)]
#[wire_transient(byte_alignment, doc = "Padding to the end of the final payload octet.")]
pub struct AudioPreRoll {
    /// Extension payload including its local alignment.
    #[wire(skip)]
    pub bits: Range<usize>,
    /// Standalone UsacConfig, without an enclosing AudioSpecificConfig.
    pub config: Option<EmbeddedConfig>,
    /// Crossfade requested at the transition.
    pub apply_crossfade: bool,
    /// Original AU offset of the flag, including any embedded config.
    #[wire(skip)]
    pub apply_crossfade_bit: usize,
    /// Recommended zero, retained as transmitted.
    #[wire(reference(spec = media_standards::ISO_23003_7_2022, clause = "4.3.12.2", role = constraint))]
    pub reserved: bool,
    /// Access units in decoding order. They do not advance the presentation timeline.
    #[wire(rename = "access_unit")]
    pub access_units: Vec<UsacFrame>,
}

impl AudioPreRoll {
    /// Repeating the active decoder configuration is a normal random
    /// access point. Only a different value replaces the input binding.
    pub(super) fn replacement_for(&self, input: &UsacConfig) -> Option<&EmbeddedConfig> {
        self.config.as_ref().filter(|config| &config.value != input)
    }

    fn read_config(b: &mut impl MsbBitCursor) -> AACCodecResult<UsacConfig> {
        let config = UsacConfig::decode_traced_bits(b)?;
        let tail = b.available_bits_up_to(MAX_ASC_PADDING + 1);
        if (8..=MAX_ASC_PADDING).contains(&tail) {
            let field = Self::F.asc_padding;
            if b.bits(field, tail as u32)? != 0 {
                return Err(b.field_error(
                    field,
                    AACCodecError::InvalidSyntax("nonzero extended USAC configuration padding"),
                ));
            }
        } else {
            // sub_bits rejects any further complete octets.
            b.align_byte(UsacConfig::F.byte_alignment);
        }
        Ok(config)
    }

    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        outer: &UsacConfig,
        end: usize,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let bits = position(b, end)..end;
        let len = b.escaped_value(f.config_len, CONFIG_LENGTH)? as usize;
        let config = if len == 0 {
            None
        } else {
            let start = position(b, end);
            let value = b.sub_bits(f.config, len * 8, Self::read_config)?;
            // The replacement describes this AU too. The first element
            // has already been consumed and cannot become a channel.
            if !matches!(value.elements().first(), Some(Element::Extension(ext))
                if ext.usac_ext_element_type == ExtensionType::AudioPreRoll)
            {
                return Err(b.field_error(
                    f.config,
                    AACCodecError::InvalidSyntax(
                        "USAC replacement lacks the leading audio pre-roll slot",
                    ),
                ));
            }
            Some(EmbeddedConfig {
                bits: start..start + len * 8,
                value,
            })
        };
        let apply_crossfade_bit = position(b, end);
        let apply_crossfade = b.bit(f.apply_crossfade)?;
        let reserved = b.bit(f.reserved)?;
        let count = b.escaped_value(f.num_pre_roll_frames, FRAME_COUNT)?;
        if count > MAX_FRAMES {
            return Err(b.field_error(
                f.num_pre_roll_frames,
                AACCodecError::InvalidSyntax("too many USAC pre-roll frames"),
            ));
        }
        let active = config.as_ref().map_or(outer, |c| &c.value);
        let mut access_units = Vec::with_capacity(count as usize);
        for index in 0..count {
            let context = FrameContext::new(active);
            let context = access_units
                .last()
                .map_or(context, |last| context.with_previous(last));
            access_units.push(b.scope_indexed(f.frame, index, |b| {
                let len = b.escaped_value(f.au_len, AU_LENGTH)? as usize;
                let start = position(b, end);
                b.sub_bits(f.access_units, len * 8, |b| {
                    UsacFrame::read(b, context, start..start + len * 8, Placement::PreRoll)
                })
            })?);
        }
        b.align_byte(f.byte_alignment);
        Ok(Self {
            bits,
            config,
            apply_crossfade,
            apply_crossfade_bit,
            reserved,
            access_units,
        })
    }
}
