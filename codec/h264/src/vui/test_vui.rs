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
    fn vui_resolves_shared_codes_only_after_reading_the_whole_field() {
        use codec_h26x::vui::{AspectRatioIdc, ChromaSampleLocType, VideoFormat};
        use wire_codec::{
            BitHit, InspectValues, NodeStatus, SyntaxValue, ValueStatus, WireInspect,
        };

        // Aspect ratio 5, no overscan, video format 7, no colour description,
        // and top/bottom chroma positions ue(2) = 011 and ue(5) = 00110.
        let data = [0x82, 0xbc, 0xb3, 0x00];
        let plain = VuiParameters::decode_bits(&mut RbspBitReader::new(&data)).unwrap();
        let report = VuiParameters::inspect_slice(&data);
        for vui in [plain, report.parsed.unwrap()] {
            assert_eq!(
                vui.aspect_ratio_info.unwrap().aspect_ratio_idc,
                AspectRatioIdc::Ratio40_33
            );
            assert_eq!(
                vui.video_signal_type.unwrap().video_format,
                VideoFormat::Reserved7
            );
            let loc = vui.chroma_loc_info.unwrap();
            assert_eq!(
                (
                    loc.chroma_sample_loc_type_top_field,
                    loc.chroma_sample_loc_type_bottom_field
                ),
                (2, 5)
            );
        }
        for (path, start, width, code, table) in [
            (
                "aspect_ratio_info.aspect_ratio_idc",
                1,
                8,
                5,
                AspectRatioIdc::TABLE,
            ),
            (
                "video_signal_type.video_format",
                11,
                3,
                7,
                VideoFormat::TABLE,
            ),
            (
                "chroma_loc_info.chroma_sample_loc_type_top_field",
                17,
                3,
                2,
                ChromaSampleLocType::TABLE,
            ),
            (
                "chroma_loc_info.chroma_sample_loc_type_bottom_field",
                20,
                5,
                5,
                ChromaSampleLocType::TABLE,
            ),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(code));
            assert_eq!(node.span.start.to_wire_bits(), start);
            assert_eq!(node.span.effective_bits, width);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert!(std::ptr::eq(
                node.value_info().unwrap(),
                table.lookup(code).unwrap()
            ));
        }
        assert_eq!(
            report
                .tree
                .find_by_path("video_format")
                .unwrap()
                .value_info()
                .unwrap()
                .status,
            ValueStatus::Reserved
        );

        let short = VuiParameters::inspect_slice(&data[..1]);
        assert!(short.parsed.is_err());
        let sar = short.tree.find_by_path("aspect_ratio_idc").unwrap();
        assert_eq!(sar.status, NodeStatus::Truncated);
        assert!(sar.value_info().is_none());
    }

    #[test]
    fn vui_preserves_reserved_codes_and_uses_the_2024_matrix_assignments() {
        use wire_codec::{BitHit, SyntaxValue, ValueStatus, WireInspect};

        // No SAR or overscan, video format 5, limited range, explicit colour.
        let input = [0x35, 0, 2, 17, 0x02];
        let mut reader = RbspBitReader::new(&input);
        let decoded = VuiParameters::decode_bits(&mut reader).unwrap();
        let plain = decoded
            .video_signal_type
            .unwrap()
            .colour_description
            .unwrap();
        let report = VuiParameters::inspect_slice(&input);
        let traced = report
            .parsed
            .unwrap()
            .video_signal_type
            .unwrap()
            .colour_description
            .unwrap();
        for v in [plain, traced] {
            assert_eq!(
                (
                    v.colour_primaries,
                    v.transfer_characteristics,
                    v.matrix_coefficients
                ),
                (0, 2, 17)
            );
        }
        for (i, (name, status)) in [
            ("colour_primaries", ValueStatus::Reserved),
            ("transfer_characteristics", ValueStatus::Unspecified),
            ("matrix_coefficients", ValueStatus::Assigned),
        ]
        .into_iter()
        .enumerate()
        {
            let path = format!("rbsp.video_signal_type.colour_description.{name}");
            let node = report.tree.find_by_path(&path).unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(input[i + 1].into()));
            assert_eq!(node.span.byte_range(), i + 1..i + 2);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert_eq!(node.value_info().unwrap().status, status);
            assert!(
                node.semantics()
                    .refs()
                    .any(|r| r.spec == &media_standards::H273_V4)
            );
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
