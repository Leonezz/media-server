//! Parameter smoothing and STP / GES shaping for two output channels.
use super::{SpatialInput, Stride, books};
use crate::codebook::ordered::lookup;
use wire_codec::{BitCursor, InspectLabel, SyntaxValue, WireSchema};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShapeData {
    Flags,
    GuidedEnvelope,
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
    pub(crate) fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        mode: ShapeData,
        slots: u32,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        let mut enabled = [false; 2];
        for (i, value) in enabled.iter_mut().enumerate() {
            *value = b.scope_indexed(f.channel_flag, i as u32, |b| {
                r.flag(b, f.bs_temp_shape_enable_channel)
            })?;
        }
        let mut runs = [Vec::new(), Vec::new()];
        if mode == ShapeData::GuidedEnvelope {
            for (channel, out) in runs.iter_mut().enumerate() {
                if !enabled[channel] {
                    continue;
                }
                b.scope_indexed(f.channel_envelope, channel as u32, |b| {
                    let mut left = slots;
                    while left != 0 {
                        let run = b.scope_indexed(f.runs, out.len() as u32, |b| {
                            let f = &ShapeRun::F;
                            let at = r.mark();
                            let code = lookup(books::RESHAPE, r.lookahead(b)?);
                            r.bits(b, f.bs_env_shape_data, code.width)?;
                            let (shape, n) = code.symbol;
                            if u32::from(n) > left {
                                return Err(r.invalid(
                                    b,
                                    f.bs_env_shape_data,
                                    at,
                                    n,
                                    "MPEG Surround shape run crosses frame boundary",
                                ));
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
                    Ok::<_, R::Error>(())
                })?;
            }
        }
        Ok(Self {
            bs_temp_shape_enable_channel: enabled,
            runs,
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
#[wire(id="ld_mps_smoothing",spec=media_standards::ISO_23003_1_2007,syntax="5.2",reference(spec=media_standards::ISO_23003_3_2020,clause="Table 59",role=syntax),semantics="6.1")]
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
    pub(crate) fn read<B: BitCursor, R: SpatialInput<B>>(
        b: &mut B,
        r: &mut R,
        bands: usize,
    ) -> Result<Self, R::Error> {
        let f = &Self::F;
        use SmoothMode::*;
        let bs_smooth_mode = r.labeled(b, f.bs_smooth_mode, 2, &[Off, Previous, All, Selected])?;
        let bs_smooth_time = matches!(bs_smooth_mode, All | Selected)
            .then(|| r.bits(b, f.bs_smooth_time, 2).map(|v| v as u8))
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
