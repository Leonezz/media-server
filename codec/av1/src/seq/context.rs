//! Syntax retained by a sequence header for decoding later frame headers.
use wire_codec::{BitCursor, BitWrite, MsbBitWriter, WireSchema};

use super::{
    Av1InitialDisplayDelay, Av1Level, Av1OperatingPointIdc, Av1OperatingPointIndex,
    Av1SequenceHeader, Av1Tier,
};
use crate::errors::{Av1CodecError, Av1CodecResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Av1TimingInfo {
    pub num_units_in_display_tick: u32,
    pub time_scale: u32,
    pub num_ticks_per_picture_minus_1: Option<u32>,
    pub decoder_model: Option<Av1DecoderModel>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Av1DecoderModel {
    pub buffer_delay_length: u8,
    pub num_units_in_decoding_tick: u32,
    pub buffer_removal_time_length: u8,
    pub frame_presentation_time_length: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "operating_parameters_info", spec = media_standards::AV1, syntax = "5.5.5", semantics = "6.4.5")]
pub struct Av1BufferDelay {
    /// Smoothing buffer decoder delay for this operating point.
    #[wire(rename = "decoder_buffer_delay")]
    pub decoder: u32,
    /// Smoothing buffer encoder delay for this operating point.
    #[wire(rename = "encoder_buffer_delay")]
    pub encoder: u32,
    /// Low delay mode of the smoothing buffer.
    #[wire(rename = "low_delay_mode_flag")]
    pub low_delay_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "operating_point", spec = media_standards::AV1, syntax = "5.5.1", semantics = "6.4.1")]
pub struct Av1OperatingPoint {
    /// Temporal and spatial layer mask, or zero for the entire sequence.
    #[wire(rename = "operating_point_idc")]
    pub idc: Av1OperatingPointIdc,
    /// Level index of the selected substream.
    #[wire(rename = "seq_level_idx_0")]
    pub level: Av1Level,
    /// Tier, inferred as Main below level 4.0.
    #[wire(rename = "seq_tier_0")]
    pub tier: Av1Tier,
    #[wire(skip)]
    pub buffer_delay: Option<Av1BufferDelay>,
    /// Number of decoded frames required before initial display, minus one.
    #[wire(rename = "initial_display_delay_minus_1_0")]
    pub initial_display_delay: Option<Av1InitialDisplayDelay>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Av1ToolChoice {
    #[default]
    Disabled,
    Enabled,
    PerFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Av1FrameIdLengths {
    pub delta: u8,
    pub additional: u8,
}

/// The first operating point's level, tier and display delay are stored
/// directly on the sequence. Use `operating_points` to iterate all points.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Av1SequenceTools {
    pub timing: Option<Av1TimingInfo>,
    pub operating_point_idc_0: Av1OperatingPointIdc,
    pub buffer_delay_0: Option<Av1BufferDelay>,
    pub additional_operating_points: Vec<Av1OperatingPoint>,
    /// Non-minimal frame_width_bits / frame_height_bits from the bitstream.
    /// None selects the smallest widths capable of holding the maxima.
    pub dimension_bits: Option<[u8; 2]>,
    pub frame_id_lengths: Option<Av1FrameIdLengths>,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_interintra_compound: bool,
    pub enable_masked_compound: bool,
    pub enable_warped_motion: bool,
    pub enable_dual_filter: bool,
    /// Zero when order hints are disabled, otherwise 1..=8.
    pub order_hint_bits: u8,
    pub enable_jnt_comp: bool,
    pub enable_ref_frame_mvs: bool,
    pub screen_content_tools: Av1ToolChoice,
    pub integer_mv: Av1ToolChoice,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
}

impl Av1SequenceHeader {
    pub fn operating_points(&self) -> impl Iterator<Item = Av1OperatingPoint> + '_ {
        std::iter::once(Av1OperatingPoint {
            idc: self.tools.operating_point_idc_0,
            level: self.seq_level_idx_0,
            tier: self.seq_tier_0,
            initial_display_delay: self.initial_display_delay_minus_1_0,
            buffer_delay: self.tools.buffer_delay_0,
        })
        .chain(self.tools.additional_operating_points.iter().copied())
    }

