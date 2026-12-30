//! H.274 §8.28. Only the signalling is parsed. Embedded data belongs
//! to ISO/IEC 15938-17. An external identifier is never dereferenced.
use super::text::{self, TextCursor, TextField};
use crate::SeiReader;
use std::{fmt, sync::Arc};
use wire_codec::{
    BitCursor, BitRead, FieldSpec, InspectLabel, RbspByteCursor, ScopeSpec, WireCodecError,
    WireCodecResult, WireSchema, uri::UriValidator,
};

mod activation;
mod format;
mod properties;
mod signals;
mod tensor;
pub use activation::{
    VvcNeuralActivation, VvcNeuralActivationExtension, VvcNeuralFilterActivation,
};
pub use format::{
    VvcNeuralColourFormat, VvcNeuralFormat, VvcNeuralPadding, VvcNeuralResampling,
    VvcNeuralSpatialOffsets,
};
pub use properties::{
    VvcNeuralComplexity, VvcNeuralMetadata, VvcNeuralProperties, VvcNeuralScanType,
};
pub(super) use signals::Index;
pub use signals::VvcNeuralSignal;
pub use tensor::{VvcNeuralColour, VvcNeuralTensor, VvcNeuralTensorFormat, VvcNeuralTensorOrder};

const MAX_INPUTS: u8 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table="h274.nnpfc_mode_idc",spec=media_standards::H274_V4,clause="8.28.1.2")]
pub enum VvcNeuralMode {
    #[inspect(value = 0)]
    Inline,
    #[inspect(value = 1)]
    Uri,
    #[inspect(range = 2..=255, status = reserved)]
    Reserved(u8),
}

impl From<u8> for VvcNeuralMode {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Inline,
            1 => Self::Uri,
            v => Self::Reserved(v),
        }
    }
}

/// UTF-8 validated through the NUL even if no display detail could be retained.
#[derive(Clone, PartialEq, Eq)]
pub enum VvcNeuralText {
    Retained(Box<str>),
    /// Logical UTF-8 bytes before the terminating zero.
    Omitted(u32),
}

impl VvcNeuralText {
    pub fn byte_len(&self) -> u32 {
        match self {
            Self::Retained(s) => s.len() as u32,
            Self::Omitted(len) => *len,
        }
    }
    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Retained(s) => s.len(),
            Self::Omitted(_) => 0,
        }
    }
}

impl fmt::Debug for VvcNeuralText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VvcNeuralText")
            .field("bytes", &self.byte_len())
            .field("omitted", &matches!(self, Self::Omitted(_)))
            .finish()
    }
}

/// Offsets are logical bytes from the beginning of this SEI payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcNeuralBitstream {
    pub offset: u32,
    pub len: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="nn_post_filter_characteristics",spec=media_standards::H274_V4,syntax="8.28.1.1",semantics="8.28.1.2",
reference(spec=media_standards::H266_V4,clause="Annex D.12.11",role=semantics))]
#[wire_transient(
    nnpfc_property_present_flag,
    domain = Flag,
    doc = "Filter properties are present in this message."
)]
#[wire_transient(nnpfc_alignment_zero_bit_a, domain = Reserved, doc = "Align the two URI strings.")]
#[wire_transient(
    nnpfc_alignment_zero_bit_b,
    domain = Reserved,
    doc = "Align the ISO/IEC 15938-17 bitstream."
)]
#[wire_scope(uri_alignment, doc = "Zero alignment bits before the tag URI.")]
#[wire_scope(
    data_alignment,
    doc = "Zero alignment bits before the embedded bitstream."
)]
pub struct VvcNeuralFilterCharacteristics {
    /// Table 20 bit mask. Zero denotes an application-defined purpose.
    #[wire(domain = Bitmask)]
    pub nnpfc_purpose: u16,
    /// Identifier local to a CLVS.
    #[wire(domain = Identifier)]
    pub nnpfc_id: u32,
    /// True for a base filter. An update is relative to that base.
    #[wire(domain = Flag)]
    pub nnpfc_base_flag: bool,
    /// Transport for the filter information.
    #[wire(values=VvcNeuralMode)]
    pub nnpfc_mode_idc: VvcNeuralMode,
    /// Tag URI naming the format of external data.
    #[wire(domain = Text)]
    pub nnpfc_tag_uri: Option<VvcNeuralText>,
    /// Location as signalled, never accessed.
    #[wire(domain = Text)]
    pub nnpfc_uri: Option<VvcNeuralText>,
    /// Absence on an update means inheritance from the base.
    #[wire(domain = Structure)]
    pub properties: Option<VvcNeuralProperties>,
    /// Location of the external format within the payload, without copying.
    #[wire(domain = Opaque)]
    pub nnpfc_payload_byte: Option<VvcNeuralBitstream>,
}

