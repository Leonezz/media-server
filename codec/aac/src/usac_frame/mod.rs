//! One octet-bounded USAC access unit (ISO/IEC 23003-3 §5.3).
//! Element positions are configuration slots, including absent extensions.
//! Never search through unresolved entropy or enhancement data for a later slot.
mod avq;
mod core;
mod extension;
mod fd;
mod history;
mod lpd;
mod mps;
mod pre_roll;
mod sbr;
mod spectral;
mod synthesis;
#[cfg(test)]
mod tests;

use bytes::Buf;
use std::{ops::Range, sync::Arc};
use wire_codec::{
    BitRead, ByteCursor, ByteReader, MsbBitCursor, StructSchema, WireCodecError, WireDecodeWith,
    WireInspectWith, WireSchema,
};

#[cfg(feature = "decode")]
pub(crate) use self::{fd::BandTable, history::Side};
pub use crate::mpeg4_configuration::sbr_header::SbrFrequencies;
pub use crate::sbr::{
    DifferentialCoding, EnvelopeBalance, EnvelopeGrid, EnvelopeLevel, FrameClass, Harmonics,
    InverseFilterMode, InverseFiltering, NoiseBalance, NoiseLevel, SbrScaleFactors, SbrStart,
};
pub use crate::spatial::{
    BandIndices, DataMode, Direction, Framing, Pair as MpsPair, PairSequence, PairSymbol,
    Pcm as MpsPcm, Scheme, ShapeRun, Single as MpsSingle, SmoothMode, Smoothing, Stride,
    TemporalData, TimePairs, Vector as MpsVector,
};
pub use crate::transform::{TransformShape, WindowSequence};
use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::usac_specific_config::{Channel, ChannelPair, Element, UsacConfig},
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
pub use history::{FrameContext, SyntaxHistory, SynthesisHistory};
pub use lpd::{
    AcelpCoreMode, AcelpFrame, AcelpGainIndex, AcelpIndex, AcelpInnovation, AcelpMeanEnergy,
    AcelpPulse, AcelpSubframe, Division, FdTransition, LineSpectrum, LpCoefficients, LpcBoundary,
    LpcData, LpcFilter, LpcMode, LpcSet, LpcSpectra, LpdBlock, LpdCoding, LpdMode, LpdPrefix,
    LpdTail, PitchIndex, PitchLag, TcxHeader,
};
pub use mps::{
    Mps212Data, MpsCoding, MpsDifferences, MpsFraming, MpsGroup, MpsHuffman, MpsParameterData,
    MpsPhase, MpsTemporal, TimeReference, TsdData, TsdPhase, TsdTransient,
};
pub use pre_roll::{AudioPreRoll, EmbeddedConfig};
pub use sbr::{
    EnvelopeData, HarmonicPatching, HeaderSource, InterTesMode, Patching, PvcDivision, PvcEnvelope,
    PvcGrid, PvcLength, PvcMode, PvcSegment, SbrChannels, SbrEnvelope, SbrGrid, SbrHeader, SbrInfo,
    SbrParameters, SbrPayload, SbrPrefix, SbrProgress, SbrSinusoids, SbrSpectralData, SbrTiming,
    SbrUpdate,
};
pub use spectral::{SpectralPair, SpectralWindow, Spectrum};
pub use synthesis::{SynthesisEntry, SynthesisLimit, SynthesisPriming, UnsupportedTool};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Current,
    PreRoll,
}

/// Only core-bearing slots can reach the core reader.
#[derive(Clone, Copy)]
enum ChannelSlot<'a> {
    Single(&'a Channel),
    Pair(&'a ChannelPair),
    Lfe,
}

/// Each entry is the syntax available at this exact configuration index.
/// The last core can be partial when its arithmetic history is missing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameElement {
    Channel {
        core: CorePrefix,
        sbr: Option<Box<SbrPrefix>>,
        mps: Option<Box<Mps212Data>>,
    },
    Extension(Extension),
}

impl FrameElement {
    pub fn bits(&self) -> Range<usize> {
        match self {
            Self::Channel { core, sbr, mps } => {
                let end = mps
                    .as_ref()
                    .map(|p| p.bits.end)
                    .or_else(|| sbr.as_ref().map(|p| p.bits.end))
                    .unwrap_or(core.bits.end);
                core.bits.start..end
            }
            Self::Extension(ext) => ext.bits.clone(),
        }
    }
}

/// How far the element walk progressed. An aligned AU can still contain
/// separately delimited extension payloads belonging to another decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameEnd {
    Aligned,
    NeedsPreviousWindow,
    NeedsPreviousSbrInfo,
    NeedsPreviousSbrHeader,
}

