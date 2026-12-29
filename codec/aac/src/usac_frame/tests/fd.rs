use super::*;

fn fd(frame: &UsacFrame) -> &FdPrefix {
    match leading_core(frame) {
        CoreElement::Single(ChannelPrefix::FrequencyDomain(prefix))
        | CoreElement::Pair {
            first: ChannelPrefix::FrequencyDomain(prefix),
            ..
        } => prefix,
        _ => panic!("expected a leading FD core"),
    }
}

fn stereo(frame: &UsacFrame) -> &StereoTools {
    let FdTools::Stereo(tools) = &fd(frame).tools else {
        panic!("expected stereo tools")
    };
    tools
}

#[test]
fn local_noise_and_warp_precede_band_differences_and_arithmetic_reset() {
    let config = &[0x19, 0x08, 0x18];
    let bytes = &[
        0x0c, 0x94, 0xc4, 0x48, 0x29, 0xcb, 0xb8, 0x29, 0xcb, 0xbc, 0xa4, 0x60,
    ];
    let (frame, tree) = checked(config, bytes);
    let stream = &fd(&frame).fd_channel_stream;
    assert_eq!(stream.global_gain, 100);
    assert_eq!(
        stream.noise_filling,
        Some(NoiseFilling {
            noise_level: 5,
            noise_offset: 6
        })
    );
    let info = stream.ics_info.unwrap();
    assert_eq!(info.window_shape, TransformShape::KaiserBessel);
    assert_eq!(info.window_sequence, WindowSequence::OnlyLong);
    assert_eq!(info.max_sfb, 4);
    assert_eq!(
        stream.tw_data.unwrap().tw_ratio,
        Some([0, 1, 2, 3, 4, 5, 6, 7, 0, 1, 2, 3, 4, 5, 6, 7])
    );
    assert_eq!(stream.scale_factor_data.groups[0].hcod_sf, [-1, 1, 0]);
    assert_eq!(stream.ac_spectral_data.arith_reset_flag, Some(true));
    span(&tree, "fd_channel_stream.global_gain", 3, 11);
    span(&tree, "noise_filling.noise_offset", 14, 19);
    span(&tree, "tw_data.node[15].tw_ratio", 74, 77);
    span(&tree, "group[0].sfb[1].hcod_sf", 77, 80);
    span(&tree, "ac_spectral_data.arith_reset_flag", 85, 86);
    span(&tree, "byte_alignment", 92, 96);
    for end in 0..bytes.len() {
        let (_, tree) = rejected(config, &bytes[..end]);
        assert_eq!(
            tree.nodes[tree.diagnostics[0].node_id.0 as usize].status,
            NodeStatus::Truncated
        );
    }
}

#[test]
fn short_window_grouping_only_changes_scalefactor_loops() {
    // Two groups (3+5 windows), one compressed two-tap filter, seven empty windows.
    let (frame, tree) = checked(
        MONO,
        &[
            0xaa, 0xb0, 0xb7, 0xa5, 0x44, 0xb6, 0x00, 0x30, 0x20, 0x40, 0x81, 0x02, 0x04, 0x08,
        ],
    );
    let stream = &fd(&frame).fd_channel_stream;
    let info = stream.ics_info.unwrap();
    assert!(info.is_short());
    assert_eq!(info.groups(), 2);
    let groups = &stream.scale_factor_data.groups;
    assert_eq!(groups[0].hcod_sf, [0]);
    assert_eq!(groups[1].hcod_sf, [-1, 1]);
    let windows = &stream.tns_data.as_ref().unwrap().windows;
    assert_eq!(windows.len(), 8);
    let coeff = windows[0].filters[0].coefficients.as_ref().unwrap();
    assert!(coeff.direction && coeff.coef_compress);
    assert_eq!(coeff.coef, [1, 2]);
    assert!(
        windows[1..]
            .iter()
            .all(|w| w.coef_res.is_none() && w.filters.is_empty())
    );
    assert_eq!(stream.ac_spectral_data.arith_reset_flag, None);
    span(&tree, "ics_info.scale_factor_grouping", 18, 25);
    span(&tree, "group[1].sfb[0].hcod_sf", 26, 29);
    span(&tree, "window[0].filter[0].tap[1].coef", 46, 48);
    span(&tree, "window[7].n_filt", 54, 55);
    span(&tree, "byte_alignment", 110, 112);
}

