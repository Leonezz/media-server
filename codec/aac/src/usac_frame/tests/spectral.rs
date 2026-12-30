use super::*;

const FIRST: &[u8] = &[0x8c, 0x80, 0x10, 0x49, 0xe3, 0x6c];
const NEXT: &[u8] = &[0x0c, 0x80, 0x17, 0xd1, 0x70];

fn spectrum(frame: &UsacFrame) -> &Spectrum {
    let channel = match leading_core(frame) {
        CoreElement::Single(ChannelPrefix::FrequencyDomain(fd))
        | CoreElement::Pair {
            first: ChannelPrefix::FrequencyDomain(fd),
            ..
        } => &fd.fd_channel_stream,
        _ => panic!("expected a leading FD channel"),
    };
    &channel.ac_spectral_data.spectrum
}

fn window(frame: &UsacFrame) -> &SpectralWindow {
    let Spectrum::Decoded(windows) = spectrum(frame) else {
        panic!("missing spectrum")
    };
    let [window] = windows.as_slice() else {
        panic!("expected one long window")
    };
    window
}

#[test]
fn escapes_refinements_finish_and_signs_have_disjoint_bit_ownership() {
    // Starting from reset: ESC ESC 7, refinements 0 and 3, then 8.
    // Only three lines carry signs (negative, positive, positive).
    let (frame, tree) = checked(MONO, FIRST);
    let w = window(&frame);
    assert_eq!(w.lines(), 1024);
    assert_eq!(w.pairs().len(), 2);
    assert_eq!(w.pairs()[0].escapes(), 2);
    assert_eq!(w.pairs()[0].coefficients(), [-13, 5]);
    assert_eq!(w.pairs()[1].coefficients(), [0, 2]);
    assert_eq!(w.coefficients().count(), 1024);
    assert!(w.coefficients().skip(4).all(|x| x == 0));
    span(&tree, "pair[0].msb[0].acod_m", 20, 22);
    span(&tree, "pair[0].msb[2].acod_m", 25, 29);
    span(&tree, "pair[0].lsb[1].acod_r", 31, 33);
    span(&tree, "pair[1].msb[0].acod_m", 33, 41);
    span(&tree, "arith_data[0].arith_finish", 41, 43);
    span(&tree, "coefficient[0].s", 43, 44);
    span(&tree, "coefficient[1].s", 44, 45);
    assert!(tree.find_by_path("coefficient[2].s").is_none());
    span(&tree, "coefficient[3].s", 45, 46);
    span(&tree, "byte_alignment", 47, 48);
    let signed = tree.find_by_path("coefficient[0].x_ac_dec").unwrap();
    assert_eq!(signed.value, wire_codec::SyntaxValue::Int(-13));
    assert_eq!(signed.span.effective_bits, 0);
}

#[test]
fn stop_signals_and_zero_shift_symbols_do_not_consume_lookahead() {
    let (frame, tree) = checked(MONO, &[0x8c, 0x80, 0x16, 0xc3, 0xe0]);
    let w = window(&frame);
    assert!(w.pairs()[1].is_stop());
    assert_eq!(w.coefficients().next(), Some(1));
    assert!(w.coefficients().skip(1).all(|x| x == 0));
    span(&tree, "arith_finish", 32, 34);
    span(&tree, "coefficient[0].s", 34, 35);
    span(&tree, "byte_alignment", 36, 40);
    // Neither symbol is nonzero. The final bit of the AU is the FAC flag.
    let (frame, tree) = checked(MONO, &[0x8c, 0x80, 0x1c]);
    let w = window(&frame);
    assert_eq!(w.pairs().len(), 2);
    assert!(!w.pairs()[0].is_stop());
    assert!(w.coefficients().all(|x| x == 0));
    span(&tree, "pair[0].msb[0].acod_m", 20, 20);
    span(&tree, "pair[1].msb[0].acod_m", 20, 21);
    span(&tree, "arith_finish", 21, 23);
    span(&tree, "fac_data_present", 23, 24);
    assert!(tree.find_by_path("byte_alignment").is_none());
    assert_eq!(frame.tail(), 24..24);
    let (_, tree) = rejected(MONO, &[0x8c, 0x80, 0x1d]);
    assert_eq!(
        tree.find_by_path("fac_gain").unwrap().status,
        NodeStatus::Truncated
    );
}

