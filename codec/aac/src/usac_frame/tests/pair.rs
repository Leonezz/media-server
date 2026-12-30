use super::*;
use wire_codec::{BitWrite, MsbBitWriter, SyntaxValue};

const MIXED_AFTER_FD: &[u8] = &[0xa0, 0x00, 0x00, 0x64, 0x00, 0x03, 0x00, 0xfd, 0xbf, 0xb0];

fn stereo_channels(frame: &UsacFrame) -> (&FdChannel, &FdChannel) {
    let CoreElement::Pair {
        first: ChannelPrefix::FrequencyDomain(fd),
        second: Some(SecondChannel::Stereo(right)),
    } = leading_core(frame)
    else {
        panic!("expected two frequency-domain channels")
    };
    (&fd.fd_channel_stream, right)
}

fn coefficients(channel: &FdChannel) -> [i32; 4] {
    let Spectrum::Decoded(windows) = &channel.ac_spectral_data.spectrum else {
        panic!("missing spectrum")
    };
    let mut it = windows[0].coefficients();
    std::array::from_fn(|_| it.next().unwrap())
}

#[test]
fn each_channel_continues_only_its_own_model() {
    // A common window with one band. The same models would decode
    // different coefficients if the left and right histories were swapped.
    let (first, tree) = checked(
        PAIR,
        &[0x88, 0x06, 0x32, 0x02, 0x4f, 0x1b, 0x65, 0x7a, 0xc0],
    );
    let (l, r) = stereo_channels(&first);
    assert_eq!(coefficients(l), [-13, 5, 0, 2]);
    assert_eq!(coefficients(r), [0, 0, 1, 0]);
    span(&tree, "core.fd_channel_stream.fac_data_present", 51, 52);
    span(
        &tree,
        "second_channel.fd_channel_stream.global_gain",
        52,
        60,
    );
    span(
        &tree,
        "second_channel.fd_channel_stream.fac_data_present",
        66,
        67,
    );
    let both = &[0x08, 0x06, 0x32, 0x3e, 0x8b, 0x8a, 0xe0, 0x04, 0xea, 0x00];
    let left_reset = &[
        0x08, 0x06, 0x32, 0x41, 0x27, 0x8d, 0xb2, 0xb8, 0x01, 0x3a, 0x80,
    ];
    let right_reset = &[0x08, 0x06, 0x32, 0x3e, 0x8b, 0x8a, 0xfa, 0xc0];
    for (bytes, left, right, end) in [
        (both.as_slice(), [0, 1, -3, 0], [-2, 3, 0, -1], 73),
        (left_reset.as_slice(), [-13, 5, 0, 2], [-2, 3, 0, -1], 83),
        (right_reset.as_slice(), [0, 1, -3, 0], [0, 0, 1, 0], 59),
    ] {
        let (frame, _) = after(PAIR, &first, bytes);
        let (l, r) = stereo_channels(&frame);
        assert_eq!(coefficients(l), left);
        assert_eq!(coefficients(r), right);
        assert_eq!(frame.tail().start, end);
    }
    let (cold, tree) = checked(PAIR, both);
    assert!(matches!(
        leading_core(&cold),
        CoreElement::Pair {
            second: Some(SecondChannel::Pending(CoreMode::FrequencyDomain)),
            ..
        }
    ));
    assert!(tree.find_by_path("second_channel").is_none());
    span(&tree, "coded_data", 26, 80);
    let (partial, tree) = checked(PAIR, left_reset);
    let (l, r) = stereo_channels(&partial);
    assert!(l.is_complete() && !r.is_complete());
    let config = UsacConfig::decode_exact(PAIR).unwrap();
    assert!(partial.synthesis_history(&config).is_none());
    assert!(checked(PAIR, MIXED).0.synthesis_history(&config).is_none());
    let saved = first.synthesis_history(&config).unwrap();
    let from_saved = FrameContext::new(&config).with_synthesis_history(&saved);
    assert_eq!(
        UsacFrame::decode_with_exact(both.as_slice(), from_saved).unwrap(),
        after(PAIR, &first, both).0
    );
    assert!(
        tree.find_by_path("second_channel.fd_channel_stream.fac_data_present")
            .is_none()
    );
    span(&tree, "coded_data", 62, 88);
    // The following frame can continue the left stream without pretending
    // the missing right stream supplied the same context.
    let (next, _) = after(PAIR, &partial, both);
    let (l, r) = stereo_channels(&next);
    assert_eq!(coefficients(l), [0, 1, -3, 0]);
    assert!(!r.is_complete());
}

