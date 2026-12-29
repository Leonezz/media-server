//! EXT_LDSAC_DATA in an ER raw_data_block(). Offsets stay relative to the
//! original AAC sample even when the data starts in the middle of an octet.
mod entropy;
mod parameters;
mod prediction;
mod shaping;

use super::{DecodeError, ExtensionPayload, Input};
use crate::raw_data_block::low_delay::Spatial;
pub use crate::spatial::{
    DataMode, Direction, Pair, PairSymbol, Pcm, Scheme, ShapeRun, Single, Stride, TemporalData,
    Vector,
};
use crate::spatial::{Kind, SpatialInput};
pub use entropy::Differential;
pub use parameters::{Encoding, Group, ParameterData};
pub use prediction::BandIndices;
pub(in crate::decode) use prediction::History;
pub use shaping::{FrameTail, SmoothMode, Smoothing};
use std::ops::Range;
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireSchema};

impl<B: BitCursor> SpatialInput<B> for Input<'_> {
    type Error = DecodeError;
    type Mark = usize;
    fn mark(&self) -> usize {
        self.pos
    }
    fn lookahead(&self, _: &B) -> Result<u32, DecodeError> {
        Ok(self.lookahead())
    }
    fn bits(&mut self, b: &mut B, field: FieldSpec, width: u32) -> Result<u64, DecodeError> {
        self.bits(b, field, width)
    }
    fn flag(&mut self, b: &mut B, field: FieldSpec) -> Result<bool, DecodeError> {
        self.flag(b, field)
    }
    fn labeled<T: InspectLabel + Copy>(
        &mut self,
        b: &mut B,
        field: FieldSpec,
        width: u32,
        labels: &[T],
    ) -> Result<T, DecodeError> {
        self.labeled(b, field, width, labels)
    }
    fn invalid(
        &self,
        b: &mut B,
        field: FieldSpec,
        at: usize,
        value: impl Into<i64>,
        _: &'static str,
    ) -> DecodeError {
        self.invalid(b, field, at, value)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, InspectLabel)]
#[inspect(table = "aac.ld_mps.anc_type", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum AncillaryType {
    Frame = 0,
    HeaderAndFrame = 1,
    #[inspect(value = 2, status = reserved)]
    Reserved2 = 2,
    #[inspect(value = 3, status = reserved)]
    Reserved3 = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, InspectLabel)]
#[inspect(table = "aac.ld_mps.segment", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum Segment {
    Continue = 0,
    Stop = 1,
    Start = 2,
    Complete = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, InspectLabel)]
#[inspect(table = "aac.ld_mps.framing", spec = media_standards::ISO_23003_2_2018, clause = "Annex B")]
#[repr(u8)]
pub enum Framing {
    Fixed = 0,
    Variable = 1,
}

/// Low-delay MPEG Surround ancillary data inside a single AAC extension.
#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_23003_2_2018, syntax = "Annex B", semantics = "Annex B")]
#[wire_opaque(
    spatial_payload,
    doc = "Bits awaiting reassembly, a new configuration or additional syntax."
)]
pub struct SpatialData {
    /// Content of the ancillary data block.
    #[wire(values=AncillaryType)]
    pub anc_type: AncillaryType,
    /// Position of this segment in the ancillary data block.
    #[wire(values=Segment)]
    pub anc_start_stop: Segment,
    /// A complete spatial frame using the sample-bound configuration.
    pub spatial_frame: Option<SpatialFrame>,
    /// Unresolved spatial-layer bits. A complete parse ends before the
    /// next AAC extension, even when the frame starts mid-octet.
    #[wire(skip)]
    pub spatial_payload: Range<usize>,
}

/// The complete OTT payload ended without room for a smoothing mode.
/// Retain this condition separately from a normal frame with smoothing off.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("incomplete LD-MPS bs_smooth_mode at bit {bit} ({remaining} bits remain)")]
pub struct MissingSmoothing {
    pub bit: usize,
    pub remaining: u8,
    /// Earlier smoothing modes still belong to their original sets.
    pub completed: Vec<Smoothing>,
}

/// Transmitted parameters and any indices established by this coded run.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_frame",spec = media_standards::ISO_23003_2_2018, syntax = "Annex B", semantics = "Annex B")]
#[wire_transient(
    bs_num_param_sets,
    doc = "Number of LD parameter sets minus one, derived from the slot count."
)]
#[wire_scope(parameter_set, doc = "One explicitly timed parameter set.")]
pub struct SpatialFrame {
    /// Fixed divisions of the spatial frame or explicit time slots.
    #[wire(values=Framing)]
    pub bs_framing_type: Framing,
    /// End slot of each set, inclusive. Fixed framing implies these values.
    pub bs_param_slot: Vec<u8>,
    /// Whether parameter decoding is independent of prior spatial frames.
    pub bs_independency_flag: bool,
    /// Channel level differences of the one-to-two box.
    pub ott_cld: ParameterData,
    /// Inter-channel correlations of the same box.
    pub ott_icc: ParameterData,
    /// Smoothing, optional temporal shaping and downmix gain.
    pub tail: Result<FrameTail, MissingSmoothing>,
}