#[test]
fn the_model_saturates_after_seven_escapes_but_all_planes_are_decoded() {
    let (frame, tree) = checked(
        MONO,
        &[0x8c, 0x80, 0x10, 0x00, 0x00, 0x04, 0x53, 0xac, 0x63, 0xf0],
    );
    let w = window(&frame);
    assert_eq!(w.pairs()[0].escapes(), 9);
    assert_eq!(w.pairs()[0].coefficients(), [1189, -1130]);
    span(&tree, "pair[0].msb[9].acod_m", 44, 48);
    span(&tree, "byte_alignment", 78, 80);
    let (err, tree) = rejected(
        MONO,
        &[
            0x8c, 0x80, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
        ],
    );
    assert!(matches!(
        err,
        AACCodecError::Wire(WireCodecError::LengthOverflow { value: 30, max: 29 })
    ));
    assert_eq!(
        tree.find_by_path("pair[0].msb[29].acod_m").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn cold_dependent_data_waits_for_history_and_explicit_reset_ignores_it() {
    let (first, _) = checked(MONO, FIRST);
    let (cold, tree) = checked(MONO, NEXT);
    assert!(matches!(spectrum(&cold), Spectrum::NeedsPreviousWindow));
    assert!(tree.find_by_path("previous_window_missing").is_some());
    assert!(tree.find_by_path("arith_data[0]").is_none());
    span(&tree, "coded_data", 21, 40);
    let config = UsacConfig::decode_exact(MONO).unwrap();
    let ctx = FrameContext::new(&config).with_previous(&first);
    for (bytes, expected, end) in [
        (NEXT, [0, 1, -3, 0], 38),
        (&[0x0c, 0x80, 0x18, 0x24, 0xf1, 0xb6], [-13, 5, 0, 2], 48),
    ] {
        let report = UsacFrame::inspect_slice_with(bytes, ctx);
        let frame = UsacFrame::decode_with_exact(bytes, ctx).unwrap();
        assert_eq!(report.parsed.unwrap(), frame);
        let w = window(&frame);
        assert!(w.coefficients().take(4).eq(expected));
        assert_eq!(frame.tail().start, end);
        assert!(
            report
                .tree
                .find_by_path("previous_window_missing")
                .is_none()
        );
    }
    // A missing predecessor cannot seed an unrelated following packet.
    let ctx = FrameContext::new(&config).with_previous(&cold);
    let frame = UsacFrame::decode_with_exact(NEXT, ctx).unwrap();
    assert!(matches!(spectrum(&frame), Spectrum::NeedsPreviousWindow));
}

#[test]
fn zero_active_bands_establish_history_without_reading_a_tag() {
    let (first, tree) = checked(MONO, &[0x0c, 0x80, 0x00]);
    assert!(window(&first).arith_finish.is_none());
    assert!(window(&first).coefficients().all(|x| x == 0));
    assert!(tree.find_by_path("previous_window_missing").is_none());
    span(&tree, "byte_alignment", 22, 24);
    let config = UsacConfig::decode_exact(MONO).unwrap();
    let ctx = FrameContext::new(&config).with_previous(&first);
    let frame = UsacFrame::decode_with_exact([0x0c, 0x80, 0x10, 0x10].as_slice(), ctx).unwrap();
    assert!(window(&frame).pairs()[0].is_stop());
    assert_eq!(frame.tail(), 29..32);
}

#[test]
fn nested_access_units_chain_only_their_own_completed_windows() {
    // Two child records start at bits 35 and 99, off the outer byte grid.
    let (frame, tree) = checked(
        ROLL_MONO,
        &[
            0xc2, 0x00, 0x40, 0x00, 0xd0, 0xc8, 0x01, 0x04, 0x9e, 0x36, 0xc0, 0x00, 0xa0, 0xc8,
            0x01, 0x7d, 0x17, 0x00, 0x00, 0x00,
        ],
    );
    let children = &pre_roll(&frame).access_units;
    assert_eq!(children[0].bits, 35..83);
    assert_eq!(children[1].bits, 99..139);
    assert!(
        window(&children[0])
            .coefficients()
            .take(4)
            .eq([-13, 5, 0, 2])
    );
    assert!(
        window(&children[1])
            .coefficients()
            .take(4)
            .eq([0, 1, -3, 0])
    );
    assert_eq!(children[1].tail(), 138..139);
    span(
        &tree,
        "frame[1].access_unit.element[1].core.fd_channel_stream.ac_spectral_data.arith_data[0].arith_finish",
        133,
        135,
    );
    let (_, tree) = rejected(
        ROLL,
        &[
            0xc0, 0xc0, 0x20, 0x00, 0x70, 0x32, 0x00, 0x40, 0xc8, 0x00, 0x00,
        ],
    );
    let bad = tree.find_by_path("pair[0].msb[0].acod_m").unwrap();
    assert_eq!(bad.status, NodeStatus::Truncated);
    assert_eq!(bad.span.end.to_wire_bits(), 59);
    assert_eq!(tree.diagnostics[0].node_id, bad.id);
}

#[test]
fn actual_code_bits_and_finish_bits_must_fit_even_when_lookahead_is_padded() {
    for (config, bytes, path) in [
        (MONO, &[0x8c, 0x80, 0x10], "pair[0].msb[1].acod_m"),
        // Mixed pair. The two zero tuples normalize once, leaving just one finish bit.
        (PAIR, &[0x26, 0x40, 0x0f], "arith_finish"),
    ] {
        let (_, tree) = rejected(config, bytes);
        let field = tree.find_by_path(path).unwrap_or_else(|| {
            panic!(
                "expected {path}, got {}",
                tree.node_path(tree.diagnostics[0].node_id)
            )
        });
        assert_eq!(field.status, NodeStatus::Truncated);
        assert_eq!(tree.diagnostics[0].node_id, field.id);
    }
}

#[test]
fn lfe_restricts_nonzero_lines_without_shortening_the_coded_spectrum() {
    // Seven bands span 28 lines. The last permitted value is -1 on line 23.
    let config = &[0x19, 0x00, 0x46, 0x10];
    let (frame, tree) = checked(config, &[0xb2, 0x01, 0xc0, 0xfc, 0x92, 0x80]);
    let CoreElement::Lfe(channel) = leading_core(&frame) else {
        panic!()
    };
    let Spectrum::Decoded(windows) = &channel.ac_spectral_data.spectrum else {
        panic!()
    };
    assert_eq!(windows[0].pairs()[11].coefficients(), [0, -1]);
    assert!(windows[0].pairs()[12].is_stop());
    span(&tree, "coefficient[23].s", 41, 42);
    for (bytes, msb) in [
        (&[0xb2, 0x01, 0xc0, 0xfd, 0x92, 0xe0][..], 0),
        (&[0xb2, 0x01, 0xc0, 0xfd, 0x2f, 0x45, 0x67, 0x90][..], 1),
    ] {
        let (error, tree) = rejected(config, bytes);
        assert!(matches!(error, AACCodecError::InvalidSyntax(_)));
        let bad = tree
            .find_by_path(&format!("pair[12].msb[{msb}].acod_m"))
            .unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, bad.id);
    }
}

#[test]
fn compact_history_requires_complete_matching_fd_slots_and_owns_no_frame() {
    let cfg = UsacConfig::decode_exact(MONO).unwrap();
    let saved = checked(MONO, FIRST).0.synthesis_history(&cfg).unwrap();
    let ctx = FrameContext::new(&cfg).with_synthesis_history(&saved);
    let next = UsacFrame::decode_with_exact(NEXT, ctx).unwrap();
    assert!(window(&next).coefficients().take(4).eq([0, 1, -3, 0]));
    let (full, _) = checked(MONO, FIRST);
    for len in 0..NEXT.len() {
        let prefix = &NEXT[..len];
        let (a, original) = rejected_with(FrameContext::new(&cfg).with_previous(&full), prefix);
        let (b, compact) = rejected_with(ctx, prefix);
        assert_eq!(format!("{a:?}"), format!("{b:?}"));
        assert_eq!(original.nodes, compact.nodes);
        assert_eq!(
            original.diagnostics[0].node_id,
            compact.diagnostics[0].node_id
        );
    }
    for config in [
        &[0x18, 8, 0][..],
        &[0x19, 8, 8],
        &[0x21, 8, 0],
        &[0x19, 0, 0x46, 0x10],
    ] {
        let other = UsacConfig::decode_exact(config).unwrap();
        assert!(full.synthesis_history(&other).is_none());
        let cold = FrameContext::new(&other);
        let empty = cold.with_synthesis_history(&saved);
        assert!(empty.core(0).history(history::Side::First).mode().is_none());
    }
    for bytes in [TCX, NEXT] {
        assert!(checked(MONO, bytes).0.synthesis_history(&cfg).is_none());
    }
}

#[test]
fn incompatible_slots_frame_lengths_and_unresolved_tcx_do_not_seed_fd() {
    let (lpd, _) = checked(MONO, &[0x46, 0x50, 0x00, 0x66]);
    let (lfe, _) = checked(&[0x19, 0x00, 0x46, 0x10], &[0x80, 0, 1]);
    let (small, _) = checked(&[0x18, 0x08, 0], FIRST);
    let (pair, _) = checked(PAIR, MIXED);
    for previous in [&lpd, &lfe, &small, &pair] {
        let (frame, tree) = after(MONO, previous, NEXT);
        assert_eq!(spectrum(&frame), &Spectrum::NeedsPreviousWindow);
        assert!(tree.find_by_path("previous_window_missing").is_some());
    }
    let (reset, _) = after(MONO, &lpd, &[0x0c, 0x80, 0x18, 0x24, 0xf1, 0xb6]);
    assert!(window(&reset).coefficients().take(4).eq([-13, 5, 0, 2]));
}

#[test]
fn a_long_window_can_seed_eight_short_windows_and_the_last_can_seed_a_long_one() {
    let (long, _) = checked(MONO, FIRST);
    let (short, tree) = after(
        MONO,
        &long,
        &[
            0x0c, 0x90, 0x7f, 0x86, 0x67, 0x20, 0x79, 0x0a, 0x4a, 0x84, 0xad, 0xce, 0xce, 0x78,
            0x31, 0x9a, 0xa0,
        ],
    );
    let Spectrum::Decoded(windows) = spectrum(&short) else {
        panic!()
    };
    assert_eq!(windows.len(), 8);
    for (i, w) in windows.iter().enumerate() {
        assert_eq!(w.lines(), 128);
        assert_eq!(w.pairs()[0].coefficients(), [i as i32 + 1, i as i32 - 8]);
    }
    span(&tree, "arith_data[7].coefficient[2].s", 130, 131);
    // Mapping the final short window to the long one must give the
    // same model even if an ACELP superframe separates the transforms.
    let (carried, _) = after(MONO, &short, &lpd::acelp_after_fd(true));
    for previous in [&short, &carried] {
        let (next, _) = after(MONO, previous, &[0x0c, 0x80, 0x17, 0x6b, 0xe0]);
        assert!(window(&next).coefficients().take(4).eq([0, 1, -3, 0]));
    }
}

const ROLL_MONO: &[u8] = &[0x19, 0x08, 0xe6, 0x00, 0x00];
const ROLL_FIRST: &[u8] = &[0x86, 0x40, 0x08, 0x24, 0xf1, 0xb6];
const ROLL_NEXT: &[u8] = &[0x06, 0x40, 0x0b, 0xe8, 0xb8];

#[test]
fn pre_roll_starts_cold_without_replacing_a_continuous_history() {
    let (frame, _) = checked(
        ROLL_MONO,
        &[
            0x41, 0x20, 0x20, 0x00, 0xd0, 0xc8, 0x01, 0x04, 0x9e, 0x36, 0xc3, 0x20, 0x05, 0xf4,
            0x5c,
        ],
    );
    assert!(!frame.usac_independency_flag);
    assert_eq!(
        frame.synthesis_entry(&UsacConfig::decode_exact(ROLL_MONO).unwrap()),
        Ok(SynthesisEntry::Initial)
    );
    assert!(window(&frame).coefficients().take(4).eq([0, 1, -3, 0]));

    let (first, _) = checked(ROLL_MONO, ROLL_FIRST);
    // A dependent child, an identical declaration without children,
    // and a final TCX child missing history. None may seed a cold entry.
    for bytes in [
        &[
            0x41, 0x00, 0x20, 0x00, 0xa0, 0xc8, 0x01, 0x7d, 0x17, 0x03, 0x20, 0x05, 0xf4, 0x5c,
        ][..],
        &[
            0x40, 0xca, 0x32, 0x11, 0xcc, 0x00, 0x00, 0x03, 0x20, 0x05, 0xf4, 0x5c,
        ],
        &[
            0x40, 0xe0, 0x20, 0x00, 0x84, 0x65, 0x00, 0x06, 0x63, 0x20, 0x05, 0xf4, 0x5c,
        ],
    ] {
        let (cold, _) = checked(ROLL_MONO, bytes);
        assert_eq!(spectrum(&cold), &Spectrum::NeedsPreviousWindow);
        let (warm, _) = after(ROLL_MONO, &first, bytes);
        assert_eq!(pre_roll(&cold), pre_roll(&warm));
        assert!(window(&warm).coefficients().take(4).eq([0, 1, -3, 0]));
        let config = UsacConfig::decode_exact(ROLL_MONO).unwrap();
        let ctx = FrameContext::new(&config).with_previous(&first);
        let mut trailing = bytes.to_vec();
        trailing.push(0);
        assert!(matches!(
            UsacFrame::decode_with_exact(trailing.as_slice(), ctx),
            Err(AACCodecError::Wire(WireCodecError::TrailingBytes(1)))
        ));
    }
}

#[test]
fn repeated_config_without_children_preserves_a_partial_fd_predecessor() {
    let (previous, _) = checked(ROLL_MONO, ROLL_NEXT);
    assert_eq!(spectrum(&previous), &Spectrum::NeedsPreviousWindow);
    // A partial FD predecessor still rules out a transition from ACELP.
    // Repeating the same config and requesting a fade cannot change that.
    for bytes in [
        &[0xc0, 0x21, 0x03, 0x20, 0x03, 0x14, 0, 0][..],
        &[
            0xc0, 0xca, 0x32, 0x11, 0xcc, 0, 1, 0x03, 0x20, 0x03, 0x14, 0, 0,
        ],
    ] {
        let (_, cold) = checked(ROLL_MONO, bytes);
        let bit = cold.find_by_path("fac_data_present").unwrap().span;
        let rejected = rejected_after(ROLL_MONO, &previous, bytes);
        let field = rejected.find_by_path("fac_data_present").unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span, bit);
    }
}

