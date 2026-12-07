//! ITU-T H.265 §7.3.2.1 `VPS` ([`HevcVps`]), §7.3.2.2 `SPS` ([`HevcSps`]), and §7.3.2.3 `PPS` ([`HevcPps`]).

use std::num::NonZeroU32;

use wire_codec::{BitRead, BitWrite, MsbBitReader, MsbBitWriter};

use crate::{
    errors::{HevcCodecError, HevcCodecResult},
    nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
    ptl::HevcProfileTierLevel,
};

/// ITU-T H.265 Table 6-1 `chroma_format_idc` (`0..=3`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HevcChromaFormatIdc {
    Monochrome = 0,
    #[default]
    Chroma420 = 1,
    Chroma422 = 2,
    Chroma444 = 3,
}

impl HevcChromaFormatIdc {
    pub fn try_from_u64(val: u64) -> HevcCodecResult<Self> {
        match val {
            0 => Ok(Self::Monochrome),
            1 => Ok(Self::Chroma420),
            2 => Ok(Self::Chroma422),
            3 => Ok(Self::Chroma444),
            other => Err(HevcCodecError::InvalidParameterSet {
                context: "SPS chroma_format_idc",
                reason: format!("value {other} out of range 0..=3"),
            }),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// `(SubWidthC, SubHeightC)` per ITU-T H.265 Table 6-1 (assuming `separate_colour_plane_flag == 0`).
    #[inline]
    pub const fn sub_width_height_c(self, separate_colour_plane_flag: bool) -> (u32, u32) {
        if separate_colour_plane_flag {
            return (1, 1);
        }
        match self {
            Self::Monochrome | Self::Chroma444 => (1, 1),
            Self::Chroma420 => (2, 2),
            Self::Chroma422 => (2, 1),
        }
    }
}

/// ITU-T H.265 §7.3.2.2.1 `conformance_window` cropping offsets (in chroma-subsampled units).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HevcConformanceWindow {
    pub left_offset: u32,
    pub right_offset: u32,
    pub top_offset: u32,
    pub bottom_offset: u32,
}

/// Parsed ITU-T H.265 §7.3.2.1 Video Parameter Set (`VPS_NUT`, type `32`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HevcVps {
    pub vps_id: u8,
    pub base_layer_internal_flag: bool,
    pub base_layer_available_flag: bool,
    pub max_layers_minus1: u8,
    pub max_sub_layers_minus1: u8,
    pub temporal_id_nesting_flag: bool,
    pub profile_tier_level: HevcProfileTierLevel,
}

impl HevcVps {
    pub fn from_nalu(nalu: &HevcNalUnit) -> HevcCodecResult<Self> {
        if nalu.header.nal_unit_type != HevcNaluType::VpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::VpsNut,
                actual: nalu.header.nal_unit_type,
            });
        }
        let rbsp = nalu.rbsp_payload();
        let mut br = MsbBitReader::new(&rbsp);
        let vps_id = br.read_u8(4)?;
        let base_layer_internal_flag = br.read_bit()?;
        let base_layer_available_flag = br.read_bit()?;
        let max_layers_minus1 = br.read_u8(6)?;
        let max_sub_layers_minus1 = br.read_u8(3)?;
        let temporal_id_nesting_flag = br.read_bit()?;
        let _reserved_ffff = br.read_u16(16)?;
        let profile_tier_level = HevcProfileTierLevel::parse_rbsp(&mut br, max_sub_layers_minus1)?;
        Ok(Self {
            vps_id,
            base_layer_internal_flag,
            base_layer_available_flag,
            max_layers_minus1,
            max_sub_layers_minus1,
            temporal_id_nesting_flag,
            profile_tier_level,
        })
    }

    /// Encode a minimal valid ITU-T H.265 `VPS` NAL unit (EBSP-escaped).
    pub fn to_nalu(&self) -> HevcCodecResult<HevcNalUnit> {
        let mut bw = MsbBitWriter::with_capacity(24);
        bw.write_bits(4, u64::from(self.vps_id & 0x0F))?;
        bw.write_bit(self.base_layer_internal_flag);
        bw.write_bit(self.base_layer_available_flag);
        bw.write_bits(6, u64::from(self.max_layers_minus1 & 0x3F))?;
        bw.write_bits(3, u64::from(self.max_sub_layers_minus1 & 0x07))?;
        bw.write_bit(self.temporal_id_nesting_flag);
        bw.write_bits(16, 0xFFFF)?;
        self.profile_tier_level
            .write_rbsp(&mut bw, self.max_sub_layers_minus1)?;
        // vps_sub_layer_ordering_info_present_flag = 0 + max_dec_pic_buffering_minus1=1, max_num_reorder=0, max_latency=0
        bw.write_bit(false);
        bw.write_ue(1)?;
        bw.write_ue(0)?;
        bw.write_ue(0)?;
        bw.write_bits(6, 0)?; // vps_max_layer_id = 0
        bw.write_ue(0)?; // vps_num_layer_sets_minus1 = 0
        bw.write_bit(false); // vps_timing_info_present_flag = 0
        bw.write_bit(false); // vps_extension_flag = 0
        bw.write_rbsp_trailing_bits();
        Ok(HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::VpsNut),
            bw.into_ebsp_bytes(),
        ))
    }
}