#[test]
fn both_local_tns_and_truncated_second_stream_are_reported_in_order() {
    let bytes = &[0x92, 0xc8, 0, 0x0c, 0xc0, 0];
    let (frame, tree) = checked(PAIR, bytes);
    let (l, r) = stereo_channels(&frame);
    assert!(l.tns_data.is_some() && r.tns_data.is_some());
    span(
        &tree,
        "core.fd_channel_stream.tns_data.window[0].n_filt",
        24,
        26,
    );
    span(
        &tree,
        "second_channel.fd_channel_stream.tns_data.window[0].n_filt",
        44,
        46,
    );
    let (_, bad) = rejected(PAIR, &bytes[..4]);
    let gain = bad
        .find_by_path("second_channel.fd_channel_stream.global_gain")
        .unwrap();
    assert_eq!(gain.status, NodeStatus::Truncated);
    assert_eq!(bad.diagnostics[0].node_id, gain.id);
    assert_eq!(gain.span.end.to_wire_bits(), 32);
}

fn transition(frame: &UsacFrame) -> &FacData {
    let CoreElement::Single(ChannelPrefix::FrequencyDomain(fd)) = leading_core(frame) else {
        panic!()
    };
    fd.fd_channel_stream.fac_data.as_ref().unwrap()
}

#[test]
fn fac_uses_actual_window_duration_and_checks_the_previous_domain() {
    let long = &[0x8c, 0x80, 0x0c, 0x50, 0, 0];
    let short = &[0x8c, 0x90, 0x3f, 0xff, 0x80, 0x00];
    for (config, n) in [(MONO, 16), (&[0x18, 0x08, 0], 12)] {
        for (bytes, count, pos, gain) in [
            (long.as_slice(), n, 28, 69),
            (short.as_slice(), n / 2, 33, 127),
        ] {
            let end: usize = pos + count;
            let (frame, tree) = checked(config, &bytes[..end.div_ceil(8)]);
            let fac = transition(&frame);
            assert_eq!(fac.fac_gain, gain);
            assert_eq!(fac.code_book_indices.len(), count);
            assert!(fac.code_book_indices.iter().all(|v| u8::from(v.qn()) == 0
                && v.code_book_index().is_none()
                && v.kv().is_none()
                && v.coefficients() == [0; 8]));
            span(&tree, "fac_data.fac_gain", pos - 7, pos);
            span(
                &tree,
                &format!("fac_data.code_book_indices[{}].qn", count - 1),
                pos + count - 1,
                pos + count,
            );
        }
    }
    let (acelp, _) = checked(MONO, &lpd::acelp_after_fd(false));
    let (next, _) = after(MONO, &acelp, long);
    assert_eq!(transition(&next).fac_gain, 69);
    let (tcx, _) = checked(MONO, TCX);
    for prior in [&next, &tcx] {
        let tree = rejected_after(MONO, prior, long);
        let node = tree.find_by_path("fac_data_present").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, node.id);
    }
}

