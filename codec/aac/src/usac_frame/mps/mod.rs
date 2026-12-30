//! ISO/IEC 23003-3:2020 Tables 56–61. The MPEG Surround payload starts at
//! the next bit after eSBR. It has no separate length or byte alignment.
mod parameters;
mod prediction;
mod tsd;
pub use tsd::{TsdData, TsdPhase, TsdTransient};

use super::{AACCodecError, AACCodecResult, ChannelSlot, SbrPrefix, position};
use crate::{
    codebook,
    mpeg4_configuration::usac_specific_config::{FrameLength, Mps212Config, TemporalShaping},
    spatial::{BandIndices, Framing, Kind, ShapeData, Smoothing, SpatialInput, TemporalData},
};
use parameters::ParameterLayout;
pub use parameters::{
    MpsCoding, MpsDifferences, MpsGroup, MpsHuffman, MpsParameterData, TimeReference,
};
use std::ops::Range;
use wire_codec::{FieldSpec, InspectLabel, MsbBitCursor, WireSchema};

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="mps212_data",spec=media_standards::ISO_23003_3_2020,syntax="Table 56",reference(spec=media_standards::ISO_23003_3_2020, clause="Table 58", role=syntax),reference(spec=media_standards::ISO_23003_3_2020,clause="Table 60",role=syntax),semantics="6.2.13.2")]
#[wire_transient(bs_temp_shape_enable, doc = "Presence of the two channel enables.")]
#[wire_transient(
    bs_phase_mode,
    doc = "Presence of the OPD mode and interchannel phase differences."
)]
#[wire_transient(bs_tsd_enable, doc = "Presence of transient steering data.")]
#[wire_scope(temporal, doc = "STP or guided envelopes.")]
#[wire_scope(tsd_data, doc = "Transient steering positions and phases.")]
pub struct Mps212Data {
    /// The spatial payload only, in the enclosing AU's bit coordinates.
    #[wire(skip)]
    pub bits: Range<usize>,
    /// Explicit or inferred parameter set locations.
    pub framing: MpsFraming,
    /// Implied true for an independent USAC frame.
    pub bs_independency_flag: bool,
    /// Channel level differences.
    pub cld: MpsParameterData,
    /// Interchannel correlation.
    pub icc: MpsParameterData,
    /// Interchannel phase differences, when enabled for this frame.
    pub phase: Option<MpsPhase>,
    /// One smoothing choice per high-rate set. Low-rate smoothing is implicitly off.
    pub smoothing: Vec<Smoothing>,
    /// A frame can signal either temporal shaping or transient steering.
    #[wire(skip)]
    pub temporal: Option<MpsTemporal>,
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec=media_standards::ISO_23003_3_2020, syntax="Table 58",semantics="6.2.13.2")]
pub struct MpsPhase {
    /// Enable smoothing of overall phase differences.
    pub bs_opd_smoothing_mode: bool,
    /// The IPD band count comes from the active configuration, including residual bands.
    pub ipd: MpsParameterData,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MpsTemporal {
    Shaping(TemporalData),
    TransientSteering(TsdData),
}

/// Absolute parameter-set end slots. Only variable high-rate framing
/// transmits the positions. The low-rate frame has one implicit set.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name="framing_info",spec=media_standards::ISO_23003_3_2020,syntax="Table 57",reference(spec=media_standards::ISO_23003_7_2022,clause="4.3.10.2.2",role=constraint),semantics="6.2.13.2")]
#[wire_transient(bs_num_param_sets, doc = "Number of entries minus one.")]
#[wire_scope(parameter_set, doc = "One explicitly timed parameter set.")]
pub struct MpsFraming {
    /// Fixed spacing or explicit positions.
    #[wire(values=Framing)]
    pub bs_framing_type: Framing,
    /// Strictly increasing slot numbers in the 32- or 64-slot frame.
    pub bs_param_slot: Vec<u8>,
}

impl MpsFraming {
    const SET_COUNT_BITS: u32 = 3;