/// Parsed ITU-T H.265 §7.3.2.2.1 Sequence Parameter Set (`SPS_NUT`, type `33`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HevcSps {
    pub vps_id: u8,
    pub max_sub_layers_minus1: u8,
    pub temporal_id_nesting_flag: bool,
    pub profile_tier_level: HevcProfileTierLevel,
    pub sps_id: u8,
    pub chroma_format_idc: HevcChromaFormatIdc,
    pub separate_colour_plane_flag: bool,
    pub pic_width_in_luma_samples: NonZeroU32,
    pub pic_height_in_luma_samples: NonZeroU32,
    pub conformance_window: Option<HevcConformanceWindow>,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
}

impl HevcSps {
    pub fn from_nalu(nalu: &HevcNalUnit) -> HevcCodecResult<Self> {
        if nalu.header.nal_unit_type != HevcNaluType::SpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::SpsNut,
                actual: nalu.header.nal_unit_type,
            });
        }
        let rbsp = nalu.rbsp_payload();
        let mut br = MsbBitReader::new(&rbsp);
        let vps_id = br.read_u8(4)?;
        let max_sub_layers_minus1 = br.read_u8(3)?;
        let temporal_id_nesting_flag = br.read_bit()?;
        let profile_tier_level = HevcProfileTierLevel::parse_rbsp(&mut br, max_sub_layers_minus1)?;
        let sps_id_u64 = br.read_ue()?;
        if sps_id_u64 > 15 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "SPS sps_seq_parameter_set_id",
                reason: format!("{sps_id_u64} > 15"),
            });
        }
        let chroma_format_idc = HevcChromaFormatIdc::try_from_u64(br.read_ue()?)?;
        let separate_colour_plane_flag = if chroma_format_idc == HevcChromaFormatIdc::Chroma444 {
            br.read_bit()?
        } else {
            false
        };

        let raw_w = u32::try_from(br.read_ue()?)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or_else(|| HevcCodecError::InvalidParameterSet {
                context: "SPS pic_width_in_luma_samples",
                reason: "must be > 0 and fit in u32".to_owned(),
            })?;
        let raw_h = u32::try_from(br.read_ue()?)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or_else(|| HevcCodecError::InvalidParameterSet {
                context: "SPS pic_height_in_luma_samples",
                reason: "must be > 0 and fit in u32".to_owned(),
            })?;

        let conformance_window = if br.read_bit()? {
            Some(HevcConformanceWindow {
                left_offset: br.read_ue()? as u32,
                right_offset: br.read_ue()? as u32,
                top_offset: br.read_ue()? as u32,
                bottom_offset: br.read_ue()? as u32,
            })
        } else {
            None
        };

        let luma_m8 = br.read_ue()?;
        let chroma_m8 = br.read_ue()?;
        if luma_m8 > 8 || chroma_m8 > 8 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "SPS bit_depth_minus8",
                reason: format!("luma={luma_m8}, chroma={chroma_m8} (must be 0..=8)"),
            });
        }

        Ok(Self {
            vps_id,
            max_sub_layers_minus1,
            temporal_id_nesting_flag,
            profile_tier_level,
            sps_id: sps_id_u64 as u8,
            chroma_format_idc,
            separate_colour_plane_flag,
            pic_width_in_luma_samples: raw_w,
            pic_height_in_luma_samples: raw_h,
            conformance_window,
            bit_depth_luma: (luma_m8 as u8) + 8,
            bit_depth_chroma: (chroma_m8 as u8) + 8,
        })
    }

    /// Display luma width after applying conformance window cropping (ITU-T H.265 §7.4.3.2.1 Eq. 7-8).
    pub fn cropped_width(&self) -> u32 {
        let w = self.pic_width_in_luma_samples.get();
        let Some(cw) = self.conformance_window else {
            return w;
        };
        let (sub_w, _) = self
            .chroma_format_idc
            .sub_width_height_c(self.separate_colour_plane_flag);
        w.saturating_sub(sub_w.saturating_mul(cw.left_offset.saturating_add(cw.right_offset)))
    }

    /// Display luma height after applying conformance window cropping (ITU-T H.265 §7.4.3.2.1 Eq. 7-8).
    pub fn cropped_height(&self) -> u32 {
        let h = self.pic_height_in_luma_samples.get();
        let Some(cw) = self.conformance_window else {
            return h;
        };
        let (_, sub_h) = self
            .chroma_format_idc
            .sub_width_height_c(self.separate_colour_plane_flag);
        h.saturating_sub(sub_h.saturating_mul(cw.top_offset.saturating_add(cw.bottom_offset)))
    }

    /// Encode a minimal valid ITU-T H.265 `SPS` NAL unit (EBSP-escaped).
    pub fn to_nalu(&self) -> HevcCodecResult<HevcNalUnit> {
        let mut bw = MsbBitWriter::with_capacity(32);
        bw.write_bits(4, u64::from(self.vps_id & 0x0F))?;
        bw.write_bits(3, u64::from(self.max_sub_layers_minus1 & 0x07))?;
        bw.write_bit(self.temporal_id_nesting_flag);
        self.profile_tier_level
            .write_rbsp(&mut bw, self.max_sub_layers_minus1)?;
        bw.write_ue(u64::from(self.sps_id))?;
        bw.write_ue(u64::from(self.chroma_format_idc.as_u8()))?;
        if self.chroma_format_idc == HevcChromaFormatIdc::Chroma444 {
            bw.write_bit(self.separate_colour_plane_flag);
        }
        bw.write_ue(u64::from(self.pic_width_in_luma_samples.get()))?;
        bw.write_ue(u64::from(self.pic_height_in_luma_samples.get()))?;
        if let Some(cw) = self.conformance_window {
            bw.write_bit(true);
            bw.write_ue(u64::from(cw.left_offset))?;
            bw.write_ue(u64::from(cw.right_offset))?;
            bw.write_ue(u64::from(cw.top_offset))?;
            bw.write_ue(u64::from(cw.bottom_offset))?;
        } else {
            bw.write_bit(false);
        }
        bw.write_ue(u64::from(self.bit_depth_luma.saturating_sub(8)))?;
        bw.write_ue(u64::from(self.bit_depth_chroma.saturating_sub(8)))?;
        // log2_max_pic_order_cnt_lsb_minus4 = 4
        bw.write_ue(4)?;
        // sps_sub_layer_ordering_info_present_flag = 0 + ordering trio
        bw.write_bit(false);
        bw.write_ue(1)?;
        bw.write_ue(0)?;
        bw.write_ue(0)?;
        // min/diff luma cb, min/max tb, max transform hierarchy intra/inter
        for _ in 0..6 {
            bw.write_ue(0)?;
        }
        bw.write_bit(false); // scaling_list_enabled_flag
        bw.write_bit(false); // amp_enabled_flag
        bw.write_bit(false); // sample_adaptive_offset_enabled_flag
        bw.write_bit(false); // pcm_enabled_flag
        bw.write_ue(0)?; // num_short_term_ref_pic_sets
        bw.write_bit(false); // long_term_ref_pics_present_flag
        bw.write_bit(false); // sps_temporal_mvp_enabled_flag
        bw.write_bit(false); // strong_intra_smoothing_enabled_flag
        bw.write_bit(false); // vui_parameters_present_flag
        bw.write_bit(false); // sps_extension_present_flag
        bw.write_rbsp_trailing_bits();
        Ok(HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::SpsNut),
            bw.into_ebsp_bytes(),
        ))
    }
}