#[test]
fn opaque_pre_roll_fragments_break_continuity_in_both_directions() {
    let fragmented = &[0x19, 0x08, 0xe6, 0x08, 0];
    let (first, _) = checked(fragmented, ROLL_FIRST);
    let (fragment, tree) = after(
        fragmented,
        &first,
        &[0x40, 0x2d, 0xb0, 0xc8, 0x01, 0x7d, 0x17, 0x00],
    );
    assert_eq!(spectrum(&fragment), &Spectrum::NeedsPreviousWindow);
    span(&tree, "usac_ext_element_segment_data", 13, 21);
    let (fragment, _) = checked(
        fragmented,
        &[0xc0, 0x35, 0xb0, 0xc8, 0x01, 0x04, 0x9e, 0x36, 0xc0],
    );
    assert!(matches!(spectrum(&fragment), Spectrum::Decoded(_)));
    let (next, _) = after(fragmented, &fragment, ROLL_NEXT);
    assert_eq!(spectrum(&next), &Spectrum::NeedsPreviousWindow);
    let (empty, _) = after(fragmented, &first, &[0x63, 0x20, 0x05, 0xf4, 0x5c]);
    assert!(window(&empty).coefficients().take(4).eq([0, 1, -3, 0]));
}

#[test]
fn acelp_preserves_a_supplied_model_but_does_not_create_one_on_random_access() {
    let (first, _) = checked(MONO, FIRST);
    let mut data = lpd::acelp_after_fd(false);
    let (carried, _) = after(MONO, &first, &data);
    let (next, _) = after(MONO, &carried, NEXT);
    assert!(window(&next).coefficients().take(4).eq([0, 1, -3, 0]));
    data[0] |= 0x80;
    let (carried, _) = after(MONO, &first, &data);
    let (next, _) = after(MONO, &carried, NEXT);
    assert!(window(&next).coefficients().take(4).eq([0, 1, -3, 0]));
    let (start, _) = checked(MONO, &data);
    let (cold, _) = after(MONO, &start, NEXT);
    assert_eq!(spectrum(&cold), &Spectrum::NeedsPreviousWindow);
    // A TCX model can also cross a superframe boundary without a reset.
    let (tcx, _) = checked(MONO, TCX);
    let (next, tree) = after(MONO, &tcx, &[0x46, 0x50, 0x00, 0x02, 0x01, 0xfb, 0x00]);
    assert!(lpd::lpd(&next).is_complete());
    assert_eq!(next.tail().start, 49);
    span(&tree, "tcx_coding[0].arith_reset_flag", 23, 24);
}

