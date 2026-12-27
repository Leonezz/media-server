//! Smoothing, optional temporal shaping and downmix gain follow both OTT
//! vectors. Their alignment anchor is the first bit of the spatial frame.
use super::{
    BandIndices, DecodeError, Input, Kind, ParameterData, Spatial, Stride, books,
    parameters::Layout,
};
use crate::{
    decode::books::ordered::lookup, mpeg4_configuration::eld_specific_config::TemporalShaping,
};
use wire_codec::{BitCursor, InspectLabel, SyntaxValue, WireSchema};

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
                    TemporalData::read(b, r, mode, u32::from(config.slots))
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

#[derive(Clone, Copy, Debug, Eq, PartialEq, InspectLabel)]
#[inspect(table="aac.ld_mps.smoothing",spec=media_standards::ISO_23003_1_2007,clause="5.2")]
#[repr(u8)]
pub enum SmoothMode {
    Off = 0,
    Previous = 1,
    All = 2,
    Selected = 3,
}

/// Parameter smoothing for one set. A selected-band mask has its own stride.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_smoothing",spec=media_standards::ISO_23003_1_2007,syntax="5.2",semantics="6.1")]
#[wire_scope(smooth_group, doc = "One smoothing group.")]
pub struct Smoothing {
    /// Whether and how to smooth this parameter set.
    #[wire(values=SmoothMode)]
    pub bs_smooth_mode: SmoothMode,
    /// Smoothing time index.
    pub bs_smooth_time: Option<u8>,
    /// Group width for a transmitted smoothing mask.
    #[wire(values=Stride)]
    pub bs_freq_res_stride_smg: Option<Stride>,
    /// Enabled frequency groups, in ascending order.
    pub bs_smg_data: Vec<bool>,
}
impl Smoothing {
    fn read(b: &mut impl BitCursor, r: &mut Input<'_>, bands: usize) -> Result<Self, DecodeError> {
        let f = &Self::F;
        use SmoothMode::*;
        let bs_smooth_mode = r.labeled(b, f.bs_smooth_mode, 2, &[Off, Previous, All, Selected])?;
        let bs_smooth_time = matches!(bs_smooth_mode, All | Selected)
            .then(|| r.read(b, f.bs_smooth_time, 2))
            .transpose()?;
        let bs_freq_res_stride_smg = (bs_smooth_mode == Selected)
            .then(|| Stride::read(b, r, f.bs_freq_res_stride_smg))
            .transpose()?;
        let mut bs_smg_data = Vec::new();
        if let Some(stride) = bs_freq_res_stride_smg {
            for i in 0..stride.groups(bands) {
                bs_smg_data
                    .push(b.scope_indexed(f.smooth_group, i as u32, |b| r.flag(b, f.bs_smg_data))?);
            }
        }
        Ok(Self {
            bs_smooth_mode,
            bs_smooth_time,
            bs_freq_res_stride_smg,
            bs_smg_data,
        })
    }
}

/// The two channel enables precede any guided envelope run data.
#[derive(Clone, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_temporal",spec=media_standards::ISO_23003_1_2007,syntax="5.2",semantics="6.1")]
#[wire_scope(channel_flag, doc = "Temporal shaping option for one stereo output.")]
#[wire_scope(channel_envelope, doc = "Guided envelope for one enabled output.")]
pub struct TemporalData {
    /// Shaping enabled for this output channel.
    pub bs_temp_shape_enable_channel: [bool; 2],
    /// Guided envelopes only, specified as runs of a shape index.
    pub runs: [Vec<ShapeRun>; 2],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, WireSchema)]
#[wire(id="ld_mps_shape_run",spec=media_standards::ISO_23003_1_2007,syntax="Annex A.1",semantics="6.1")]
#[wire_computed(shape_index, doc = "Index of the shape applied to the run.")]
#[wire_computed(slot_count, doc = "Length of the run in time slots.")]
pub struct ShapeRun {
    /// One Huffman symbol gives a shape index and number of time slots.
    pub bs_env_shape_data: (u8, u8),
}

impl TemporalData {
    fn read(
        b: &mut impl BitCursor,
        r: &mut Input<'_>,
        mode: TemporalShaping,
        slots: u32,
    ) -> Result<Self, DecodeError> {
        let f = &Self::F;
        let mut enabled = [false; 2];
        for (i, value) in enabled.iter_mut().enumerate() {
            *value = b.scope_indexed(f.channel_flag, i as u32, |b| {
                r.flag(b, f.bs_temp_shape_enable_channel)
            })?;
        }
        let mut runs = [Vec::new(), Vec::new()];
        if mode == TemporalShaping::Envelope {
            for (channel, out) in runs.iter_mut().enumerate() {
                if !enabled[channel] {
                    continue;
                }
                b.scope_indexed(f.channel_envelope, channel as u32, |b| {
                    let mut left = slots;
                    while left != 0 {
                        let run = b.scope_indexed(f.runs, out.len() as u32, |b| {
                            let f = &ShapeRun::F;
                            let at = r.pos;
                            let code = lookup(books::RESHAPE, r.lookahead());
                            r.bits(b, f.bs_env_shape_data, code.width)?;
                            let (shape, n) = code.symbol;
                            if u32::from(n) > left {
                                return Err(r.invalid(b, f.bs_env_shape_data, at, n));
                            }
                            left -= u32::from(n);
                            b.computed(f.shape_index, || (SyntaxValue::UInt(shape.into()), None));
                            b.computed(f.slot_count, || (SyntaxValue::UInt(n.into()), None));
                            Ok(ShapeRun {
                                bs_env_shape_data: code.symbol,
                            })
                        })?;
                        out.push(run);
                    }
                    Ok::<_, DecodeError>(())
                })?;
            }
        }
        Ok(Self {
            bs_temp_shape_enable_channel: enabled,
            runs,
        })
    }
}
