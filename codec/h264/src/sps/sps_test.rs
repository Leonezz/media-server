#[cfg(test)]
mod test {
    use wire_codec::{BitDecode, BitRead, RbspBitReader};

    use crate::{
        nalu::NalUnit,
        sps::{FrameCropping, ProfileIdcRelated, Sps},
        vui::{
            AspectRatioInfo, BitstreamRestriction, ColourDescription, TimingInfo, VideoSignalType,
            VuiParameters,
        },
    };

    #[test]
    fn sps_chroma_codes_use_their_original_ranges_and_only_explicit_syntax() {
        use crate::sps::chroma_format_idc::ChromaFormatIdc::*;
        use wire_codec::{BitHit, InspectLabel, RefOrigin, RefRole, ValueKey, WireInspect};

        // High 4:4:4 Predictive profile, SPS id 0. Only 4:4:4 carries the
        // separate_colour_plane_flag, set here to exercise that branch.
        for (code, expected, width, tail) in [
            (0, Monochrome, 1, [0xf3, 0xde, 0x40]),
            (1, Chroma420, 3, [0xac, 0xf7, 0x90]),
            (2, Chroma422, 3, [0xbc, 0xf7, 0x90]),
            (3, Chroma444, 5, [0x93, 0x9e, 0xf2]),
        ] {
            let data = [244, 0, 31, tail[0], tail[1], tail[2]];
            let parsed = Sps::decode_bits(&mut RbspBitReader::new(&data)).unwrap();
            let report = Sps::inspect_slice(&data);
            let traced = report.parsed.unwrap();
            assert_eq!(parsed.get_chroma_format_idc(), Some(expected));
            assert_eq!(traced.get_chroma_format_idc(), Some(expected));
            assert_eq!(traced.separate_colour_planes(), code == 3);
            assert_eq!(&parsed.try_to_nalu().unwrap().body[..], &data);
            assert_eq!(&traced.try_to_nalu().unwrap().body[..], &data);
            let node = report
                .tree
                .find_by_path("rbsp.profile_idc_related.chroma_format_idc")
                .unwrap();
            assert_eq!(node.span.start.to_wire_bits(), 25);
            assert_eq!(node.span.effective_bits, width);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert_eq!(node.value_info(), expected.value_info());
            assert_eq!(node.value_info().unwrap().key, ValueKey::Exact(code));
            assert!(node.semantics().sources().any(|(origin, source)| {
                origin == RefOrigin::Table
                    && *source
                        == media_standards::H264_V15
                            .reference(RefRole::ValueTable, Some("Table 6-1"))
            }));
        }
        let baseline = Sps::inspect_slice(&[66, 0, 31, 0xfb, 0xc8]);
        assert_eq!(baseline.parsed.unwrap().get_chroma_format_idc(), None);
        assert!(
            baseline
                .tree
                .find_by_path("rbsp.profile_idc_related.chroma_format_idc")
                .is_none()
        );
    }

    #[test]
    fn invalid_and_incomplete_chroma_codes_do_not_resolve() {
        use crate::errors::H264CodecError;
        use wire_codec::{NodeStatus, WireInspect};

        for (tail, status) in [(0x94, NodeStatus::Invalid), (0x80, NodeStatus::Truncated)] {
            let data = [244, 0, 31, tail];
            let report = Sps::inspect_slice(&data);
            let plain = Sps::decode_bits(&mut RbspBitReader::new(&data)).unwrap_err();
            let traced = report.parsed.unwrap_err();
            assert_eq!(
                std::mem::discriminant(&plain),
                std::mem::discriminant(&traced)
            );
            if status == NodeStatus::Invalid {
                assert!(matches!(plain, H264CodecError::UnknownChromaFormatIdc(4)));
            }
            let node = report
                .tree
                .find_by_path("rbsp.profile_idc_related.chroma_format_idc")
                .unwrap();
            assert_eq!(node.status, status);
            assert_eq!(node.span.start.to_wire_bits(), 25);
            assert!(node.value_info().is_none());
        }
    }

    #[test]
    fn test_sps_nalu() {
        let sps = Sps {
            profile_idc: 100,
            constraint_set0_flag: false,
            constraint_set1_flag: false,
            constraint_set2_flag: false,
            constraint_set3_flag: false,
            constraint_set4_flag: false,
            constraint_set5_flag: false,
            reserved_zero_2bits: 0,
            level_idc: 31,
            seq_parameter_set_id: 0,
            profile_idc_related: Some(ProfileIdcRelated {
                chroma_format_idc: crate::sps::chroma_format_idc::ChromaFormatIdc::Chroma420,
                separate_colour_plane_flag: None,
                bit_depth_luma_minus8: 0,
                bit_depth_chroma_minus8: 0,
                qpprime_y_zero_transform_bypass_flag: false,
                seq_scaling_matrix_present_flag: false,
                seq_scaling_matrix: None,
            }),
            log2_max_frame_num_minus4: 1,
            pic_order_cnt_type: 0,
            log2_max_pic_order_cnt_lsb_minus4: Some(2),
            pic_order_cnt_type_1: None,
            max_num_ref_frames: 1,
            gaps_in_frame_num_value_allowed_flag: false,
            pic_width_in_mbs_minus1: 53,
            pic_height_in_map_units_minus1: 29,
            frame_mbs_only_flag: true,
            mb_adaptive_frame_field_flag: Some(true),
            direct_8x8_inference_flag: true,
            frame_cropping_flag: true,
            frame_cropping: Some(FrameCropping {
                frame_crop_left_offset: 5,
                frame_crop_right_offset: 0,
                frame_crop_top_offset: 0,
                frame_crop_bottom_offset: 1,
            }),
            vui_parameters_present_flag: true,
            vui_parameters: Some(VuiParameters {
                aspect_ratio_info: Some(AspectRatioInfo {
                    aspect_ratio_idc: crate::vui::AspectRatioIdc::Square,
                    aspect_ratio_info_extended_sar: None,
                }),
                overscan_appropriate_flag: None,
                video_signal_type: Some(VideoSignalType {
                    video_format: crate::vui::VideoFormat::Unspecified,
                    video_full_range_flag: false,
                    colour_description: Some(ColourDescription {
                        colour_primaries: 1,
                        transfer_characteristics: 1,
                        matrix_coefficients: 1,
                    }),
                }),
                chroma_loc_info: None,
                timing_info: Some(TimingInfo {
                    num_units_in_tick: 1,
                    time_scale: 60,
                    fixed_frame_rate_flag: true,
                }),
                nal_hrd_parameters: None,
                vcl_hrd_parameters: None,
                pic_struct_present_flag: false,
                bitstream_restriction: Some(BitstreamRestriction {
                    motion_vectors_over_pic_boundaries_flag: true,
                    max_bytes_per_pic_denom: 0,
                    max_bits_per_mb_denom: 0,
                    log2_max_mv_length_horizontal: 11,
                    log2_max_mv_length_vertical: 11,
                    max_num_reorder_frames: 2,
                    max_dec_frame_buffering: 4,
                }),
                low_delay_hrd_flag: None,
            }),
        };
        let nalu: NalUnit = (&sps).into();
        let mut reader = RbspBitReader::new(&nalu.body);
        let sps_parsed = Sps::decode_bits(&mut reader).unwrap();
        assert!(!reader.more_rbsp_data());
        assert!(reader.read_bit().unwrap());
        assert_eq!(sps_parsed.seq_parameter_set_id, 0);
        assert_eq!(Sps::try_from(&nalu).unwrap().seq_parameter_set_id, 0);
    }
}