    fn read(b: &mut impl MsbBitCursor, slots: u8) -> AACCodecResult<Self> {
        let f = &Self::F;
        let bs_framing_type = Usac.labeled(
            b,
            f.bs_framing_type,
            1,
            &[Framing::Fixed, Framing::Variable],
        )?;
        // Three bits cover one to eight sets. Even the shorter 32-slot
        // frame permits all eight (ISO/IEC 23003-7, 4.3.10.2.2).
        let count = u32::from(b.u8_bits(f.bs_num_param_sets, Self::SET_COUNT_BITS)?) + 1;
        let mut bs_param_slot = Vec::with_capacity(count as usize);
        for i in 0..count {
            let slot = match bs_framing_type {
                Framing::Fixed => ((u32::from(slots) * (i + 1)).div_ceil(count) - 1) as u8,
                Framing::Variable => b.scope_indexed(f.parameter_set, i, |b| {
                    let slot = b.u8_bits(f.bs_param_slot, slots.ilog2())?;
                    if bs_param_slot.last().is_some_and(|prev| *prev >= slot) {
                        return Err(b.field_error(
                            f.bs_param_slot,
                            AACCodecError::InvalidSyntax("MPEG Surround slots must increase"),
                        ));
                    }
                    Ok(slot)
                })?,
            };
            bs_param_slot.push(slot);
        }
        Ok(Self {
            bs_framing_type,
            bs_param_slot,
        })
    }
}

/// Just the last set of each parameter, never entropy groups or AUs.
#[derive(Clone, Default)]
pub(super) struct MpsHistory {
    cld: BandIndices,
    icc: BandIndices,
    ipd: BandIndices,
}

impl<'a> ChannelSlot<'a> {
    pub(super) fn mps(self, sbr: Option<&SbrPrefix>) -> Option<&'a Mps212Config> {
        sbr?.spectrum()?;
        match self {
            Self::Pair(pair) => pair.mps212_config.as_ref(),
            Self::Single(_) | Self::Lfe => None,
        }
    }
}

impl Mps212Data {
    /// Check the shape and ranges of all public vectors before synthesis.
    /// A missing predictor is diagnosed separately from a bad layout.
    pub(super) fn matches_config(&self, config: &Mps212Config, length: FrameLength) -> bool {
        let Some(slots) = length.mps_slots() else {
            return false;
        };
        let ends = &self.framing.bs_param_slot;
        let count = ends.len();
        let bands = usize::from(config.bs_freq_res.bands());
        let valid = |data: &MpsParameterData, kind, width| {
            data.indices.len() == count && data.indices.iter().all(|r| r.matches(kind, width))
        };
        if config.bs_high_rate_mode {
            if !(1..=1 << MpsFraming::SET_COUNT_BITS).contains(&count)
                || self.smoothing.len() != count
                || ends.windows(2).any(|pair| pair[0] >= pair[1])
                || ends[count - 1] >= slots
            {
                return false;
            }
        } else if !self.smoothing.is_empty() || ends.as_slice() != [slots - 1] {
            return false;
        }
        valid(&self.cld, Kind::Cld, bands)
            && valid(&self.icc, Kind::Icc, bands)
            && self.phase.as_ref().is_none_or(|phase| {
                config.bs_phase_coding && valid(&phase.ipd, Kind::Ipd, config.phase_bands().into())
            })
    }

    /// A retained final vector cannot compensate for an unresolved
    /// earlier set when synthesizing the current access unit.
    pub(super) fn resolved(&self) -> bool {
        let count = self.framing.bs_param_slot.len();
        let complete = |data: &MpsParameterData| {
            data.indices.len() == count && data.indices.iter().all(|r| r.values().is_some())
        };
        count != 0
            && complete(&self.cld)
            && complete(&self.icc)
            && self.phase.as_ref().is_none_or(|p| complete(&p.ipd))
    }

    pub(super) fn history(&self, config: &Mps212Config) -> Option<MpsHistory> {
        let bands = usize::from(config.bs_freq_res.bands());
        let phase_bands = usize::from(config.phase_bands());
        let last = |data: &MpsParameterData, kind, count| {
            data.indices
                .last()
                .filter(|row| row.matches(kind, count))
                .cloned()
        };
        Some(MpsHistory {
            cld: last(&self.cld, Kind::Cld, bands)?,
            icc: last(&self.icc, Kind::Icc, bands)?,
            ipd: match &self.phase {
                Some(phase) if config.bs_phase_coding => last(&phase.ipd, Kind::Ipd, phase_bands)?,
                Some(_) => return None,
                // An explicit phase-off frame resets IPD prediction.
                None if config.bs_phase_coding => BandIndices::zeros(phase_bands),
                None => BandIndices::MissingReference,
            },
        })
    }