    pub(super) fn write_operating_points(&self, bw: &mut MsbBitWriter) -> Av1CodecResult<()> {
        let timing = self.tools.timing;
        let model = timing.and_then(|t| t.decoder_model);
        let has_delay = self
            .operating_points()
            .any(|op| op.initial_display_delay.is_some());
        let count = self.tools.additional_operating_points.len();
        if self.reduced_still_picture_header {
            if timing.is_some()
                || self.seq_tier_0.is_high()
                || has_delay
                || count != 0
                || self.tools.operating_point_idc_0 != Av1OperatingPointIdc::ALL
                || self.tools.buffer_delay_0.is_some()
            {
                return Err(invalid("reduced_still_picture_header"));
            }
            bw.write_bits(5, u64::from(self.seq_level_idx_0.get()))?;
            return Ok(());
        }
        if count > usize::from(Av1OperatingPointIndex::MAX) {
            return Err(invalid("operating_points_cnt_minus_1"));
        }
        bw.write_bit(timing.is_some());
        if let Some(t) = timing {
            bw.write_bits(32, u64::from(t.num_units_in_display_tick))?;
            bw.write_bits(32, u64::from(t.time_scale))?;
            bw.write_bit(t.num_ticks_per_picture_minus_1.is_some());
            if let Some(ticks) = t.num_ticks_per_picture_minus_1 {
                bw.write_uvlc(ticks)?;
            }
            bw.write_bit(model.is_some());
            if let Some(m) = model {
                if [
                    m.buffer_delay_length,
                    m.buffer_removal_time_length,
                    m.frame_presentation_time_length,
                ]
                .iter()
                .any(|bits| !(1..=32).contains(bits))
                {
                    return Err(invalid("decoder_model_info"));
                }
                bw.write_bits(5, u64::from(m.buffer_delay_length - 1))?;
                bw.write_bits(32, u64::from(m.num_units_in_decoding_tick))?;
                bw.write_bits(5, u64::from(m.buffer_removal_time_length - 1))?;
                bw.write_bits(5, u64::from(m.frame_presentation_time_length - 1))?;
            }
        }
        bw.write_bit(has_delay);
        bw.write_bits(Av1OperatingPointIndex::BITS, count as u64)?;
        for (index, op) in self.operating_points().enumerate() {
            self.tools.check_distinct_idc(index, op.idc)?;
            op.level.validate_tier(op.tier)?;
            bw.write_bits(Av1OperatingPointIdc::BITS, u64::from(op.idc.get()))?;
            bw.write_bits(5, u64::from(op.level.get()))?;
            if op.level.allows_high_tier() {
                bw.write_bit(op.tier.is_high());
            }
            if let Some(m) = model {
                bw.write_bit(op.buffer_delay.is_some());
                if let Some(delay) = op.buffer_delay {
                    bw.write_bits(u32::from(m.buffer_delay_length), u64::from(delay.decoder))?;
                    bw.write_bits(u32::from(m.buffer_delay_length), u64::from(delay.encoder))?;
                    bw.write_bit(delay.low_delay_mode);
                }
            } else if op.buffer_delay.is_some() {
                return Err(invalid("decoder_model_present_for_this_op"));
            }
            if has_delay {
                bw.write_bit(op.initial_display_delay.is_some());
                if let Some(delay) = op.initial_display_delay {
                    bw.write_bits(4, u64::from(delay.minus_1()))?;
                }
            }
        }
        Ok(())
    }
}

fn invalid(context: &'static str) -> Av1CodecError {
    Av1CodecError::InvalidSequenceHeader {
        context,
        reason: "inconsistent sequence parameters".into(),
    }
}