#[test]
fn zero_order_filters_still_advance_the_tns_band_boundary() {
    let (frame, tree) = checked(MONO, &[0xac, 0x80, 0x0a, 0x68, 0x48, 0x41, 0x58]);
    let window = &fd(&frame)
        .fd_channel_stream
        .tns_data
        .as_ref()
        .unwrap()
        .windows[0];
    assert_eq!(window.coef_res, Some(true));
    assert_eq!(
        window.filters[0],
        TnsFilter {
            length: 13,
            coefficients: None
        }
    );
    assert_eq!(window.filters[1].length, 36);
    assert_eq!(
        window.filters[1].coefficients.as_ref().unwrap().coef,
        [2, 11]
    );
    span(&tree, "window[0].filter[1].length", 33, 39);
    span(&tree, "filter[1].tap[1].coef", 49, 53);
    let (_, tree) = rejected(MONO, &[0xac, 0x80, 0x0a, 0x70, 0x48, 0x41, 0x5d]);
    let field = tree.find_by_path("filter[1].length").unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(tree.diagnostics[0].node_id, field.id);
}

#[test]
fn shared_stereo_tools_use_the_wider_mask_and_per_channel_scalefactors() {
    let (frame, tree) = checked(
        &[0x19, 0x10, 0x30],
        &[
            0x98, 0x08, 0x1b, 0x6d, 0x08, 0x26, 0x53, 0xa1, 0x99, 0x41, 0x80,
        ],
    );
    let tools = stereo(&frame);
    let window = tools.window.as_ref().unwrap();
    assert_eq!(window.ics_info.max_sfb, 2);
    assert_eq!(window.max_sfb1, Some(3));
    let StereoMask::PerBand(groups) = &window.mask else {
        panic!()
    };
    assert_eq!(groups[0].ms_used, [true, false, true]);
    assert_eq!(tools.tw_data, Some(TimeWarp { tw_ratio: None }));
    let tns = tools.tns.as_ref().unwrap();
    assert!(tns.tns_on_lr);
    assert!(matches!(tns.placement, TnsPlacement::Shared(_)));
    let stream = &fd(&frame).fd_channel_stream;
    assert!(stream.tw_data.is_none() && stream.ics_info.is_none() && stream.tns_data.is_none());
    assert_eq!(stream.scale_factor_data.groups[0].hcod_sf, [1]);
    span(&tree, "stereo_core_tool_info.max_sfb1", 15, 21);
    span(&tree, "ms_group[0].sfb[2].ms_used", 25, 26);
    span(&tree, "tns_data.window[0].filter[0].tap[0].coef", 45, 48);
    span(&tree, "fd_channel_stream.global_gain", 48, 56);
    let CoreElement::Pair {
        second: Some(SecondChannel::Stereo(right)),
        ..
    } = leading_core(&frame)
    else {
        panic!()
    };
    assert_eq!(right.scale_factor_data.groups[0].hcod_sf, [0, 0]);
    assert!(right.tw_data.is_none() && right.ics_info.is_none() && right.tns_data.is_none());
    span(
        &tree,
        "second_channel.fd_channel_stream.global_gain",
        66,
        74,
    );
    span(&tree, "byte_alignment", 82, 88);
}