/// Earlier extensions in this block are provisional. Predictor ownership
/// stays with the syntax cursor or the synthesis transaction.
#[derive(Clone, Copy)]
pub(in crate::decode::syntax) struct Context<'a> {
    pub(in crate::decode::syntax) config: Spatial,
    pub(in crate::decode::syntax) history: Option<&'a History>,
}

impl Context<'_> {
    pub(super) fn read(
        &self,
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        extensions: &[ExtensionPayload],
    ) -> Result<SpatialData, DecodeError> {
        let config = &self.config;
        let f = &SpatialData::F;
        use AncillaryType::*;
        let anc_type = input.labeled(
            b,
            f.anc_type,
            2,
            &[Frame, HeaderAndFrame, Reserved2, Reserved3],
        )?;
        use Segment::*;
        let anc_start_stop =
            input.labeled(b, f.anc_start_stop, 2, &[Continue, Stop, Start, Complete])?;
        input.reserve(b, f.spatial_payload, 1)?;
        let spatial_frame = if (anc_type, anc_start_stop) == (Frame, Complete) {
            let earlier = History::last(extensions);
            let empty = History::default();
            Some(b.scope(f.spatial_frame, |b| {
                SpatialFrame::read(
                    b,
                    input,
                    config,
                    earlier.as_ref().or(self.history).unwrap_or(&empty),
                )
            })?)
        } else {
            None
        };
        let complete = spatial_frame
            .as_ref()
            .is_some_and(|frame| frame.tail.is_ok())
            && !config.extended;
        let spatial_payload = input.pos..if complete { input.pos } else { input.limit };
        if !spatial_payload.is_empty() {
            b.bit_range(f.spatial_payload, spatial_payload.len() as u32)?;
            input.pos = spatial_payload.end;
        }
        Ok(SpatialData {
            anc_type,
            anc_start_stop,
            spatial_frame,
            spatial_payload,
        })
    }
}

impl SpatialFrame {
    pub(in crate::decode::syntax) fn needs_history(&self) -> bool {
        let unresolved = |data: &ParameterData| {
            (!self.bs_independency_flag || data.bs_data_mode.first() == Some(&DataMode::New))
                && data.indices.contains(&BandIndices::MissingReference)
        };
        unresolved(&self.ott_cld)
            || unresolved(&self.ott_icc)
            || self
                .tail
                .as_ref()
                .is_ok_and(|tail| tail.arbitrary_downmix.as_ref().is_some_and(unresolved))
    }

    fn read(
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        config: &Spatial,
        history: &History,
    ) -> Result<Self, DecodeError> {
        let start = input.pos;
        let f = &Self::F;
        let bs_framing_type = input.labeled(
            b,
            f.bs_framing_type,
            1,
            &[Framing::Fixed, Framing::Variable],
        )?;
        let slots = u32::from(config.slots);
        let count_bit = input.pos;
        let coded = input.read(b, f.bs_num_param_sets, 1)?;
        let count = u32::from(coded) + 1;
        if count > slots {
            return Err(input.invalid(b, f.bs_num_param_sets, count_bit, coded));
        }
        let mut bs_param_slot = Vec::with_capacity(count as usize);
        // LD uses absolute positions. Fixed framing has no transmitted
        // positions, even when the number of slots is odd.
        for index in 0..count {
            let slot = match bs_framing_type {
                Framing::Fixed => (slots * (index + 1) / count - 1) as u8,
                Framing::Variable if slots == 1 => 0,
                Framing::Variable => b.scope_indexed(f.parameter_set, index, |b| {
                    let at = input.pos;
                    let width = slots.next_power_of_two().ilog2();
                    let slot = input.read(b, f.bs_param_slot, width)?;
                    if u32::from(slot) >= slots
                        || bs_param_slot.last().is_some_and(|&prev| prev >= slot)
                    {
                        return Err(input.invalid(b, f.bs_param_slot, at, slot));
                    }
                    Ok(slot)
                })?,
            };
            bs_param_slot.push(slot);
        }
        let bs_independency_flag = input.flag(b, f.bs_independency_flag)?;
        let layout = parameters::Layout {
            bands: config.resolution.bands(),
            count: bs_param_slot.len(),
            independent: bs_independency_flag,
        };
        let ott_cld = b.scope(f.ott_cld, |b| {
            ParameterData::read(b, input, Kind::Cld, layout, &history.cld)
        })?;
        let ott_icc = b.scope(f.ott_icc, |b| {
            ParameterData::read(b, input, Kind::Icc, layout, &history.icc)
        })?;
        let tail = match b.scope(f.tail, |b| {
            FrameTail::read(b, input, config, start, layout, &history.gain)
        }) {
            Ok(tail) => Ok(tail),
            Err(shaping::TailError::Missing(e)) => Err(e),
            Err(shaping::TailError::Decode(e)) => return Err(e),
        };
        Ok(Self {
            bs_framing_type,
            bs_param_slot,
            bs_independency_flag,
            ott_cld,
            ott_icc,
            tail,
        })
    }
}