/// All bit ranges, including pre-roll children, are in outer AU coordinates.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "usac_frame", spec = media_standards::ISO_23003_3_2020, syntax = "Table 21", semantics = "6.2.2")]
#[wire_scope(access_unit, local, doc = "One bounded USAC access unit.")]
#[wire_scope(bits, local, doc = "Bits reached by the USAC syntax reader.")]
#[wire_scope(core, doc = "Core channel data in this element.")]
#[wire_scope(usac_sbr_data, doc = "SBR channel data after this core.")]
#[wire_scope(mps212_data, doc = "MPEG Surround parameters after SBR.")]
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
#[wire_opaque(sbr_data, doc = "Unresolved SBR payload and subsequent elements.")]
pub struct UsacFrame {
    /// The entire bounded access unit.
    #[wire(skip)]
    pub bits: Range<usize>,
    /// The frame can be decoded independently of preceding frames.
    pub usac_independency_flag: bool,
    /// Successfully located entries in UsacDecoderConfig order.
    #[wire(rename = "element")]
    pub elements: Vec<FrameElement>,
    /// Complete effective slot layout, including any unread suffix.
    #[wire(skip)]
    layout: Arc<history::FrameLayout>,
    /// Input slot layout, only when the pre-roll changes the active config.
    #[wire(skip)]
    replaced_layout: Option<Arc<history::FrameLayout>>,
    /// Reason the element walk ended.
    #[wire(skip)]
    pub end: FrameEnd,
}

fn position(b: &impl MsbBitCursor, end: usize) -> usize {
    end - b.available_bits_up_to(end)
}

impl UsacFrame {
    /// The byte scope owns the complete AU even if a transition check
    /// ends the inner bit scope before the last element.
    pub fn is_contextual(node: &wire_codec::SyntaxNode) -> bool {
        node.desc == Self::F.access_unit.descriptor()
    }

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
        let end = loop {
            // Only the first extension can change the active configuration.
            // The nested AU belongs to that same configuration.
            let active = context.after_first(elements.first());
            let index = elements.len();
            let Some(slot) = active.config.elements().get(index) else {
                b.align_byte(f.byte_alignment);
                break FrameEnd::Aligned;
            };
            let entry = b.scope_indexed(f.elements, index as u32, |b| {
                let slot = match slot {
                    Element::Extension(ext) => {
                        return b.scope(f.extension, |b| {
                            Extension::read(b, ext, active.config, bits.end, placement, index)
                                .map(FrameElement::Extension)
                        });
                    }
                    Element::Single(ch) => ChannelSlot::Single(ch),
                    Element::Pair(pair) => ChannelSlot::Pair(pair),
                    Element::Lfe => ChannelSlot::Lfe,
                };
                let core = b.scope(f.core, |b| {
                    CorePrefix::read(
                        b,
                        slot,
                        active.core(index),
                        usac_independency_flag,
                        bits.end,
                    )
                })?;
                let sbr = if core.element.is_complete()
                    && let Some(config) = slot.sbr()
                {
                    Some(b.scope(f.usac_sbr_data, |b| {
                        SbrPrefix::read(
                            b,
                            config,
                            active.config,
                            usac_independency_flag,
                            active.sbr(index).as_ref(),
                            bits.end,
                        )
                        .map(Box::new)
                    })?)
                } else {
                    None
                };
                let mps = if sbr.as_ref().and_then(|p| p.spectrum()).is_some()
                    && let ChannelSlot::Pair(pair) = slot
                    && let Some(config) = &pair.mps212_config
                {
                    Some(b.scope(f.mps212_data, |b| {
                        Mps212Data::read(
                            b,
                            config,
                            active.config.frame_length(),
                            usac_independency_flag,
                            active.mps(index),
                            bits.end,
                        )
                        .map(Box::new)
                    })?)
                } else {
                    None
                };
                Ok(FrameElement::Channel { core, sbr, mps })
            })?;
            let stop = match &entry {
                FrameElement::Channel { core, .. } if !core.element.is_complete() => {
                    Some((FrameEnd::NeedsPreviousWindow, f.coded_data))
                }
                FrameElement::Channel { sbr: Some(sbr), .. } => match &sbr.progress {
                    SbrProgress::NeedsPreviousInfo => {
                        Some((FrameEnd::NeedsPreviousSbrInfo, f.sbr_data))
                    }
                    SbrProgress::NeedsPreviousHeader(_) => {
                        Some((FrameEnd::NeedsPreviousSbrHeader, f.sbr_data))
                    }
                    SbrProgress::Spectral(_) => None,
                },
                _ => None,
            };
            elements.push(entry);
            if let Some((reason, field)) = stop {
                let remaining = b.available_bits_up_to(bits.end);
                b.bit_range(field, remaining.max(1) as u32)?;
                break reason;
            }
        };
        let replaced_layout = context
            .replaces_config(elements.first())
            .then(|| context.layout());
        let layout = context.after_first(elements.first()).layout();
        Ok(Self {
            bits,
            usac_independency_flag,
            elements,
            layout,
            replaced_layout,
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
        c.scope(Self::F.access_unit, |c| {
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
