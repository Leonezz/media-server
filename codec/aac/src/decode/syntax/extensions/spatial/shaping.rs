//! Smoothing, optional temporal shaping and downmix gain follow both OTT
//! vectors. Their alignment anchor is the first bit of the spatial frame.
use super::{
    BandIndices, DecodeError, Input, Kind, ParameterData, Smoothing, Spatial, TemporalData,
    parameters::Layout,
};
use crate::{mpeg4_configuration::eld_specific_config::TemporalShaping, spatial::ShapeData};
use wire_codec::{BitCursor, WireSchema};

/// Remainder of a spatial frame with the active stereo configuration.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_tail",spec=media_standards::ISO_23003_2_2018,syntax="Annex B",semantics="Annex B")]
#[wire_transient(
    bs_temp_shape_enable,
    doc = "Enable temporal shaping, represented by temporal data presence."
)]
#[wire_transient(
    spatial_alignment,
    doc = "Alignment relative to the beginning of the spatial frame."
)]
pub struct FrameTail {
    /// Parameter smoothing for every transmitted set.
    pub smoothing: Vec<Smoothing>,
    /// Shaping choices for the left and right outputs, if enabled.
    pub temporal: Option<TemporalData>,
    /// Gain indices for a non-standard downmix, when signalled.
    pub arbitrary_downmix: Option<ParameterData>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum TailError {
    #[error(transparent)]
    Missing(#[from] super::MissingSmoothing),
    #[error(transparent)]
    Decode(#[from] DecodeError),
}

impl FrameTail {
    pub(super) fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        config: &Spatial,
        start: usize,
        layout: Layout,
        gain: &BandIndices,
    ) -> Result<Self, TailError> {
        let f = &Self::F;
        let Layout { count, bands, .. } = layout;
        let mut smoothing = Vec::with_capacity(count);
        for i in 0..count {
            // AudioToolbox can end the payload before the first or the
            // second mode. Leave the final zero bit in the spatial payload,
            // preserve every completed set and never borrow AAC alignment.
            let remaining = r.limit - r.pos;
            if remaining == 0 || (remaining == 1 && r.lookahead() >> 31 == 0) {
                return Err(super::MissingSmoothing {
                    bit: r.pos,
                    remaining: remaining as u8,
                    completed: smoothing,
                }
                .into());
            }
            smoothing
                .push(b.scope_indexed(f.smoothing, i as u32, |b| Smoothing::read(b, r, bands))?);
        }
        let stereo = &config.stereo;
        let mode = stereo.bs_temp_shape_config;
        let temporal =
            if mode != TemporalShaping::NoWhitening && r.flag(b, f.bs_temp_shape_enable)? {
                Some(b.scope(f.temporal, |b| {
                    let shape = if mode == TemporalShaping::Envelope {
                        ShapeData::GuidedEnvelope
                    } else {
                        ShapeData::Flags
                    };
                    TemporalData::read(b, r, shape, u32::from(config.slots))
                })?)
            } else {
                None
            };
        let arbitrary_downmix = if stereo.bs_arbitrary_downmix {
            Some(b.scope(f.arbitrary_downmix, |b| {
                ParameterData::read(b, r, Kind::Cld, layout, gain)
            })?)
        } else {
            None
        };
        let consumed = r.pos - start;
        let pad = consumed.next_multiple_of(8) - consumed;
        if pad != 0 {
            r.bits(b, f.spatial_alignment, pad as u32)?;
        }
        Ok(Self {
            smoothing,
            temporal,
            arbitrary_downmix,
        })
    }
}
