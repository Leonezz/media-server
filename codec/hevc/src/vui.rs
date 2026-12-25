//! H.265 Annex E. Trace the SPS VUI, retaining the sample colour declaration
//! and the timing model needed for buffering-period and picture SEIs.

use codec_h26x::{ColourDescription, VideoSignal};
use wire_codec::{BitCursor, WireCodecError, WireCodecResult, WireSchema};

use crate::slice::ue;

const MAX_UE: u64 = u32::MAX as u64 - 1;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire_transient(aspect_ratio_info_present_flag)]
#[wire_transient(aspect_ratio_idc)]
#[wire_transient(sar_width)]
#[wire_transient(sar_height)]
#[wire_transient(overscan_info_present_flag)]
#[wire_transient(overscan_appropriate_flag)]
#[wire_transient(video_signal_type_present_flag)]
#[wire_transient(video_format)]
#[wire_transient(colour_description_present_flag)]
#[wire_transient(video_full_range_flag)]
#[wire_transient(colour_primaries)]
#[wire_transient(transfer_characteristics)]
#[wire_transient(matrix_coeffs)]
#[wire_transient(chroma_loc_info_present_flag)]
#[wire_transient(chroma_sample_loc_type_top_field)]
#[wire_transient(chroma_sample_loc_type_bottom_field)]
#[wire_transient(neutral_chroma_indication_flag)]
#[wire_transient(field_seq_flag)]
#[wire_transient(default_display_window_flag)]
#[wire_transient(def_disp_win_left_offset)]
#[wire_transient(def_disp_win_right_offset)]
#[wire_transient(def_disp_win_top_offset)]
#[wire_transient(def_disp_win_bottom_offset)]
#[wire_transient(vui_timing_info_present_flag)]
#[wire_transient(vui_num_units_in_tick)]
#[wire_transient(vui_time_scale)]
#[wire_transient(vui_poc_proportional_to_timing_flag)]
#[wire_transient(vui_num_ticks_poc_diff_one_minus1)]
#[wire_transient(vui_hrd_parameters_present_flag)]
#[wire_scope(hrd_parameters)]
#[wire_transient(bitstream_restriction_flag)]
#[wire_transient(tiles_fixed_structure_flag)]
#[wire_transient(motion_vectors_over_pic_boundaries_flag)]
#[wire_transient(restricted_ref_pic_lists_flag)]
#[wire_transient(min_spatial_segmentation_idc)]
#[wire_transient(max_bytes_per_pic_denom)]
#[wire_transient(max_bits_per_min_cu_denom)]
#[wire_transient(log2_max_mv_length_horizontal)]
#[wire_transient(log2_max_mv_length_vertical)]
pub(crate) struct Vui {
    #[wire(skip)]
    pub(crate) video_signal: Option<VideoSignal>,
    pub(crate) frame_field_info_present_flag: bool,
    #[wire(skip)]
    pub(crate) hrd: Option<Hrd>,
}