#[test]
fn the_window_sequence_constrains_fac_even_before_the_spectrum_is_decodable() {
    let cfg = UsacConfig::decode_exact(MONO).unwrap();
    for (bytes, short) in [
        (FIRST, false),
        (NEXT, false),
        (&[0x0c, 0x90, 0x7f, 0x86, 0x67], true),
    ] {
        let (fd, _) = checked(MONO, bytes);
        let (lp, tree) = after(MONO, &fd, &lpd::acelp_after_fd(short));
        let LpdTail::Complete {
            transition: Some(t),
            ..
        } = &lpd::lpd(&lp).tail
        else {
            panic!()
        };
        assert_eq!(t.short_fac_flag, short);
        assert_eq!(t.fac_data.fac_gain, 69);
        assert_eq!(
            t.fac_data.code_book_indices.len(),
            if short { 8 } else { 16 }
        );
        let pos = tree.find_by_path("short_fac_flag").unwrap().span.start;
        let ctx = FrameContext::new(&cfg).with_previous(&fd);
        let (_, tree) = rejected_with(ctx, &lpd::acelp_after_fd(!short));
        let field = tree.find_by_path("short_fac_flag").unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.start, pos);
        assert_eq!(field.id, tree.diagnostics[0].node_id);
        assert!(tree.find_by_path("fac_gain").is_none());
    }
}

