//! One octet-bounded USAC access unit (ISO/IEC 23003-3 §5.3).
//! Element positions are configuration slots, including absent extensions.
//! Never search through unresolved entropy or enhancement data for a later slot.
mod avq;
mod core;
mod extension;
mod fd;
mod history;
mod lpd;
mod pre_roll;
mod spectral;
#[cfg(test)]
mod tests;

use bytes::Buf;
use std::ops::Range;
use wire_codec::{
    BitRead, ByteCursor, ByteReader, MsbBitCursor, StructSchema, WireCodecError, WireDecodeWith,
    WireInspectWith, WireSchema,
};

pub use crate::transform::{TransformShape, WindowSequence};
use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::usac_specific_config::{Element, FrameLength, UsacConfig},
};
pub use avq::{AvqIndex, CodebookNumber, FacData};
pub use core::{ChannelPrefix, CoreElement, CoreMode, CorePrefix, SecondChannel};
pub use extension::{Extension, ExtensionData, Fragment, LengthCoding, Payload};
pub use fd::{
    AcSpectralData, CommonWindow, ComplexPrediction, FdChannel, FdPrefix, FdTools, IcsInfo,
    MidSideGroup, NoiseFilling, PredictionDelta, PredictionDirection, PredictionUsage,
    ScaleFactorGroup, ScaleFactors, StereoMask, StereoTns, StereoTools, TimeWarp, TnsCoefficients,
    TnsData, TnsFilter, TnsPlacement, TnsWindow,
};
pub use history::FrameContext;
pub use lpd::{
    AcelpCoreMode, AcelpFrame, AcelpSubframe, Division, FdTransition, LpcFilter, LpcMode, LpcSet,
    LpdBlock, LpdCoding, LpdMode, LpdPrefix, LpdTail, PitchIndex, TcxHeader,
};
pub use pre_roll::{AudioPreRoll, EmbeddedConfig};
pub use spectral::{SpectralPair, SpectralWindow, Spectrum};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Current,
    PreRoll,
}

/// Each entry is the syntax available at this exact configuration index.
/// The last core can be partial when its arithmetic history is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameElement {
    Core(CorePrefix),
    Extension(Extension),
}

impl FrameElement {
    pub fn bits(&self) -> &Range<usize> {
        match self {
            Self::Core(core) => &core.bits,
            Self::Extension(ext) => &ext.bits,
        }
    }
}

/// How far the element walk progressed. An aligned AU can still contain
/// separately delimited extension payloads belonging to another decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameEnd {
    Aligned,
    NeedsPreviousWindow,
    Sbr,
}

/// All bit ranges, including pre-roll children, are in outer AU coordinates.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "usac_frame", spec = media_standards::ISO_23003_3_2020, syntax = "Table 21", semantics = "6.2.2")]
#[wire_scope(bits, local, doc = "One bounded USAC access unit.")]
#[wire_scope(core, doc = "Core channel data in this element.")]
#[wire_scope(extension, doc = "Configured extension, including its presence flag.")]
#[wire_transient(
    byte_alignment,
    local,
    doc = "Alignment to this access unit's octet boundary."
)]
#[wire_opaque(
    coded_data,
    doc = "Unresolved arithmetic data and the rest of the access unit."
)]
#[wire_opaque(sbr_data, doc = "SBR and the remaining data in this access unit.")]
pub struct UsacFrame {
    /// The entire bounded access unit.
    #[wire(skip)]
    pub bits: Range<usize>,
    /// The frame can be decoded independently of preceding frames.
    pub usac_independency_flag: bool,
    /// Successfully located entries in UsacDecoderConfig order.
    #[wire(rename = "element")]
    pub elements: Vec<FrameElement>,
    /// Active transform length after any in-band pre-roll change.
    #[wire(skip)]
    core_frame_length: FrameLength,
    /// Reason the element walk ended.
    #[wire(skip)]
    pub end: FrameEnd,
}

fn position(b: &impl MsbBitCursor, end: usize) -> usize {
    end - b.available_bits_up_to(end)
}

impl UsacFrame {
    /// Alignment or the unresolved part of the AU, excluding parsed fields.
    pub fn tail(&self) -> Range<usize> {
        let start = self
            .elements
            .last()
            .map_or(self.bits.start + 1, |e| e.bits().end);
        start..self.bits.end
    }

    fn read(
        b: &mut impl MsbBitCursor,
        context: FrameContext<'_>,
        bits: Range<usize>,
        placement: Placement,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let usac_independency_flag = b.bit(f.usac_independency_flag)?;
        let mut elements = Vec::new();
        let (end, core_frame_length) = loop {
            // Only the first extension can change the active configuration.
            // The nested AU belongs to that same configuration.
            let active = context.after_first(elements.first());
            let index = elements.len();
            let length = active.config.frame_length();
            let Some(slot) = active.config.elements().get(index) else {
                b.align_byte(f.byte_alignment);
                break (FrameEnd::Aligned, length);
            };
            let entry = b.scope_indexed(f.elements, index as u32, |b| match slot {
                Element::Extension(ext) => b.scope(f.extension, |b| {
                    Extension::read(b, ext, active.config, bits.end, placement, index)
                        .map(FrameElement::Extension)
                }),
                _ => b.scope(f.core, |b| {
                    CorePrefix::read(
                        b,
                        slot,
                        active.core(index),
                        usac_independency_flag,
                        bits.end,
                    )
                    .map(FrameElement::Core)
                }),
            })?;
            let stop = match &entry {
                FrameElement::Core(c) if !c.element.is_complete() => {
                    Some((FrameEnd::NeedsPreviousWindow, f.coded_data))
                }
                FrameElement::Core(c)
                    if length.has_sbr() && !matches!(c.element, CoreElement::Lfe(_)) =>
                {
                    Some((FrameEnd::Sbr, f.sbr_data))
                }
                _ => None,
            };
            elements.push(entry);
            if let Some((reason, field)) = stop {
                let remaining = b.available_bits_up_to(bits.end);
                b.bit_range(field, remaining.max(1) as u32)?;
                break (reason, length);
            }
        };
        Ok(Self {
            bits,
            usac_independency_flag,
            elements,
            core_frame_length,
            end,
        })
    }
}

impl WireInspectWith<FrameContext<'_>> for UsacFrame {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        context: FrameContext<'_>,
    ) -> AACCodecResult<Self> {
        let len = c.remaining();
        // Wire bit lengths and effective spans are u32.
        let max = (u32::MAX / 8) as usize;
        if len > max {
            return Err(WireCodecError::LengthOverflow { value: len, max }.into());
        }
        c.msb_bits(Self::F.bits, len, |b| {
            let frame = Self::read(b, context, 0..len * 8, Placement::Current)?;
            // Nested AUs are exact sub_bits. The outer msb_bits cursor
            // also needs an explicit trailing-octet check.
            if b.has_bits(8) {
                return Err(
                    WireCodecError::TrailingBytes(b.available_bits_up_to(len * 8) / 8).into(),
                );
            }
            Ok(frame)
        })
    }
}

impl WireDecodeWith<FrameContext<'_>> for UsacFrame {
    type Error = AACCodecError;
    fn decode_with<B: Buf + Clone>(
        c: &mut ByteReader<B>,
        context: FrameContext<'_>,
    ) -> AACCodecResult<Self> {
        Self::decode_wire_with(c, context)
    }
}