/// Parsed ITU-T H.265 §7.3.2.3.1 Picture Parameter Set (`PPS_NUT`, type `34`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HevcPps {
    pub pps_id: u8,
    pub sps_id: u8,
    pub dependent_slice_segments_enabled_flag: bool,
    pub output_flag_present_flag: bool,
    pub num_extra_slice_header_bits: u8,
}

impl HevcPps {
    pub fn from_nalu(nalu: &HevcNalUnit) -> HevcCodecResult<Self> {
        if nalu.header.nal_unit_type != HevcNaluType::PpsNut {
            return Err(HevcCodecError::UnexpectedNaluType {
                expected: HevcNaluType::PpsNut,
                actual: nalu.header.nal_unit_type,
            });
        }
        let rbsp = nalu.rbsp_payload();
        let mut br = MsbBitReader::new(&rbsp);
        let pps_id = br.read_ue()?;
        let sps_id = br.read_ue()?;
        if pps_id > 63 || sps_id > 15 {
            return Err(HevcCodecError::InvalidParameterSet {
                context: "PPS id",
                reason: format!("pps_id={pps_id} (max 63), sps_id={sps_id} (max 15)"),
            });
        }
        let dependent_slice_segments_enabled_flag = br.read_bit()?;
        let output_flag_present_flag = br.read_bit()?;
        let num_extra_slice_header_bits = br.read_u8(3)?;
        Ok(Self {
            pps_id: pps_id as u8,
            sps_id: sps_id as u8,
            dependent_slice_segments_enabled_flag,
            output_flag_present_flag,
            num_extra_slice_header_bits,
        })
    }