#[test]
fn independent_acelp_carries_the_last_pre_roll_window_through_another_acelp_frame() {
    // Embedded ROLL_MONO and ROLL_FIRST. The two ACELP frames have
    // zero subframe indices. The following FD coefficients were also
    // checked against libxaac in continuous decoding order.
    let mut ipf = [0; 98];
    ipf[..17].copy_from_slice(&[
        0xc1, 0xca, 0x32, 0x11, 0xcc, 0, 0, 0x20, 0, 0xd0, 0xc8, 1, 4, 0x9e, 0x36, 0xd0, 0x0a,
    ]);
    ipf[89..96].copy_from_slice(&[1, 0xfb, 0x7f, 0x6f, 0xed, 0x84, 0x50]);
    let (outer, _) = checked(ROLL_MONO, &ipf);
    assert!(outer.usac_independency_flag);
    let child = &pre_roll(&outer).access_units[0];
    assert_eq!(child.bits, 75..123);
    assert!(window(child).coefficients().take(4).eq([-13, 5, 0, 2]));
    // Part 7 §4.3.5.2.1 permits signalled leading FAC here. The
    // ACELP/TCX change rule for subsequent divisions does not apply.
    let mut acelp = [0; 80];
    acelp[..2].copy_from_slice(&[0x20, 0x1c]);
    acelp[76..].copy_from_slice(&[3, 0xf6, 0xfe, 0xd8]);
    let (middle, tree) = after(ROLL_MONO, &outer, &acelp);
    assert_eq!(
        lpd::lpd(&middle).blocks[0].fac_data.as_ref().unwrap().len(),
        16
    );
    span(&tree, "fac_data_present", 13, 14);
    let (next, _) = after(ROLL_MONO, &middle, ROLL_NEXT);
    assert!(window(&next).coefficients().take(4).eq([0, 1, -3, 0]));
}