impl VvcNeuralFilterCharacteristics {
    pub const PAYLOAD_TYPE: u32 = 210;
    pub const VISUAL_QUALITY: u16 = 0x01;
    pub const CHROMA_UPSAMPLING: u16 = 0x02;
    pub const RESOLUTION_RESAMPLING: u16 = 0x04;
    pub const PICTURE_RATE_UPSAMPLING: u16 = 0x08;
    pub const BIT_DEPTH_UPSAMPLING: u16 = 0x10;
    pub const COLOURIZATION: u16 = 0x20;
    pub const TEMPORAL_EXTRAPOLATION: u16 = 0x40;
    pub const SPATIAL_EXTRAPOLATION: u16 = 0x80;

    pub fn ignored(&self) -> bool {
        self.nnpfc_purpose > 255
            || matches!(self.nnpfc_id,256..=511|0x8000_0000..)
            || matches!(self.nnpfc_mode_idc, VvcNeuralMode::Reserved(_))
            || self
                .properties
                .as_ref()
                .is_some_and(VvcNeuralProperties::ignored)
    }
    pub(in crate::vvc) fn detail_bytes(&self) -> usize {
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + self
                .nnpfc_tag_uri
                .as_ref()
                .map_or(0, VvcNeuralText::heap_bytes)
            + self.nnpfc_uri.as_ref().map_or(0, VvcNeuralText::heap_bytes)
            + self
                .properties
                .as_ref()
                .map_or(0, VvcNeuralProperties::heap_bytes)
    }
    pub(in crate::vvc) fn decode(
        b: &mut impl NeuralCursor,
        payload_size: Option<u32>,
        budget: usize,
    ) -> WireCodecResult<Arc<Self>> {
        let start = b.position();
        let f = Self::F;
        let mut left = budget.saturating_sub(size_of::<Self>() + 2 * size_of::<usize>());
        let nnpfc_purpose = b.try_map_bits(f.nnpfc_purpose, 16, |v| {
            let v = v as u16;
            if v <= 255 && v & Self::COLOURIZATION != 0 && v & Self::CHROMA_UPSAMPLING != 0 {
                return Err(WireCodecError::InvalidData(
                    "incompatible NNPFC chroma purposes",
                ));
            }
            Ok(v)
        })?;
        let nnpfc_id = b.try_map_ue(f.nnpfc_id, number)?;
        b.neural_id(nnpfc_id);
        let nnpfc_base_flag = b.bit(f.nnpfc_base_flag)?;
        let nnpfc_mode_idc = VvcNeuralMode::from(octet(b, f.nnpfc_mode_idc)?);
        let (nnpfc_tag_uri, nnpfc_uri) = if nnpfc_mode_idc == VvcNeuralMode::Uri {
            align(b, f.uri_alignment, f.nnpfc_alignment_zero_bit_a)?;
            (
                Some(string(b, f.nnpfc_tag_uri, TextKind::Tag, &mut left, None)?),
                Some(string(b, f.nnpfc_uri, TextKind::Uri, &mut left, None)?),
            )
        } else {
            (None, None)
        };
        let present = b.try_map_bit(f.nnpfc_property_present_flag, |v| {
            (v || !nnpfc_base_flag)
                .then_some(v)
                .ok_or(WireCodecError::InvalidData(
                    "NNPFC base requires properties",
                ))
        })?;
        let mut properties = present
            .then(|| {
                b.scope(f.properties, |b| {
                    VvcNeuralProperties::decode(b, nnpfc_purpose, &mut left)
                })
            })
            .transpose()?;
        if let Some(p) = &mut properties
            && let Some(offset) = &mut p.format.tensor.prompt_byte
        {
            *offset -= start / 8;
        }
        let nnpfc_payload_byte = if nnpfc_mode_idc == VvcNeuralMode::Inline {
            align(b, f.data_alignment, f.nnpfc_alignment_zero_bit_b)?;
            let offset = (b.position() - start) / 8;
            let len = b.bitstream(f.nnpfc_payload_byte, payload_size.map(|size| size - offset))?;
            Some(VvcNeuralBitstream { offset, len })
        } else {
            None
        };
        Ok(Arc::new(Self {
            nnpfc_purpose,
            nnpfc_id,
            nnpfc_base_flag,
            nnpfc_mode_idc,
            nnpfc_tag_uri,
            nnpfc_uri,
            properties,
            nnpfc_payload_byte,
        }))
    }
}