impl Vui {
    pub(crate) fn decode(b: &mut impl BitCursor, max_layer: u32) -> WireCodecResult<Self> {
        let f = Self::F;
        if b.bit(f.aspect_ratio_info_present_flag)? && b.bits(f.aspect_ratio_idc, 8)? == 255 {
            b.bits(f.sar_width, 16)?;
            b.bits(f.sar_height, 16)?;
        }
        if b.bit(f.overscan_info_present_flag)? {
            b.bit(f.overscan_appropriate_flag)?;
        }
        let video_signal = if b.bit(f.video_signal_type_present_flag)? {
            b.bits(f.video_format, 3)?;
            let full_range = b.bit(f.video_full_range_flag)?;
            let colour = if b.bit(f.colour_description_present_flag)? {
                Some(ColourDescription {
                    primaries: b.u8_bits(f.colour_primaries, 8)?,
                    transfer: b.u8_bits(f.transfer_characteristics, 8)?,
                    matrix: b.u8_bits(f.matrix_coeffs, 8)?,
                })
            } else {
                None
            };
            Some(VideoSignal { full_range, colour })
        } else {
            None
        };
        if b.bit(f.chroma_loc_info_present_flag)? {
            ue(b, f.chroma_sample_loc_type_top_field, 5)?;
            ue(b, f.chroma_sample_loc_type_bottom_field, 5)?;
        }
        b.bit(f.neutral_chroma_indication_flag)?;
        b.bit(f.field_seq_flag)?;
        let frame_field_info_present_flag = b.bit(f.frame_field_info_present_flag)?;
        if b.bit(f.default_display_window_flag)? {
            ue(b, f.def_disp_win_left_offset, MAX_UE)?;
            ue(b, f.def_disp_win_right_offset, MAX_UE)?;
            ue(b, f.def_disp_win_top_offset, MAX_UE)?;
            ue(b, f.def_disp_win_bottom_offset, MAX_UE)?;
        }
        let mut hrd = None;
        if b.bit(f.vui_timing_info_present_flag)? {
            for field in [f.vui_num_units_in_tick, f.vui_time_scale] {
                b.try_map_bits(field, 32, |v| {
                    (v != 0).then_some(v).ok_or(WireCodecError::InvalidData(
                        "zero HEVC timing clock parameter",
                    ))
                })?;
            }
            if b.bit(f.vui_poc_proportional_to_timing_flag)? {
                ue(b, f.vui_num_ticks_poc_diff_one_minus1, MAX_UE)?;
            }
            if b.bit(f.vui_hrd_parameters_present_flag)? {
                hrd = b.scope(f.hrd_parameters, |b| Hrd::decode(b, max_layer))?;
            }
        }
        if b.bit(f.bitstream_restriction_flag)? {
            b.bit(f.tiles_fixed_structure_flag)?;
            b.bit(f.motion_vectors_over_pic_boundaries_flag)?;
            b.bit(f.restricted_ref_pic_lists_flag)?;
            ue(b, f.min_spatial_segmentation_idc, 4095)?;
            ue(b, f.max_bytes_per_pic_denom, 16)?;
            ue(b, f.max_bits_per_min_cu_denom, 16)?;
            ue(b, f.log2_max_mv_length_horizontal, 16)?;
            ue(b, f.log2_max_mv_length_vertical, 15)?;
        }
        Ok(Self {
            video_signal,
            frame_field_info_present_flag,
            hrd,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SubPicture {
    pub(crate) du_increment_bits: u32,
    pub(crate) in_pic_timing: bool,
    pub(crate) dpb_delay_du_bits: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Delays {
    pub(crate) au_bits: u32,
    pub(crate) dpb_bits: u32,
    pub(crate) sub_pic: Option<SubPicture>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire_transient(sub_pic_hrd_params_present_flag)]
#[wire_transient(tick_divisor_minus2)]
#[wire_transient(du_cpb_removal_delay_increment_length_minus1)]
#[wire_transient(sub_pic_cpb_params_in_pic_timing_sei_flag)]
#[wire_transient(dpb_output_delay_du_length_minus1)]
#[wire_transient(bit_rate_scale)]
#[wire_transient(cpb_size_scale)]
#[wire_transient(cpb_size_du_scale)]
#[wire_transient(initial_cpb_removal_delay_length_minus1)]
#[wire_transient(au_cpb_removal_delay_length_minus1)]
#[wire_transient(dpb_output_delay_length_minus1)]
#[wire_scope(sub_layer)]
#[wire_transient(fixed_pic_rate_general_flag)]
#[wire_transient(fixed_pic_rate_within_cvs_flag)]
#[wire_transient(elemental_duration_in_tc_minus1)]
#[wire_transient(low_delay_hrd_flag)]
#[wire_transient(cpb_cnt_minus1)]
#[wire_scope(nal_sub_layer_hrd_parameters)]
#[wire_scope(vcl_sub_layer_hrd_parameters)]
#[wire_transient(bit_rate_value_minus1)]
#[wire_transient(cpb_size_value_minus1)]
#[wire_transient(cpb_size_du_value_minus1)]
#[wire_transient(bit_rate_du_value_minus1)]
#[wire_transient(cbr_flag)]
pub(crate) struct Hrd {
    pub(crate) nal_hrd_parameters_present_flag: bool,
    pub(crate) vcl_hrd_parameters_present_flag: bool,
    #[wire(skip)]
    pub(crate) initial_bits: u32,
    #[wire(skip)]
    pub(crate) delays: Delays,
    #[wire(skip)]
    pub(crate) cpb_count: u32,
}

impl Hrd {
    fn decode(b: &mut impl BitCursor, max_layer: u32) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        let nal = b.bit(f.nal_hrd_parameters_present_flag)?;
        let vcl = b.bit(f.vcl_hrd_parameters_present_flag)?;
        let mut hrd = if nal || vcl {
            let sub_pic = if b.bit(f.sub_pic_hrd_params_present_flag)? {
                b.bits(f.tick_divisor_minus2, 8)?;
                Some(SubPicture {
                    du_increment_bits: b
                        .u32_bits(f.du_cpb_removal_delay_increment_length_minus1, 5)?
                        + 1,
                    in_pic_timing: b.bit(f.sub_pic_cpb_params_in_pic_timing_sei_flag)?,
                    dpb_delay_du_bits: b.u32_bits(f.dpb_output_delay_du_length_minus1, 5)? + 1,
                })
            } else {
                None
            };
            b.bits(f.bit_rate_scale, 4)?;
            b.bits(f.cpb_size_scale, 4)?;
            if sub_pic.is_some() {
                b.bits(f.cpb_size_du_scale, 4)?;
            }
            Some(Self {
                nal_hrd_parameters_present_flag: nal,
                vcl_hrd_parameters_present_flag: vcl,
                initial_bits: b.u32_bits(f.initial_cpb_removal_delay_length_minus1, 5)? + 1,
                delays: Delays {
                    au_bits: b.u32_bits(f.au_cpb_removal_delay_length_minus1, 5)? + 1,
                    dpb_bits: b.u32_bits(f.dpb_output_delay_length_minus1, 5)? + 1,
                    sub_pic,
                },
                cpb_count: 0,
            })
        } else {
            None
        };

        // Fixed-rate syntax is still present when both HRD flags are zero.
        // max_layer comes from the validated 0..=6 SPS sub-layer count.
        for i in 0..=max_layer {
            let count = b.scope_indexed(f.sub_layer, i, |b| -> WireCodecResult<_> {
                let fixed = b.bit(f.fixed_pic_rate_general_flag)?
                    || b.bit(f.fixed_pic_rate_within_cvs_flag)?;
                let low_delay = if fixed {
                    ue(b, f.elemental_duration_in_tc_minus1, 2047)?;
                    false
                } else {
                    b.bit(f.low_delay_hrd_flag)?
                };
                let count = if low_delay {
                    1
                } else {
                    ue(b, f.cpb_cnt_minus1, 31)? as u32 + 1
                };
                if let Some(hrd) = &hrd {
                    hrd.schedules(b, count)?;
                }
                Ok(count)
            })?;
            // Non-nested, base-layer buffering periods use CPB entries for
            // temporal sub-layer zero. The other sub-layers remain traceable.
            if i == 0
                && let Some(hrd) = &mut hrd
            {
                hrd.cpb_count = count;
            }
        }
        Ok(hrd)
    }

    fn schedules(&self, b: &mut impl BitCursor, count: u32) -> WireCodecResult<()> {
        let f = Self::F;
        for (present, scope) in [
            (
                self.nal_hrd_parameters_present_flag,
                f.nal_sub_layer_hrd_parameters,
            ),
            (
                self.vcl_hrd_parameters_present_flag,
                f.vcl_sub_layer_hrd_parameters,
            ),
        ] {
            if present {
                for i in 0..count {
                    b.scope_indexed(scope, i, |b| {
                        ue(b, f.bit_rate_value_minus1, MAX_UE)?;
                        ue(b, f.cpb_size_value_minus1, MAX_UE)?;
                        if self.delays.sub_pic.is_some() {
                            ue(b, f.cpb_size_du_value_minus1, MAX_UE)?;
                            ue(b, f.bit_rate_du_value_minus1, MAX_UE)?;
                        }
                        b.bit(f.cbr_flag)
                    })?;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use wire_codec::{BitHit, BitPos, BitWrite, MsbBitWriter, NodeStatus, inspect_rbsp};

    use super::*;
    use crate::slice::SliceSps;

    #[test]
    fn display_metadata_and_restrictions_do_not_imply_delay_fields() {
        let mut b = MsbBitWriter::new();
        b.write_bit(true); // extended SAR
        b.write_bits(8, 255).unwrap();
        b.write_bits(16, 4).unwrap();
        b.write_bits(16, 3).unwrap();
        b.write_bits(2, 0b10).unwrap(); // overscan present
        b.write_bits(6, 0b110111).unwrap(); // full range, colour description
        b.write_bytes(&[9, 16, 9]).unwrap();
        b.write_bit(true); // chroma location
        b.write_ue(1).unwrap();
        b.write_ue(2).unwrap();
        b.write_bits(4, 0b0011).unwrap(); // frame info and default window
        for offset in [0, 1, 2, 3] {
            b.write_ue(offset).unwrap();
        }
        b.write_bit(true); // timing clock
        b.write_bits(32, 1).unwrap();
        b.write_bits(32, 50).unwrap();
        b.write_bit(true);
        b.write_ue(1).unwrap();
        b.write_bit(true); // HRD with neither NAL nor VCL CPB
        b.write_bits(4, 0b0001).unwrap(); // general rate unset, fixed in CVS
        b.write_ue(1).unwrap();
        b.write_ue(0).unwrap();
        b.write_bits(4, 0b1101).unwrap(); // bitstream restrictions
        for value in [100, 3, 1, 15, 12] {
            b.write_ue(value).unwrap();
        }
        let bits = b.bits_written();
        let bytes = b.into_ebsp_bytes();
        let report = inspect_rbsp(SliceSps::F.vui_parameters, &bytes, |b| Vui::decode(b, 0));
        let vui = report.parsed.unwrap();
        assert_eq!(
            vui.video_signal,
            Some(VideoSignal {
                full_range: true,
                colour: Some(ColourDescription {
                    primaries: 9,
                    transfer: 16,
                    matrix: 9
                }),
            })
        );
        assert!(vui.frame_field_info_present_flag);
        assert!(vui.hrd.is_none());
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty(), "{tree}");
        assert_eq!(tree.root().unwrap().span.effective_bits as usize, bits);
        for (i, field) in [
            "colour_primaries",
            "transfer_characteristics",
            "matrix_coeffs",
        ]
        .into_iter()
        .enumerate()
        {
            let node = tree.find_by_path(field).unwrap();
            let start = 6 + i;
            assert_eq!(node.span.start, BitPos::new(start as u32, 1));
            assert_eq!(node.span.end, BitPos::new(start as u32 + 1, 1));
            assert_eq!(node.span.effective_bits, 8);
            assert_eq!(
                tree.node_at_bit(BitPos::new(start as u32 + 1, 0)),
                BitHit::Node(node.id)
            );
            let cut = inspect_rbsp(SliceSps::F.vui_parameters, &bytes[..start + 1], |b| {
                Vui::decode(b, 0)
            });
            assert!(cut.parsed.is_err());
            let partial = cut.tree.find_by_path(field).unwrap();
            assert_eq!(partial.status, NodeStatus::Truncated);
            assert_eq!(partial.span.start, node.span.start);
        }
        for (field, value) in [
            ("sar_width", 4),
            ("colour_primaries", 9),
            ("transfer_characteristics", 16),
            ("matrix_coeffs", 9),
            ("def_disp_win_bottom_offset", 3),
            ("vui_num_ticks_poc_diff_one_minus1", 1),
            ("elemental_duration_in_tc_minus1", 1),
            ("log2_max_mv_length_vertical", 12),
        ] {
            assert_eq!(
                tree.find_by_path(field).unwrap().value,
                wire_codec::SyntaxValue::UInt(value)
            );
        }
    }
}