#[test]
fn wrong_input_slot_cannot_be_reported_as_a_pre_roll_tool() {
    let wrong = UsacConfig::decode_exact(MONO).unwrap();
    for (config, bytes, tool) in [
        (
            ROLL_MONO,
            &[0xc0, 0xca, 0x30, 0x11, 0xcc, 0, 0, 0, 0, 0][..],
            UnsupportedTool::ConfigurationChange,
        ),
        (
            &[0x19, 8, 0xe6, 8, 0],
            &[0xc0, 0x35, 0xb0, 0xc8, 1, 4, 0x9e, 0x36, 0xc0],
            UnsupportedTool::FragmentedPreRoll,
        ),
    ] {
        let (frame, _) = checked(config, bytes);
        let input = UsacConfig::decode_exact(config).unwrap();
        assert_eq!(
            frame.synthesis_priming(FrameContext::new(&wrong)),
            Err(SynthesisLimit::Layout)
        );
        assert!(
            matches!(frame.synthesis_priming(FrameContext::new(&input)),Err(SynthesisLimit::Unsupported {tool: actual, ..}) if actual == tool)
        );
        assert_ne!(frame.synthesis_entry(&input), Ok(SynthesisEntry::PreRoll));
    }
}

#[test]
fn embedded_pre_roll_layout_does_not_replace_the_input_binding() {
    // Same leading pre-roll slot. The payload requests a crossfade and
    // contains the 48 kHz configuration and an independent FD child.
    let bytes = &[
        0xc1, 0xca, 0x32, 0x11, 0xcc, 0, 1, 0x20, 0, 0xd0, 0xc8, 1, 4, 0x9e, 0x36, 0xc0, 0, 0,
    ];
    let old = &[0x21, 0x08, 0xe6, 0, 0][..]; // 44.1 kHz
    let input = UsacConfig::decode_exact(old).unwrap();
    let repeated = UsacConfig::decode_exact(ROLL_MONO).unwrap();
    let (switched, _) = checked(old, bytes);
    let (unchanged, _) = checked(ROLL_MONO, bytes);
    assert!(matches!(
        switched.synthesis_priming(FrameContext::new(&input)),
        Err(SynthesisLimit::Unsupported {
            tool: UnsupportedTool::ConfigurationChange,
            ..
        })
    ));
    let cold = FrameContext::new(&repeated);
    let priming = unchanged.synthesis_priming(cold).unwrap();
    assert_eq!(priming.access_units.len(), 1);
    assert_eq!(priming.fade_in_bit, Some(55));
    let (previous, _) = checked(ROLL_MONO, ROLL_FIRST);
    let continuous = cold.with_previous(&previous);
    assert_eq!(
        unchanged.synthesis_priming(continuous),
        Ok(SynthesisPriming::default())
    );
    assert_eq!(
        unchanged.synthesis_entry(&repeated),
        Ok(SynthesisEntry::PreRoll)
    );
    assert_ne!(
        switched.synthesis_entry(&input),
        Ok(SynthesisEntry::PreRoll)
    );
    for (frame, wrong) in [
        (&switched, &repeated),
        (&unchanged, &input),
        (
            &unchanged,
            &UsacConfig::decode_exact(&[0x19, 8, 0xe6, 8, 0][..]).unwrap(),
        ),
        (
            &unchanged,
            &UsacConfig::decode_exact(&[0x1b, 8, 0xe6, 0, 0x55, 0x90][..]).unwrap(),
        ),
    ] {
        assert_ne!(frame.synthesis_entry(wrong), Ok(SynthesisEntry::PreRoll));
        assert_eq!(
            frame.synthesis_priming(FrameContext::new(wrong)),
            Err(SynthesisLimit::Layout)
        );
    }
}

