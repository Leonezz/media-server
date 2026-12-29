//! ISO/IEC 23003-3:2020 Tables 56–60. The MPEG Surround payload starts at
//! the next bit after eSBR. It has no separate length or byte alignment.
mod parameters;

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
    /// Enabled STP or guided envelope data.
    pub temporal: Option<TemporalData>,
}

/// Prepare the whole layout before consuming a single spatial bit.
pub(super) struct Layout {
    bands: usize,
    slots: u8,
    shape: Option<ShapeData>,
}

impl Layout {
    pub(super) fn for_frame(config: &Mps212Config, length: FrameLength) -> Option<Self> {
        if config.bs_high_rate_mode || config.bs_phase_coding {
            return None;
        }
        let shape = match config.bs_temp_shape_config {
            TemporalShaping::Off => None,
            TemporalShaping::Stp => Some(ShapeData::Flags),
            TemporalShaping::Ges => Some(ShapeData::GuidedEnvelope),
            TemporalShaping::Tsd => return None,
        };
        Some(Self {
            bands: config.bs_freq_res.bands().into(),
            slots: length.mps_slots()?,
            shape,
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
        let temporal = if let Some(shape) = shape
            && b.bit(f.bs_temp_shape_enable)?
        {
            Some(b.scope(f.temporal, |b| {
                TemporalData::read(b, &mut Usac, shape, slots.into())
            })?)
        } else {
            None
        };
        Ok(Mps212Data {
            bits: start..position(b, end),
            bs_independency_flag,
            cld,
            icc,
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
