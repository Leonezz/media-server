//! EXT_LDSAC_DATA in an ER raw_data_block(). Offsets stay relative to the
//! original AAC sample even when the data starts in the middle of an octet.
mod books;
mod entropy;
mod parameters;
mod prediction;
mod shaping;

pub use shaping::{FrameTail, ShapeRun, SmoothMode, Smoothing, TemporalData};

pub use entropy::{Differential, Direction, Pair, PairSymbol, Scheme, Single, Vector};
pub use parameters::{DataMode, Encoding, Group, ParameterData, Pcm, Stride};

use super::{DecodeError, ExtensionPayload, Input};
use crate::mpeg4_configuration::eld_specific_config::LdSpatialConfig;
use parameters::Kind;
pub use prediction::BandIndices;
use prediction::History;
use std::ops::Range;
use wire_codec::{BitCursor, InspectLabel, WireSchema};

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
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("incomplete LD-MPS bs_smooth_mode at bit {bit} ({remaining} bits remain)")]
pub struct MissingSmoothing {
    pub bit: usize,
    pub remaining: u8,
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

/// Bound to one sample configuration. Only a committed raw block replaces
/// the retained predictors. Earlier extensions in this block are provisional.
pub(in crate::decode::syntax) struct State<'a> {
    config: &'a LdSpatialConfig,
    history: History,
}

impl<'a> State<'a> {
    pub(in crate::decode::syntax) fn new(config: &'a LdSpatialConfig) -> Self {
        Self {
            config,
            history: History::default(),
        }
    }

    pub(in crate::decode::syntax) fn reset(&mut self) {
        self.history = History::default();
    }

    pub(in crate::decode::syntax) fn advance(&mut self, extensions: &[ExtensionPayload]) {
        self.history = History::last(extensions).unwrap_or_default();
    }

    pub(super) fn read(
        &self,
        b: &mut impl BitCursor,
        input: &mut Input<'_>,
        extensions: &[ExtensionPayload],
    ) -> Result<SpatialData, DecodeError> {
        let config = self.config;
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
            Some(b.scope(f.spatial_frame, |b| {
                SpatialFrame::read(b, input, config, earlier.as_ref().unwrap_or(&self.history))
            })?)
        } else {
            None
        };
        let complete = spatial_frame
            .as_ref()
            .is_some_and(|frame| frame.tail.is_ok())
            && config.additional.other_byte.is_empty();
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
        config: &LdSpatialConfig,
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
        let slots = config.time_slots();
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
            bands: config.bs_freq_res.bands(),
            count: bs_param_slot.len(),
            independent: bs_independency_flag,
        };
        let ott_cld = b.scope(f.ott_cld, |b| {
            ParameterData::read(b, input, Kind::Cld, layout, &history.cld)
        })?;
        let ott_icc = b.scope(f.ott_icc, |b| {
            ParameterData::read(b, input, Kind::Icc, layout, &history.icc)
        })?;
        // Some AudioToolbox frames end with zero or one padding bit here.
        // Keep the decoded OTT and SBR predictors. The failed scope records
        // the exact missing field even when no bits remain to mark opaque.
        // Never borrow an AAC alignment bit or infer a smoothing value.
        let remaining = input.limit - input.pos;
        let tail = if remaining == 0 || (remaining == 1 && input.lookahead() >> 31 == 0) {
            b.scope(f.tail, |_| {
                Err(MissingSmoothing {
                    bit: input.pos,
                    remaining: remaining as u8,
                })
            })
        } else {
            Ok(b.scope(f.tail, |b| {
                FrameTail::read(b, input, config, start, layout, &history.gain)
            })?)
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