#[test]
fn independent_outer_fd_does_not_supply_the_first_childs_history() {
    let config = UsacConfig::decode_exact(ROLL_MONO).unwrap();
    // Both outer spectra are empty and complete. The first child has
    // no model, the second explicitly resets entropy without overlap.
    for (bytes, complete) in [
        (
            &[
                0xc1, 0x00, 0x20, 0x00, 0xa0, 0xc8, 0x01, 0x7d, 0x17, 0x00, 0x00, 0x00,
            ][..],
            false,
        ),
        (
            &[
                0xc1, 0x40, 0x20, 0x00, 0xe0, 0xc8, 0x01, 0x82, 0x4f, 0x1b, 0x60, 0x00, 0x00, 0x00,
            ],
            true,
        ),
    ] {
        let (frame, _) = checked(ROLL_MONO, bytes);
        assert!(frame.usac_independency_flag);
        assert_eq!(frame.end, FrameEnd::Aligned);
        let child = &pre_roll(&frame).access_units[0];
        assert!(!child.usac_independency_flag);
        assert_eq!(child.end == FrameEnd::Aligned, complete);
        assert_eq!(
            frame.synthesis_entry(&config),
            Ok(SynthesisEntry::Dependent)
        );
    }
}

#[test]
fn only_contributing_pre_roll_children_restrict_synthesis() {
    let config = UsacConfig::decode_exact(ROLL_MONO).unwrap();
    let (first, _) = checked(ROLL_MONO, ROLL_FIRST);
    let saved = first.synthesis_history(&config).unwrap();
    let cold = FrameContext::new(&config);
    let warm = cold.with_synthesis_history(&saved);
    let lpd = &[
        0x40, 0xe0, 0x20, 0, 0x84, 0x65, 0, 6, 0x63, 0x20, 5, 0xf4, 0x5c,
    ];
    let (frame, _) = checked(ROLL_MONO, lpd);
    assert_eq!(
        frame.synthesis_priming(cold),
        Err(SynthesisLimit::Unsupported {
            bit: 37,
            tool: UnsupportedTool::LpdRate
        })
    );
    let (frame, _) = after(ROLL_MONO, &first, lpd);
    assert_eq!(
        frame.synthesis_priming(warm),
        Ok(SynthesisPriming::default())
    );
    let (frame, _) = checked(
        ROLL_MONO,
        &[
            0xc1, 0x20, 0x20, 0, 0xd0, 0xc8, 1, 4, 0x9e, 0x36, 0xc0, 0, 0,
        ],
    );
    assert_eq!(frame.synthesis_entry(&config), Ok(SynthesisEntry::PreRoll));
    assert_eq!(first.synthesis_entry(&config), Ok(SynthesisEntry::Initial));
    assert_eq!(
        frame.synthesis_priming(cold),
        Ok(SynthesisPriming {
            access_units: &pre_roll(&frame).access_units,
            fade_in_bit: None
        })
    );
    assert_eq!(
        frame.synthesis_priming(warm),
        Ok(SynthesisPriming::default())
    );
    let other = UsacConfig::decode_exact(MONO).unwrap();
    assert_eq!(
        frame.synthesis_priming(FrameContext::new(&other)),
        Err(SynthesisLimit::Layout)
    );
}