/// D.9 uses the same parser with the prefix ending after a complete syntax
/// element. An entire st(v) is one element but each b(8) stands on its own.
pub(super) trait NeuralCursor: TextCursor {
    /// An SPO prefix can end at this field. The full payload already stores it.
    fn neural_id(&mut self, _id: u32) {}
    fn position(&self) -> u32;
    fn bitstream(&mut self, field: FieldSpec, len: Option<u32>) -> WireCodecResult<u32>;
    fn reserved(&mut self, scope: ScopeSpec, field: FieldSpec, len: u32) -> WireCodecResult<()>;
}

impl NeuralCursor for SeiReader<'_> {
    fn position(&self) -> u32 {
        self.rbsp_position()
    }
    fn reserved(&mut self, scope: ScopeSpec, field: FieldSpec, len: u32) -> WireCodecResult<()> {
        for i in 0..len.div_ceil(64) {
            self.scope_indexed(scope, i, |b| b.bits(field, (len - i * 64).min(64)))?;
        }
        Ok(())
    }
    fn bitstream(&mut self, field: FieldSpec, len: Option<u32>) -> WireCodecResult<u32> {
        let len = len.expect("bounded SEI payload");
        if len != 0 {
            crate::blob(self, field, len)?;
        }
        Ok(len)
    }
}

pub(super) fn align(
    b: &mut impl BitCursor,
    scope: ScopeSpec,
    field: FieldSpec,
) -> WireCodecResult<()> {
    let mut i = 0;
    while !b.is_byte_aligned() {
        b.scope_indexed(scope, i, |b| {
            b.try_map_bit(field, |v| {
                (!v).then_some(())
                    .ok_or(WireCodecError::InvalidData("nonzero network alignment bit"))
            })
        })?;
        i += 1;
    }
    Ok(())
}

fn number(v: u64) -> WireCodecResult<u32> {
    (v < u64::from(u32::MAX))
        .then_some(v as u32)
        .ok_or(WireCodecError::InvalidData("NNPF value exceeds 2^32 - 2"))
}

fn bounded(b: &mut impl BitCursor, field: FieldSpec, max: u32) -> WireCodecResult<u32> {
    b.try_map_ue(field, |v| {
        (v <= u64::from(max))
            .then_some(v as u32)
            .ok_or(WireCodecError::InvalidData(
                "NNPF syntax value out of range",
            ))
    })
}

fn octet(b: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u8> {
    bounded(b, field, 255).map(|v| v as u8)
}

#[derive(Clone, Copy)]
pub(super) enum TextKind {
    Tag,
    Uri,
    Prompt,
    Replacement,
}

struct ReadText {
    kind: TextKind,
    budget: usize,
    max: Option<usize>,
}

impl TextField for ReadText {
    type Value = VvcNeuralText;
    fn retained(value: &Self::Value) -> Option<&str> {
        if let VvcNeuralText::Retained(text) = value {
            Some(text)
        } else {
            None
        }
    }
    fn read(self, b: &mut impl BitRead) -> WireCodecResult<Self::Value> {
        let mut uri = match self.kind {
            TextKind::Tag => Some(UriValidator::tag()),
            TextKind::Uri => Some(UriValidator::new()),
            TextKind::Prompt | TextKind::Replacement => None,
        };
        let mut valid = true;
        let mut len = 0;
        let text = text::utf8_bounded(
            b,
            Some(self.budget),
            self.max,
            "invalid UTF-8 in network text",
            |s| {
                len += s.len() as u32;
                if let Some(validator) = &mut uri {
                    valid &= s.bytes().all(|byte| validator.push(byte));
                }
            },
        )?;
        if !valid || uri.is_some_and(|v| !v.finish()) {
            return Err(WireCodecError::InvalidData("invalid network URI"));
        }
        if len == 0 && matches!(self.kind, TextKind::Replacement) {
            return Err(WireCodecError::InvalidData("empty NNPFA prompt update"));
        }
        Ok(text.map_or(VvcNeuralText::Omitted(len), VvcNeuralText::Retained))
    }
}

pub(super) fn string(
    b: &mut impl TextCursor,
    field: FieldSpec,
    kind: TextKind,
    left: &mut usize,
    max: Option<usize>,
) -> WireCodecResult<VvcNeuralText> {
    let s = b.sei_text(
        field,
        ReadText {
            kind,
            budget: *left,
            max,
        },
    )?;
    *left -= s.heap_bytes();
    Ok(s)
}