#[test]
fn separate_windows_do_not_signal_common_tns() {
    for (bytes, placement, start) in [
        (
            &[0x91, 0x64, 0x00, 0x15, 0x40, 0x00][..],
            TnsPlacement::Right,
            46,
        ),
        (
            &[0x94, 0x64, 0x00, 0x20, 0x80, 0xaa, 0x00, 0x00][..],
            TnsPlacement::Left,
            57,
        ),
    ] {
        let (frame, tree) = checked(PAIR, bytes);
        assert!(tree.find_by_path("common_tns").is_none());
        assert_eq!(stereo(&frame).tns.as_ref().unwrap().placement, placement);
        assert_eq!(
            fd(&frame).fd_channel_stream.tns_data.is_some(),
            placement == TnsPlacement::Left
        );
        let CoreElement::Pair {
            second: Some(SecondChannel::Stereo(right)),
            ..
        } = leading_core(&frame)
        else {
            panic!()
        };
        assert_eq!(right.tns_data.is_some(), placement == TnsPlacement::Right);
        assert_eq!(frame.tail().start, start);
    }
}

fn prediction(frame: &UsacFrame) -> &ComplexPrediction {
    let mask = &stereo(frame).window.as_ref().unwrap().mask;
    let StereoMask::Complex(Some(pred)) = mask else {
        panic!()
    };
    pred
}

#[test]
fn mdst_reference_requires_matching_transform_lengths_when_known() {
    let cfg = UsacConfig::decode_exact(PAIR).unwrap();
    let (long, _) = checked(PAIR, &[0x88, 2, 0, 0, 0]);
    let (short, _) = checked(PAIR, &[0x8c, 0x0f, 0xf0, 0, 0]);
    // Both reinitialize arithmetic coding independently of the MDST.
    let previous_long = &[
        0x08, 0x07, 0xde, 0x5d, 0x24, 0x12, 0x78, 0xdb, 0x52, 0x6b, 0,
    ][..];
    let previous_short = &[0x0c, 0x0f, 0xfe, 0xe0, 0x10, 0x04][..];
    for (same, different, au, start) in [
        (&long, &short, previous_long, 20),
        (&short, &long, previous_short, 25),
    ] {
        let (cold, tree) = checked(PAIR, au);
        assert_eq!(prediction(&cold).use_prev_frame, Some(true));
        span(&tree, "use_prev_frame", start, start + 1);
        assert_eq!(after(PAIR, same, au).0, cold);
        let (err, tree) = rejected_with(FrameContext::new(&cfg).with_previous(different), au);
        assert!(matches!(err, AACCodecError::InvalidSyntax(_)));
        let field = tree.find_by_path("use_prev_frame").unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, field.id);
        assert_eq!(field.span.start.to_wire_bits(), start as u64);
    }
}

#[test]
fn mdst_reference_rejects_either_previous_lpd_channel_even_when_pending() {
    let cfg = UsacConfig::decode_exact(PAIR).unwrap();
    let packet = [
        0x08, 0x07, 0xde, 0x5d, 0x24, 0x12, 0x78, 0xdb, 0x52, 0x6b, 0,
    ];
    let mut off = packet;
    off[2] &= !0x08; // use_prev_frame at bit 20
    for previous in [
        MIXED,
        &[0xc3, 0x28, 0, 0x18, 7, 0xec, 0, 0, 0],
        &[0x26, 0x40, 0x08], // left spectrum unresolved, right mode known
    ] {
        let (frame, _) = checked(PAIR, previous);
        let ctx = FrameContext::new(&cfg).with_previous(&frame);
        let (err, tree) = rejected_with(ctx, &packet);
        assert!(matches!(err, AACCodecError::InvalidSyntax(_)));
        let field = tree.find_by_path("use_prev_frame").unwrap();
        assert_eq!(tree.diagnostics[0].node_id, field.id);
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.start.to_wire_bits(), 20);
        assert_eq!(after(PAIR, &frame, &off).0.end, FrameEnd::Aligned);
    }
}