impl Av1SequenceTools {
    pub(super) fn read_tools<C: BitCursor>(
        &mut self,
        b: &mut C,
        reduced: bool,
    ) -> Av1CodecResult<()> {
        use Av1ToolChoice::*;
        let f = &Av1SequenceHeader::F;
        if !reduced && b.bit(f.frame_id_numbers_present_flag)? {
            let delta = b.u8_bits(f.delta_frame_id_length_minus_2, 4)? + 2;
            let additional = b.try_map_bits(f.additional_frame_id_length_minus_1, 3, |v| {
                let length = v as u8 + 1;
                if delta + length > 16 {
                    return Err(invalid("frame_id_length"));
                }
                Ok(length)
            })?;
            self.frame_id_lengths = Some(Av1FrameIdLengths { delta, additional });
        }
        self.use_128x128_superblock = b.bit(f.use_128x128_superblock)?;
        self.enable_filter_intra = b.bit(f.enable_filter_intra)?;
        self.enable_intra_edge_filter = b.bit(f.enable_intra_edge_filter)?;
        if !reduced {
            self.enable_interintra_compound = b.bit(f.enable_interintra_compound)?;
            self.enable_masked_compound = b.bit(f.enable_masked_compound)?;
            self.enable_warped_motion = b.bit(f.enable_warped_motion)?;
            self.enable_dual_filter = b.bit(f.enable_dual_filter)?;
            let order = b.bit(f.enable_order_hint)?;
            if order {
                self.enable_jnt_comp = b.bit(f.enable_jnt_comp)?;
                self.enable_ref_frame_mvs = b.bit(f.enable_ref_frame_mvs)?;
            }
            self.screen_content_tools = if b.bit(f.seq_choose_screen_content_tools)? {
                PerFrame
            } else if b.bit(f.seq_force_screen_content_tools)? {
                Enabled
            } else {
                Disabled
            };
            if self.screen_content_tools != Disabled {
                self.integer_mv = if b.bit(f.seq_choose_integer_mv)? {
                    PerFrame
                } else if b.bit(f.seq_force_integer_mv)? {
                    Enabled
                } else {
                    Disabled
                };
            }
            if order {
                self.order_hint_bits = b.u8_bits(f.order_hint_bits_minus_1, 3)? + 1;
            }
        }
        self.enable_superres = b.bit(f.enable_superres)?;
        self.enable_cdef = b.bit(f.enable_cdef)?;
        self.enable_restoration = b.bit(f.enable_restoration)?;
        Ok(())
    }

    pub(super) fn write_tools(&self, bw: &mut MsbBitWriter, reduced: bool) -> Av1CodecResult<()> {
        use Av1ToolChoice::*;
        if reduced
            && (self.frame_id_lengths.is_some()
                || self.enable_interintra_compound
                || self.enable_masked_compound
                || self.enable_warped_motion
                || self.enable_dual_filter
                || self.order_hint_bits != 0
                || self.screen_content_tools != Disabled)
            || (self.order_hint_bits == 0 && (self.enable_jnt_comp || self.enable_ref_frame_mvs))
            || (self.screen_content_tools == Disabled && self.integer_mv != Disabled)
            || self.order_hint_bits > 8
        {
            return Err(invalid("sequence_tools"));
        }
        if !reduced {
            bw.write_bit(self.frame_id_lengths.is_some());
            if let Some(ids) = self.frame_id_lengths {
                if !(2..=17).contains(&ids.delta)
                    || !(1..=8).contains(&ids.additional)
                    || ids.delta + ids.additional > 16
                {
                    return Err(invalid("frame_id_length"));
                }
                bw.write_bits(4, u64::from(ids.delta - 2))?;
                bw.write_bits(3, u64::from(ids.additional - 1))?;
            }
        }
        bw.write_bit(self.use_128x128_superblock);
        bw.write_bit(self.enable_filter_intra);
        bw.write_bit(self.enable_intra_edge_filter);
        if !reduced {
            bw.write_bit(self.enable_interintra_compound);
            bw.write_bit(self.enable_masked_compound);
            bw.write_bit(self.enable_warped_motion);
            bw.write_bit(self.enable_dual_filter);
            bw.write_bit(self.order_hint_bits != 0);
            if self.order_hint_bits != 0 {
                bw.write_bit(self.enable_jnt_comp);
                bw.write_bit(self.enable_ref_frame_mvs);
            }
            bw.write_bit(self.screen_content_tools == PerFrame);
            if self.screen_content_tools != PerFrame {
                bw.write_bit(self.screen_content_tools == Enabled);
            }
            if self.screen_content_tools != Disabled {
                bw.write_bit(self.integer_mv == PerFrame);
                if self.integer_mv != PerFrame {
                    bw.write_bit(self.integer_mv == Enabled);
                }
            }
            if self.order_hint_bits != 0 {
                bw.write_bits(3, u64::from(self.order_hint_bits - 1))?;
            }
        }
        bw.write_bit(self.enable_superres);
        bw.write_bit(self.enable_cdef);
        bw.write_bit(self.enable_restoration);
        Ok(())
    }
}