#[test]
fn avq_indices_use_their_full_width_through_q36() {
    for q in 2_u8..=36 {
        let mut w = MsbBitWriter::new();
        // Independent FD with no active bands, FAC gain 69.
        w.write_bits(28, 0x8c800c5).unwrap();
        for _ in 1..q {
            w.write_bit(true)
        }
        w.write_bit(false);
        // Qn has 4n address bits in total. Fill them with ones so
        // any misplaced boundary changes a neighbouring zero vector.
        for _ in 0..4 * usize::from(q) {
            w.write_bit(true)
        }
        w.write_bits(15, 0).unwrap();
        let end = w.bits_written();
        let (frame, tree) = checked(MONO, &w.into_vec());
        let value = &transition(&frame).code_book_indices[0];
        assert_eq!(u8::from(value.qn()), q);
        let bits = match q {
            2 => 8,
            n if n % 2 == 0 => 16,
            _ => 12,
        };
        assert_eq!(value.code_book_index(), Some((u16::MAX) >> (16 - bits)));
        let k = (4 * usize::from(q) - bits) / 8;
        assert_eq!(value.kv(), (k != 0).then(|| [u16::MAX >> (16 - k); 8]));
        let decoded = value.coefficients();
        match q {
            2 => assert_eq!(decoded, [0, 0, 0, 0, 0, 0, 0, -4]),
            3 => assert_eq!(decoded, [0, 0, 0, 0, 0, 0, 0, -8]),
            4 => assert_eq!(decoded, [0, 0, 0, 0, 0, 0, 0, -20]),
            5 => assert_eq!(decoded, [1, -1, -1, -1, -1, -1, -1, -15]),
            36 => assert_eq!(decoded, [-17, -3, -3, -3, -3, -3, -3, -1_310_721]),
            _ => {}
        }
        for (i, v) in decoded.into_iter().enumerate() {
            let path = format!("code_book_indices[0].coefficient[{i}].avq_value");
            span(&tree, &path, end - 15, end - 15);
            assert_eq!(
                tree.find_by_path(&path).unwrap().value,
                SyntaxValue::Int(i64::from(v))
            );
        }
        let base = 28 + usize::from(q);
        span(&tree, "code_book_indices[0].qn", 28, base);
        span(
            &tree,
            "code_book_indices[0].code_book_index",
            base,
            base + bits,
        );
        if k != 0 {
            span(
                &tree,
                "code_book_indices[0].component[7].kv",
                end - 15 - k,
                end - 15,
            );
        }
        assert_eq!(frame.tail().start, end);
    }
    assert!(CodebookNumber::try_from(1).is_err());
    assert!(CodebookNumber::try_from(37).is_err());
    // Thirty-six ones are invalid even when followed by a stop bit.
    let (_, tree) = rejected(MONO, &[0x8c, 0x80, 0x0c, 0x5f, 0xff, 0xff, 0xff, 0xff, 0]);
    let field = tree.find_by_path("code_book_indices[0].qn").unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.end.to_wire_bits(), 64);
    assert_eq!(tree.diagnostics[0].node_id, field.id);
}

#[test]
fn extension_distances_are_wide_and_partial_indices_have_no_coefficients() {
    let mut w = MsbBitWriter::new();
    w.write_bits(28, 0x8c800c5).unwrap();
    // Q33, Q3 permutation 2719. The two candidate squared errors
    // exceed i32::MAX, and the smaller one has even coordinates.
    w.write_bits(32, u64::from(u32::MAX)).unwrap();
    w.write_bit(false);
    w.write_bits(12, 2719).unwrap();
    w.write_bits(15, 0x4000).unwrap();
    for _ in 1..8 {
        w.write_bits(15, 0).unwrap();
    }
    w.write_bits(15, 0).unwrap();
    let bytes = w.into_vec();
    let (frame, tree) = checked(MONO, &bytes);
    assert_eq!(
        transition(&frame).code_book_indices[0].coefficients(),
        [65_536, 131_072, 0, 0, 0, 65_536, 0, -65_536]
    );
    let path = "code_book_indices[0].component[7].kv";
    span(&tree, path, 178, 193);
    let (_, bad) = rejected(MONO, &bytes[..24]);
    let field = bad.find_by_path(path).unwrap();
    assert_eq!(field.status, NodeStatus::Truncated);
    assert_eq!(bad.diagnostics[0].node_id, field.id);
    assert!(bad.find_by_path("avq_value").is_none());
}

#[test]
fn byte_aligned_spectral_data_still_requires_the_fac_flag() {
    for (config, data) in [
        (&[0x19, 0, 0x46, 0x10][..], &[0xb2, 0, 0x6a]),
        (&[0x19, 0x08, 0x10], &[0x8c, 0x80, 0x17]),
    ] {
        let (_, bad) = rejected(config, data);
        let missing = bad.find_by_path("fac_data_present").unwrap();
        assert_eq!(missing.status, NodeStatus::Truncated);
        assert_eq!(missing.span.start.to_wire_bits(), 24);
        let mut bytes = data.to_vec();
        bytes.push(0);
        let (_, tree) = checked(config, &bytes);
        span(&tree, "fac_data_present", 24, 25);
    }
}

#[test]
fn a_frame_length_switch_discards_even_an_unresolved_previous_mode() {
    let fac = &[0x8c, 0x80, 0x0c, 0x50, 0, 0];
    let small = &[0x18, 0x08, 0];
    for bytes in [TCX, &[0x0c, 0x80, 0x17, 0x6b, 0xe0]] {
        let (old, _) = checked(small, bytes);
        let (next, _) = after(MONO, &old, fac);
        assert_eq!(transition(&next).fac_gain, 69);
    }
}