    pub(super) fn read(
        b: &mut impl MsbBitCursor,
        config: &Mps212Config,
        length: FrameLength,
        independent: bool,
        previous: Option<MpsHistory>,
        end: usize,
    ) -> AACCodecResult<Self> {
        let f = &Self::F;
        let start = position(b, end);
        let slots = length.mps_slots().ok_or(AACCodecError::InvalidSyntax(
            "MPEG Surround requires an SBR frame",
        ))?;
        let bands = usize::from(config.bs_freq_res.bands());
        let framing = if config.bs_high_rate_mode {
            b.scope(f.framing, |b| MpsFraming::read(b, slots))?
        } else {
            MpsFraming {
                bs_framing_type: Framing::Fixed,
                bs_param_slot: vec![slots - 1],
            }
        };
        let bs_independency_flag = independent || b.bit(f.bs_independency_flag)?;
        let layout = ParameterLayout {
            slots: &framing.bs_param_slot,
            independent: bs_independency_flag,
            residual: config.residual.is_some(),
        };
        let previous = previous.unwrap_or_default();
        let mut data = |field, kind, last| {
            b.scope(field, |b| {
                MpsParameterData::read(b, kind, bands, layout, last)
            })
        };
        let cld = data(f.cld, Kind::Cld, &previous.cld)?;
        let icc = data(f.icc, Kind::Icc, &previous.icc)?;
        let phase = if config.bs_phase_coding && b.bit(f.bs_phase_mode)? {
            Some(b.scope(f.phase, |b| {
                let f = &MpsPhase::F;
                let bs_opd_smoothing_mode = b.bit(f.bs_opd_smoothing_mode)?;
                let ipd = b.scope(f.ipd, |b| {
                    MpsParameterData::read(
                        b,
                        Kind::Ipd,
                        config.phase_bands().into(),
                        layout,
                        &previous.ipd,
                    )
                })?;
                Ok::<_, AACCodecError>(MpsPhase {
                    bs_opd_smoothing_mode,
                    ipd,
                })
            })?)
        } else {
            None
        };
        let mut smoothing = Vec::new();
        if config.bs_high_rate_mode {
            smoothing.reserve(layout.slots.len());
            for i in 0..layout.slots.len() {
                smoothing.push(b.scope_indexed(f.smoothing, i as u32, |b| {
                    Smoothing::read(b, &mut Usac, bands)
                })?);
            }
        }
        let shape = config.bs_temp_shape_config;
        let temporal = match shape {
            TemporalShaping::Off => None,
            TemporalShaping::Tsd => b
                .bit(f.bs_tsd_enable)?
                .then(|| {
                    b.scope(f.tsd_data, |b| TsdData::read(b, slots))
                        .map(MpsTemporal::TransientSteering)
                })
                .transpose()?,
            TemporalShaping::Stp | TemporalShaping::Ges => {
                let mode = if shape == TemporalShaping::Ges {
                    ShapeData::GuidedEnvelope
                } else {
                    ShapeData::Flags
                };
                b.bit(f.bs_temp_shape_enable)?
                    .then(|| {
                        b.scope(f.temporal, |b| {
                            TemporalData::read(b, &mut Usac, mode, slots.into())
                        })
                        .map(MpsTemporal::Shaping)
                    })
                    .transpose()?
            }
        };
        Ok(Mps212Data {
            bits: start..position(b, end),
            framing,
            bs_independency_flag,
            cld,
            icc,
            phase,
            smoothing,
            temporal,
        })
    }
}

struct Usac;
impl<B: MsbBitCursor> SpatialInput<B> for Usac {
    type Error = AACCodecError;
    // The AU cursor already knows the position of the offending field.
    type Mark = ();
    fn mark(&self) {}
    fn lookahead(&self, b: &B) -> AACCodecResult<u32> {
        Ok(codebook::lookahead(b)?)
    }
    fn bits(&mut self, b: &mut B, field: FieldSpec, width: u32) -> AACCodecResult<u64> {
        Ok(b.bits(field, width)?)
    }
    fn flag(&mut self, b: &mut B, field: FieldSpec) -> AACCodecResult<bool> {
        Ok(b.bit(field)?)
    }
    fn labeled<T: InspectLabel + Copy>(
        &mut self,
        b: &mut B,
        field: FieldSpec,
        width: u32,
        labels: &[T],
    ) -> AACCodecResult<T> {
        debug_assert_eq!(labels.len(), 1 << width);
        b.try_map_bits(field, width, |v| Ok(labels[v as usize]))
    }
    fn invalid(
        &self,
        b: &mut B,
        field: FieldSpec,
        _: (),
        _: impl Into<i64>,
        reason: &'static str,
    ) -> AACCodecError {
        b.field_error(field, AACCodecError::InvalidSyntax(reason))
    }
}