#[test]
fn odd_band_prediction_respects_selection_and_reverses_the_huffman_sign() {
    let (frame, tree) = checked(PAIR, &[0x09, 0x17, 0xaf, 0x45, 0x44, 0x90, 0x60]);
    let pred = prediction(&frame);
    assert_eq!(
        pred.selection.as_ref().unwrap()[0].cplx_pred_used,
        [true, false, true]
    );
    assert_eq!(pred.pred_dir, PredictionDirection::SideToMid);
    assert_eq!(pred.use_prev_frame, Some(true));
    assert_eq!(pred.delta_code_time, Some(false));
    assert_eq!(
        pred.coefficients,
        [
            PredictionDelta {
                hcod_sf_re: 1,
                hcod_sf_im: Some(0)
            },
            PredictionDelta {
                hcod_sf_re: -1,
                hcod_sf_im: Some(1)
            },
        ]
    );
    span(&tree, "usage[0].band[4].cplx_pred_used", 20, 21);
    span(&tree, "group[0].band[4].hcod_sf_im", 33, 36);
    span(&tree, "arith_reset_flag", 48, 49);
    let (frame, tree) = checked(PAIR, &[0x89, 0x0f, 0xc9, 0x49, 0x20, 0xcc, 0xc0, 0xc0]);
    let pred = prediction(&frame);
    assert!(
        pred.selection.is_none() && pred.use_prev_frame.is_none() && pred.delta_code_time.is_none()
    );
    assert_eq!(
        pred.coefficients,
        [
            PredictionDelta {
                hcod_sf_re: 1,
                hcod_sf_im: None
            },
            PredictionDelta {
                hcod_sf_re: -1,
                hcod_sf_im: None
            }
        ]
    );
    span(&tree, "group[0].band[2].hcod_sf_re", 23, 27);
    span(&tree, "fd_channel_stream.global_gain", 27, 35);
}

#[test]
fn transform_length_and_sample_rate_select_the_actual_band_limit() {
    // At 48 kHz the 768-line transform uses 41 bands from the 64 kHz table.
    let short_core = &[0x18, 0x08, 0x00];
    let (frame, tree) = checked(
        short_core,
        &[0x8a, 0x02, 0x90, 0x00, 0x00, 0x00, 0x00, 0x01, 0x80],
    );
    assert_eq!(fd(&frame).fd_channel_stream.ics_info.unwrap().max_sfb, 41);
    span(&tree, "group[0].sfb[40].hcod_sf", 59, 60);
    for (config, bytes, path) in [
        (
            short_core.as_slice(),
            &[0x80, 0x02, 0xa0][..],
            "ics_info.max_sfb",
        ),
        (MONO, &[0x80, 0x03, 0x20], "ics_info.max_sfb"),
        (PAIR, &[0x88, 0x05, 0x91, 0xf8], "max_sfb1"),
        (
            &[0x19, 0x00, 0x46, 0x10],
            &[0x9c, 0xc0, 0x00],
            "window_sequence",
        ),
        (MONO, &[0x80, 0x00, 0x29], "hcod_sf"),
        (MONO, &[0x9f, 0xe0, 0x2a, 0x80], "hcod_sf"),
    ] {
        let (err, tree) = rejected(config, bytes);
        assert!(
            matches!(err, AACCodecError::InvalidSyntax(_)),
            "{path}: {err:?}"
        );
        let field = tree.find_by_path(path).unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, field.id);
    }
}

#[test]
fn huffman_lookahead_cannot_commit_bits_beyond_the_access_unit() {
    let (frame, tree) = checked(MONO, &[0x8c, 0x80, 0x2f, 0xff, 0xfe, 0x30]);
    assert_eq!(
        fd(&frame).fd_channel_stream.scale_factor_data.groups[0].hcod_sf,
        [-47]
    );
    span(&tree, "group[0].sfb[1].hcod_sf", 20, 39);
    span(&tree, "byte_alignment", 45, 48);
    for (bytes, path) in [
        (&[0x8c, 0x80, 0x2f], "hcod_sf"),
        (&[0x0c, 0x80, 0x50], "arith_reset_flag"),
    ] {
        let (_, tree) = rejected(MONO, bytes);
        let field = tree.find_by_path(path).unwrap();
        assert_eq!(field.status, NodeStatus::Truncated);
        assert_eq!(tree.diagnostics[0].node_id, field.id);
    }
}