#[test]
fn lfe_cannot_transition_from_acelp_even_without_history() {
    let (_, tree) = rejected(&[0x19, 0, 0x46, 0x10], &[0x80, 0, 0x20, 0, 0, 0]);
    let node = tree.find_by_path("fac_data_present").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.id, tree.diagnostics[0].node_id);
    assert!(tree.find_by_path("fac_gain").is_none());
}

#[test]
fn an_unlocated_right_stream_still_has_a_known_coding_domain() {
    let (cold, _) = checked(
        PAIR,
        &[0x08, 0x06, 0x32, 0x3e, 0x8b, 0x8a, 0xe0, 0x04, 0xea, 0x00],
    );
    let data = &[
        0x88, 0x06, 0x32, 0x02, 0x4f, 0x1b, 0x65, 0x7a, 0xe1, 0x40, 0x00, 0x00,
    ];
    let (fresh, _) = checked(PAIR, data);
    assert!(stereo_channels(&fresh).1.fac_data.is_some());
    let tree = rejected_after(PAIR, &cold, data);
    let field = tree
        .find_by_path("second_channel.fd_channel_stream.fac_data_present")
        .unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.id, tree.diagnostics[0].node_id);
}

#[test]
fn a_completed_left_tcx_locates_the_fd_stream_but_a_cold_one_does_not() {
    let (full, tree) = checked(
        PAIR,
        &[0xc3, 0x28, 0x00, 0x18, 0x07, 0xec, 0x00, 0x00, 0x00],
    );
    assert!(matches!(
        leading_core(&full),
        CoreElement::Pair {
            first: ChannelPrefix::LinearPrediction(_),
            second: Some(SecondChannel::Separate(ChannelPrefix::FrequencyDomain(_)))
        }
    ));
    span(&tree, "second_channel.tns_data_present", 47, 48);
    span(
        &tree,
        "second_channel.fd_channel_stream.fac_data_present",
        65,
        66,
    );
    for (bytes, mode) in [
        ([0x43, 0x28, 0x00, 0x33], CoreMode::FrequencyDomain),
        ([0x63, 0x28, 0x00, 0x33], CoreMode::LinearPrediction),
    ] {
        let (cold, tree) = checked(PAIR, &bytes);
        assert!(
            matches!(leading_core(&cold),CoreElement::Pair{second:Some(SecondChannel::Pending(m)),..} if *m==mode)
        );
        span(&tree, "coded_data", 25, 32);
        assert!(tree.find_by_path("second_channel").is_none());
        let (good, bad) = match mode {
            CoreMode::FrequencyDomain => (MIXED_AFTER_FD, MIXED),
            CoreMode::LinearPrediction => (MIXED, MIXED_AFTER_FD),
        };
        after(PAIR, &cold, good);
        let tree = rejected_after(PAIR, &cold, bad);
        let node = tree
            .find_by_path("second_channel.lpd_channel_stream.core_mode_last")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, node.id);
    }
}

#[test]
fn stalled_right_tcx_preserves_only_the_completed_left_model() {
    // A reset FD spectrum followed by a TCX with arith_reset_flag=0.
    let (cold, tree) = checked(
        PAIR,
        &[
            0x26, 0x40, 0x0c, 0x12, 0x78, 0xdb, 0x0c, 0xa0, 0, 4, 3, 0xf6,
        ],
    );
    let CoreElement::Pair {
        first: ChannelPrefix::FrequencyDomain(left),
        second: Some(SecondChannel::Separate(ChannelPrefix::LinearPrediction(right))),
    } = leading_core(&cold)
    else {
        panic!()
    };
    assert_eq!(coefficients(&left.fd_channel_stream), [-13, 5, 0, 2]);
    assert!(matches!(right.tail, LpdTail::NeedsPreviousWindow { .. }));
    assert!(!leading_core(&cold).is_complete());
    span(&tree, "coded_data", 71, 96);
    let (next, _) = after(
        PAIR,
        &cold,
        &[0x08, 0x06, 0x32, 0x3e, 0x8b, 0x8a, 0xe0, 0x04, 0xea, 0x00],
    );
    let (left, right) = stereo_channels(&next);
    assert_eq!(coefficients(left), [0, 1, -3, 0]);
    assert_eq!(
        right.ac_spectral_data.spectrum,
        Spectrum::NeedsPreviousWindow
    );
}

