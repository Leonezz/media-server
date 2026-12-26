#[cfg(test)]
mod test {
    use wire_codec::{BitDecode, BitEncode, BitWrite, MsbBitWriter, RbspBitReader};

    use crate::vui::{
        AspectRatioInfo, BitstreamRestriction, ColourDescription, TimingInfo, VideoSignalType,
        VuiParameters,
    };

    #[test]
    fn hrd_schedule_count_follows_entries_and_is_bounded() {
        use crate::vui::hrd_parameters::{HrdParameters, SchedSel};
        for count in [0, 1, 32, 33] {
            let hrd = HrdParameters {
                bit_rate_scale: 1,
                cpb_size_scale: 1,
                sched_sels: (0..count)
                    .map(|i| SchedSel {
                        bit_rate_value_minus1: i,
                        cpb_size_value_minus1: count - i,
                        cbr_flag: true,
                    })
                    .collect(),
                initial_cpb_removal_delay_length_minus1: 7,
                cpb_removal_delay_length_minus1: 7,
                dpb_output_delay_length_minus1: 7,
                time_offset_length: 12,
            };
            let mut writer = MsbBitWriter::new();
            let encoded = hrd.encode_bits(&mut writer);
            if count == 0 || count > 32 {
                assert!(encoded.is_err());
                continue;
            }
            encoded.unwrap();
            writer.write_rbsp_trailing_bits();
            let ebsp = writer.into_ebsp_bytes();
            let mut reader = RbspBitReader::new(&ebsp);
            let parsed = HrdParameters::decode_bits(&mut reader).unwrap();
            assert_eq!(parsed.sched_sels.len(), count as usize);
            assert_eq!(parsed.time_offset_length, 12);
            assert!(!reader.more_rbsp_data());
        }
    }

    #[test]
    fn test_vui() {
        let mut vui = VuiParameters {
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
        };

        let mut writer = MsbBitWriter::new();
        vui.encode_bits(&mut writer).unwrap();
        writer.write_rbsp_trailing_bits();
        let ebsp = writer.into_ebsp_bytes();

        let mut reader = RbspBitReader::new(&ebsp);
        let vui_parsed = VuiParameters::decode_bits(&mut reader).unwrap();
        assert!(!reader.more_rbsp_data());
        assert_eq!(
            vui_parsed.timing_info.as_ref().unwrap().num_units_in_tick,
            1
        );
        assert_eq!(vui_parsed.timing_info.as_ref().unwrap().time_scale, 60);
        // A presence flag is a function of the corresponding Option, including after edits.
        vui.video_signal_type.as_mut().unwrap().colour_description = None;
        vui.timing_info = None;
        let mut writer = MsbBitWriter::new();
        vui.encode_bits(&mut writer).unwrap();
        writer.write_rbsp_trailing_bits();
        let bytes = writer.into_ebsp_bytes();
        let mut reader = RbspBitReader::new(&bytes);
        let updated = VuiParameters::decode_bits(&mut reader).unwrap();
        assert!(
            updated
                .video_signal_type
                .unwrap()
                .colour_description
                .is_none()
        );
        assert!(updated.timing_info.is_none());
        assert!(updated.bitstream_restriction.is_some());
        assert!(!reader.more_rbsp_data());

        vui.low_delay_hrd_flag = Some(true);
        let mut invalid = MsbBitWriter::new();
        assert!(vui.encode_bits(&mut invalid).is_err());
        assert_eq!(invalid.bits_written(), 0);
        vui.low_delay_hrd_flag = None;
        let sar = vui.aspect_ratio_info.as_mut().unwrap();
        sar.aspect_ratio_idc = crate::vui::AspectRatioIdc::ExtendedSAR;
        assert!(sar.encode_bits(&mut invalid).is_err());
        assert_eq!(invalid.bits_written(), 0);
    }
}
