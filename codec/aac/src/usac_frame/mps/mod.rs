//! ISO/IEC 23003-3:2020 Tables 56–61. The MPEG Surround payload starts at
//! the next bit after eSBR. It has no separate length or byte alignment.
mod parameters;
mod tsd;
pub use tsd::{TsdData, TsdPhase, TsdTransient};

use super::{AACCodecError, AACCodecResult, position};
use crate::{
    codebook,
    mpeg4_configuration::usac_specific_config::{FrameLength, Mps212Config, TemporalShaping},
    spatial::{Kind, ShapeData, SpatialInput, TemporalData},
};
pub use parameters::{MpsCoding, MpsGroup, MpsHuffman, MpsParameterData};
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
    /// Implied true for an independent USAC frame.
    pub bs_independency_flag: bool,
    /// Channel level differences.
    pub cld: MpsParameterData,
    /// Interchannel correlation.
    pub icc: MpsParameterData,
    /// Interchannel phase differences, when enabled for this frame.
    pub phase: Option<MpsPhase>,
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

/// Prepare the whole layout before consuming a single spatial bit.
pub(super) struct Layout {
    bands: usize,
    phase_bands: Option<usize>,
    slots: u8,
    shape: TemporalShaping,
}

impl Layout {
    pub(super) fn for_frame(config: &Mps212Config, length: FrameLength) -> Option<Self> {
        if config.bs_high_rate_mode {
            return None;
        }
        Some(Self {
            bands: config.bs_freq_res.bands().into(),
            phase_bands: config.bs_phase_coding.then(|| config.phase_bands().into()),
            slots: length.mps_slots()?,
            shape: config.bs_temp_shape_config,
        })
    }

    pub(super) fn read(
        self,
        b: &mut impl MsbBitCursor,
        independent: bool,
        end: usize,
    ) -> AACCodecResult<Mps212Data> {
        let f = &Mps212Data::F;
        let start = position(b, end);
        // A low-rate frame has one implicit parameter set at the last slot.
        let bs_independency_flag = independent || b.bit(f.bs_independency_flag)?;
        let Self {
            bands,
            phase_bands,
            shape,
            slots,
        } = self;
        let mut data = |field, kind| {
            b.scope(field, |b| {
                MpsParameterData::read(b, kind, bands, bs_independency_flag)
            })
        };
        let cld = data(f.cld, Kind::Cld)?;
        let icc = data(f.icc, Kind::Icc)?;
        let phase = if let Some(n) = phase_bands
            && b.bit(f.bs_phase_mode)?
        {
            Some(b.scope(f.phase, |b| {
                let f = &MpsPhase::F;
                let bs_opd_smoothing_mode = b.bit(f.bs_opd_smoothing_mode)?;
                let ipd = b.scope(f.ipd, |b| {
                    MpsParameterData::read(b, Kind::Ipd, n, bs_independency_flag)
                })?;
                Ok::<_, AACCodecError>(MpsPhase {
                    bs_opd_smoothing_mode,
                    ipd,
                })
            })?)
        } else {
            None
        };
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
            bs_independency_flag,
            cld,
            icc,
            phase,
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