    pub fn to_nalu(&self) -> HevcCodecResult<HevcNalUnit> {
        let mut bw = MsbBitWriter::with_capacity(12);
        bw.write_ue(u64::from(self.pps_id))?;
        bw.write_ue(u64::from(self.sps_id))?;
        bw.write_bit(self.dependent_slice_segments_enabled_flag);
        bw.write_bit(self.output_flag_present_flag);
        bw.write_bits(3, u64::from(self.num_extra_slice_header_bits & 0x07))?;
        bw.write_bit(false); // sign_data_hiding_enabled_flag
        bw.write_bit(false); // cabac_init_present_flag
        bw.write_ue(0)?; // num_ref_idx_l0_default_active_minus1
        bw.write_ue(0)?; // num_ref_idx_l1_default_active_minus1
        bw.write_se(0)?; // init_qp_minus26
        bw.write_bit(false); // constrained_intra_pred_flag
        bw.write_bit(false); // transform_skip_enabled_flag
        bw.write_bit(false); // cu_qp_delta_enabled_flag
        bw.write_se(0)?; // pps_cb_qp_offset
        bw.write_se(0)?; // pps_cr_qp_offset
        bw.write_bit(false); // pps_slice_chroma_qp_offsets_present_flag
        bw.write_bit(false); // weighted_pred_flag
        bw.write_bit(false); // weighted_bipred_flag
        bw.write_bit(false); // transquant_bypass_enabled_flag
        bw.write_bit(false); // tiles_enabled_flag
        bw.write_bit(false); // entropy_coding_sync_enabled_flag
        bw.write_bit(false); // pps_loop_filter_across_slices_enabled_flag
        bw.write_bit(false); // deblocking_filter_control_present_flag
        bw.write_bit(false); // pps_scaling_list_data_present_flag
        bw.write_bit(false); // lists_modification_present_flag
        bw.write_ue(0)?; // log2_parallel_merge_level_minus2
        bw.write_bit(false); // slice_segment_header_extension_present_flag
        bw.write_bit(false); // pps_extension_present_flag
        bw.write_rbsp_trailing_bits();
        Ok(HevcNalUnit::new(
            HevcNaluHeader::new(HevcNaluType::PpsNut),
            bw.into_ebsp_bytes(),
        ))
    }
}