#[test]
fn edited_pairs_cannot_seed_history_with_inconsistent_stereo_tools() {
    let pair: &[u8] = &[0x31, 0x10, 0x20];
    let config = UsacConfig::decode_exact(pair).unwrap();
    let (mixed, _) = checked(pair, MIXED_AFTER_FD);
    let (joint, _) = checked(
        pair,
        &[0x88, 0x06, 0x32, 0x02, 0x4f, 0x1b, 0x65, 0x7a, 0xc0],
    );
    let CoreElement::Pair {
        first: individual,
        second: Some(SecondChannel::Separate(lpd)),
    } = leading_core(&mixed)
    else {
        panic!()
    };
    let CoreElement::Pair {
        first: shared,
        second: Some(right),
    } = leading_core(&joint)
    else {
        panic!()
    };

    for (first, second) in [
        (individual, SecondChannel::Separate(individual.clone())),
        (individual, right.clone()),
        (shared, SecondChannel::Separate(lpd.clone())),
        (lpd, right.clone()),
        (lpd, SecondChannel::Separate(shared.clone())),
        (
            individual,
            SecondChannel::Pending(CoreMode::LinearPrediction),
        ),
    ] {
        let mut edited = mixed.clone();
        let FrameElement::Channel { core, .. } = &mut edited.elements[0] else {
            panic!()
        };
        core.element = CoreElement::Pair {
            first: first.clone(),
            second: Some(second),
        };
        assert_eq!(edited.synthesis_entry(&config), Err(SynthesisLimit::Layout));
        assert!(edited.syntax_history(&config).is_none());
        assert!(edited.synthesis_history(&config).is_none());
    }
}

#[test]
fn a_mixed_pair_needs_both_channels_before_it_can_seed_synthesis() {
    let pair: &[u8] = &[0x31, 0x10, 0x20]; // 24 kHz
    let config = UsacConfig::decode_exact(pair).unwrap();
    let (partial, _) = checked(pair, &[0x26, 0x40, 0x08]);
    assert_eq!(
        partial.synthesis_entry(&config),
        Ok(SynthesisEntry::Dependent)
    );
    assert!(partial.synthesis_history(&config).is_none());
    let (complete, _) = checked(pair, MIXED_AFTER_FD);
    assert_eq!(
        complete.synthesis_entry(&config),
        Ok(SynthesisEntry::Initial)
    );
    let saved = complete.synthesis_history(&config).unwrap();
    let context = FrameContext::new(&config).with_synthesis_history(&saved);
    assert_eq!(
        UsacFrame::decode_with_exact(MIXED, context).unwrap(),
        after(pair, &complete, MIXED).0
    );
}

#[test]
fn pending_right_domain_and_final_fac_have_distinct_synthesis_limits() {
    let config = UsacConfig::decode_exact(PAIR).unwrap();
    let context = FrameContext::new(&config);
    let (unknown, _) = checked(
        PAIR,
        &[0x08, 0x06, 0x32, 0x3e, 0x8b, 0x8a, 0xe0, 0x04, 0xea, 0x00],
    );
    assert_eq!(unknown.end, FrameEnd::NeedsPreviousWindow);
    assert_eq!(
        unknown.synthesis_priming(context),
        Ok(SynthesisPriming::default())
    );
    // The current left spectrum is unresolved but both mode bits
    // were read. The right predecessor may itself be short of a model
    // or a complete TCX at an unsupported core rate.
    for (prior, tool) in [
        (&[0x26, 0x40, 0x08][..], UnsupportedTool::CoreTransition),
        (MIXED, UnsupportedTool::LpdRate),
    ] {
        let (frame, _) = checked(PAIR, prior);
        let history = frame.syntax_history(&config).unwrap();
        assert_eq!(
            unknown.synthesis_priming(context.with_history(&history)),
            Err(SynthesisLimit::Unsupported { bit: 1, tool })
        );
    }
    for (bytes, tool) in [
        // The same mixed pair is legal on an LPD core clock. Here
        // the visible right mode already rules out 48 kHz.
        (&[0x26, 0x40, 0x08][..], UnsupportedTool::LpdRate),
        (MIXED, UnsupportedTool::LpdRate),
        (
            &[
                0x88, 0x06, 0x32, 0x02, 0x4f, 0x1b, 0x65, 0x7a, 0xe1, 0x40, 0, 0,
            ],
            UnsupportedTool::Fac,
        ),
    ] {
        let (frame, _) = checked(PAIR, bytes);
        assert_eq!(
            frame.synthesis_priming(context),
            Err(SynthesisLimit::Unsupported { bit: 1, tool })
        );
    }
}
