//! STP channel enables and GES run lengths for two output channels.
use super::{SpatialInput, books};
use crate::codebook::ordered::lookup;
use wire_codec::{BitCursor, SyntaxValue, WireSchema};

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
