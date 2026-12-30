mod payload;

use super::*;

const PVC: &[u8] = &[0x1b, 0x08, 0x05, 0x59, 0x00];
const FIRST: &[u8] = &[0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6, 0x10, 0x00, 0x00, 0x00];

// Supply the all-zero start values, shortest Huffman codes and absent
// harmonic flags following the specified controls. The AU length is exact.
fn zero_levels<const N: usize>(prefix: &[u8]) -> [u8; N] {
    let mut data = [0; N];
    data[..prefix.len()].copy_from_slice(prefix);
    data
}

fn controls(frame: &UsacFrame) -> &SbrPrefix {
    let FrameElement::Channel { sbr: Some(sbr), .. } = frame.elements.last().unwrap() else {
        panic!("missing SBR controls")
    };
    sbr
}

#[test]
fn inverse_filtering_follows_the_noise_bands_even_in_pvc_mode() {
    use InverseFilterMode::{Low, Mid, Off};
    let (frame, tree) = checked(PVC, FIRST);
    let spectrum = controls(&frame).spectrum().unwrap();
    assert_eq!(spectrum.inverse_filtering.len(), 1);
    assert_eq!(spectrum.inverse_filtering[0].bs_invf_mode, [Mid, Off, Low]);
    assert_eq!(spectrum.frequencies.noise_borders().len(), 4);
    span(&tree, "sbr_invf[0].band[0].bs_invf_mode", 46, 48);
    span(&tree, "sbr_invf[0].band[2].bs_invf_mode", 50, 52);
    let (_, truncated) = rejected(PVC, &FIRST[..6]);
    let mode = truncated
        .find_by_path("sbr_invf[0].band[1].bs_invf_mode")
        .unwrap();
    assert_eq!(mode.status, NodeStatus::Truncated);
    assert_eq!(mode.span.start, BitPos::from_byte(6));
    assert_eq!(truncated.diagnostics[0].node_id, mode.id);
}

#[test]
fn in_band_tables_use_the_signalled_ratio_and_output_frequency() {
    // Independent zero-band core, libxaac frequency parameters, FIXFIX,
    // distinct modes. The 8:3 analysis bank has 24 bands but k_x is 31.
    let (frame, tree) = checked(
        &[0x1a, 0x08, 0x00, 0x59, 0x00],
        &[0x80, 0x00, 0x04, 0x0f, 0xc9, 0xe0, 0x18, 0x00, 0x00, 0x00],
    );
    let spectrum = controls(&frame).spectrum().unwrap();
    let f = &spectrum.frequencies;
    assert_eq!(
        f.master(),
        &[31, 32, 34, 36, 38, 40, 42, 44, 47, 50, 53, 56, 59]
    );
    assert_eq!(f.grid(true), f.master());
    assert_eq!(f.grid(false), &[31, 34, 38, 42, 47, 53, 59]);
    assert_eq!(f.noise_borders(), &[31, 38, 47, 59]);
    span(&tree, "sbr_invf[0].band[2].bs_invf_mode", 52, 54);
    let (frame, tree) = checked(
        &[0x1c, 0x08, 0x00, 0x59, 0x00],
        &[0x80, 0x00, 0x04, 0x0a, 0xbb, 0xa0, 0xd0, 0x00, 0x00, 0x00],
    );
    let spectrum = controls(&frame).spectrum().unwrap();
    let f = &spectrum.frequencies;
    assert_eq!(
        f.master(),
        &[14, 15, 16, 18, 20, 22, 24, 26, 28, 31, 34, 38, 42, 47, 52]
    );
    assert_eq!(f.grid(false), &[14, 16, 20, 24, 28, 34, 42, 52]);
    assert_eq!(f.noise_borders(), &[14, 24, 52]);
    assert_eq!(
        spectrum.inverse_filtering[0].bs_invf_mode,
        [InverseFilterMode::High, InverseFilterMode::Low]
    );
    span(&tree, "sbr_invf[0].band[1].bs_invf_mode", 50, 52);
}

#[test]
fn table_errors_belong_to_the_active_header_or_its_update() {
    let invalid = |t: SyntaxTree, path: &str| {
        let node = t.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid, "{path}");
        assert_eq!(t.diagnostics[0].node_id, node.id);
        assert!(t.find_by_path("sbr_grid[0]").is_none());
    };
    // Quad rate cannot start at subband 24, even with zero crossover.
    let (_, tree) = rejected(&[0x1c, 8, 0, 0x59, 0], &[0x80, 0, 0x04, 0x0f, 0xe0]);
    invalid(tree, "sbr_header.bs_start_freq");
    // The four-bit crossover exceeds this master table, regardless of
    // whether the frequency header was read here or supplied by the ASC.
    let (_, tree) = rejected(ENVELOPE, &[0x80, 0, 0x07, 0xcf, 0xc0]);
    invalid(tree, "sbr_info");
    let (_, tree) = rejected(&[0x1b, 8, 0, 0xfc, 0], &[0x80, 0, 0x07, 0xd0]);
    invalid(tree, "sbr_info");
    let (_, tree) = rejected(ENVELOPE, &[0x80, 0x00, 0x04, 0x00, 0xd0, 0x00, 0x7c]);
    invalid(tree, "sbr_header.bs_stop_freq");
    let (_, tree) = rejected(&[0x1b, 0x08, 0x05, 0x0d, 0x00], FIRST);
    invalid(tree, "sbr_use_dflt_header");
    let (first, _) = checked(PVC, FULL);
    let tree = rejected_after(PVC, &first, &[0x00, 0x00, 0x02, 0x79, 0x80, 0x00]);
    invalid(tree, "sbr_info.bs_xover_band");
}

#[test]
fn independent_pvc_uses_the_configured_header_and_explicit_pitch() {
    let (u, t) = checked(PVC, FIRST);
    let s = controls(&u);
    assert_eq!(s.bits, 21..74);
    let h = s.effective_header().unwrap();
    assert_eq!((h.bs_start_freq, h.bs_stop_freq), (5, 9));
    assert!(h.extra1.is_none() && h.extra2.is_none());
    assert!(t.find_by_path("sbr_header").is_none());
    assert!(matches!(
        s.update,
        SbrUpdate::Both {
            info: SbrInfo {
                bs_amp_res: true,
                bs_xover_band: 3,
                bs_sbr_preprocessing: true,
                bs_pvc_mode: Some(PvcMode::Mode2)
            },
            header: HeaderSource::Configured
        }
    ));
    assert_eq!(
        s.channels,
        SbrChannels::Single(Patching::Harmonic(HarmonicPatching {
            sbr_oversampling_flag: true,
            sbr_pitch_in_bins: Some(26)
        }))
    );
    assert_eq!(u.end, FrameEnd::Aligned);
    assert_eq!(u.elements[0].bits(), 1..74);
    assert_eq!(u.tail(), 74..80);
    assert!(t.find_by_path("sbr_info_present").is_none());
    span(&t, "sbr_info.bs_xover_band", 22, 26);
    span(&t, "sbr_info.bs_pvc_mode", 27, 29);
    span(&t, "sbr_use_dflt_header", 29, 30);
    span(&t, "patching[0].sbr_pitch_in_bins", 33, 40);
    span(&t, "pvc_envelope[0].divMode", 52, 55);
}

const STEREO: &[u8] = &[0x1b, 0x10, 0x24, 0x59, 0x00];
const REUSE: &[u8] = &[0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00];
const CHANGE: &[u8] = &[0x00, 0x00, 0x02, 0x11, 0x80, 0x00, 0x00, 0x00, 0x00];
const FULL: &[u8] = &[
    0x00, 0x00, 0x03, 0x90, 0x53, 0xf9, 0x6c, 0x00, 0x00, 0x00, 0x00,
];

#[test]
fn dependent_updates_preserve_only_known_fields() {
    let (cold, tree) = checked(PVC, REUSE);
    assert_eq!(controls(&cold).update, SbrUpdate::Reuse(None));
    span(&tree, "sbr_info_present", 22, 23);
    assert!(tree.find_by_path("sbr_header_present").is_none());
    assert!(tree.find_by_path("sbr_info").is_none());
    let (partial, tree) = after(PVC, &cold, CHANGE);
    span(&tree, "sbr_header_present", 23, 24);
    span(&tree, "sbr_info.bs_amp_res", 24, 25);
    span(&tree, "sbr_info.bs_pvc_mode", 30, 32);
    assert!(tree.find_by_path("sbr_use_dflt_header").is_none());
    let Some(params) = controls(&partial).update.parameters() else {
        panic!()
    };
    assert_eq!(params.info.bs_pvc_mode, Some(PvcMode::Mode1));
    assert_eq!(params.header, None);
    assert_eq!(controls(&partial).effective_header(), None);
    assert_eq!(partial.end, FrameEnd::NeedsPreviousSbrHeader);
    assert!(tree.find_by_path("previous_sbr_header_missing").is_some());
    assert!(tree.find_by_path("sbr_invf[0]").is_none());

    let (first, _) = checked(PVC, FIRST);
    let (amp, _) = after(
        PVC,
        &first,
        &[0x00, 0x00, 0x02, 0x19, 0x80, 0x00, 0x00, 0x00, 0x00],
    );
    assert!(std::sync::Arc::ptr_eq(
        &controls(&first).spectrum().unwrap().frequencies,
        &controls(&amp).spectrum().unwrap().frequencies
    ));
    let (edited, _) = after(PVC, &first, CHANGE);
    let params = controls(&edited).update.parameters().unwrap();
    assert_eq!(params.info.bs_pvc_mode, Some(PvcMode::Mode1));
    assert_eq!(params.header, Some(HeaderSource::Configured));
    let (next, _) = after(PVC, &edited, REUSE);
    assert_eq!(controls(&next).update, SbrUpdate::Reuse(Some(params)));
    let revised = &controls(&edited).spectrum().unwrap().frequencies;
    assert_ne!(
        controls(&first).spectrum().unwrap().frequencies.grid(true),
        revised.grid(true)
    );
    assert!(std::sync::Arc::ptr_eq(
        revised,
        &controls(&next).spectrum().unwrap().frequencies
    ));
}

#[test]
fn explicit_replacement_carries_both_groups_until_another_header() {
    let (first, t) = checked(PVC, FULL);
    let s = controls(&first);
    let SbrUpdate::Both {
        info,
        header: HeaderSource::InBand(h),
    } = s.update
    else {
        panic!()
    };
    assert_eq!(info.bs_pvc_mode, Some(PvcMode::Off));
    assert_eq!((h.bs_start_freq, h.bs_stop_freq), (10, 7));
    assert_eq!(s.effective_header(), Some(h));
    let noise = h.extra1.unwrap();
    assert_eq!(
        (
            noise.bs_freq_scale,
            noise.bs_alter_scale,
            noise.bs_noise_bands
        ),
        (3, false, 1)
    );
    let limiter = h.extra2.unwrap();
    assert_eq!((limiter.bs_limiter_bands, limiter.bs_limiter_gains), (1, 2));
    assert!(limiter.bs_interpol_freq && limiter.bs_smoothing_mode);
    span(&t, "sbr_header.bs_start_freq", 33, 37);
    span(&t, "sbr_header.bs_header_extra_1", 41, 42);
    span(&t, "sbr_header.bs_header_extra_2", 42, 43);
    span(&t, "extra1.bs_freq_scale", 43, 45);
    span(&t, "extra2.bs_smoothing_mode", 53, 54);
    span(&t, "patching[0].sbr_pitch_in_bins_flag", 56, 57);
    assert_eq!(
        s.channels,
        SbrChannels::Single(Patching::Harmonic(HarmonicPatching {
            sbr_oversampling_flag: false,
            sbr_pitch_in_bins: None
        }))
    );
    // This header has only one noise band, so the same control update
    // occupies one byte less.
    let (changed, _) = after(PVC, &first, &CHANGE[..8]);
    assert_eq!(
        controls(&changed).update.parameters().unwrap().header,
        Some(HeaderSource::InBand(h))
    );
    let (replaced, _) = after(PVC, &changed, FIRST);
    assert_eq!(
        controls(&replaced).update.parameters().unwrap().header,
        Some(HeaderSource::Configured)
    );
}

#[test]
fn coupling_selects_one_patching_record_instead_of_two() {
    let (separate, t) = checked(STEREO, &zero_levels::<19>(&[0x80, 0, 0, 0, 0, 1, 0x48]));
    assert_eq!(
        controls(&separate).channels,
        SbrChannels::Separate([
            Patching::Conventional,
            Patching::Harmonic(HarmonicPatching {
                sbr_oversampling_flag: false,
                sbr_pitch_in_bins: Some(0)
            })
        ])
    );
    assert!(t.find_by_path("bs_pvc_mode").is_none());
    span(&t, "bs_coupling", 48, 49);
    span(&t, "patching[0].sbr_patching_mode", 49, 50);
    span(&t, "patching[1].sbr_pitch_in_bins", 53, 60);
    assert_eq!(
        controls(&separate)
            .spectrum()
            .unwrap()
            .inverse_filtering
            .len(),
        2
    );
    span(&t, "sbr_invf[0].band[0].bs_invf_mode", 70, 72);
    span(&t, "sbr_invf[1].band[0].bs_invf_mode", 78, 80);
    let (coupled, t) = checked(STEREO, &zero_levels::<15>(&[0x80, 0, 0, 0, 0, 1, 0xa0]));
    assert_eq!(
        controls(&coupled).channels,
        SbrChannels::Coupled(Patching::Harmonic(HarmonicPatching {
            sbr_oversampling_flag: true,
            sbr_pitch_in_bins: None
        }))
    );
    assert!(t.find_by_path("patching[1]").is_none());
    span(&t, "sbr_invf[0].band[3].bs_invf_mode", 63, 65);
    assert!(t.find_by_path("sbr_invf[1]").is_none());
    assert_eq!(
        controls(&coupled)
            .spectrum()
            .unwrap()
            .inverse_filtering
            .len(),
        1
    );
    span(
        &t,
        "sbr_envelope[0].envelope[0].band[0].bs_env_start_value_level",
        65,
        72,
    );
}

#[test]
fn residual_pairs_use_their_sbr_layout_even_with_two_core_channels() {
    // Both cores are FD. Stereo config 2 carries one SBR channel,
    // stereo config 3 carries two. Bit 48 changes meaning with the layout.
    let mono = &[0x1b, 0x10, 0x24, 0x59, 0x22, 0x00, 0x04];
    let stereo = &[0x1b, 0x10, 0x24, 0x59, 0x32, 0x00, 0x04];
    let (one, t) = checked(mono, &zero_levels::<13>(&[0x80, 0, 0, 0, 0, 0x01, 0xa0]));
    assert_eq!(one.end, FrameEnd::Aligned);
    span(&t, "cld.set_mode[0].bs_data_mode", 95, 97);
    span(&t, "icc.set_mode[0].bs_data_mode", 97, 99);
    assert_eq!(one.elements[0].bits(), 1..99);

    assert_eq!(
        controls(&one).channels,
        SbrChannels::Single(Patching::Conventional)
    );
    span(&t, "patching[0].sbr_patching_mode", 48, 49);
    assert!(t.find_by_path("bs_coupling").is_none());
    let (two, t) = checked(stereo, &zero_levels::<16>(&[0x80, 0, 0, 0, 0, 0x01, 0xa0]));
    assert_eq!(two.end, FrameEnd::Aligned);
    span(&t, "cld.set_mode[0].bs_data_mode", 117, 119);
    span(&t, "icc.set_mode[0].bs_data_mode", 119, 121);
    assert_eq!(two.elements[0].bits(), 1..121);
    assert!(matches!(controls(&two).channels, SbrChannels::Coupled(_)));
    span(&t, "bs_coupling", 48, 49);
    span(&t, "patching[0].sbr_patching_mode", 49, 50);
}

#[test]
fn pre_roll_replaces_the_active_slot_binding_and_shares_its_tables() {
    // 44.1 -> 48 kHz. The first child has an independent header.
    // The second child and the outer SCE reuse it.
    let old = &[0x23, 0x08, 0xe6, 0x00, 0x55, 0x90];
    let new = &[0x1b, 0x08, 0xe6, 0x00, 0x55, 0x90];
    let reuse = &[0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, 0x00];
    let (outer, tree) = checked(
        old,
        &[
            0x43, 0xac, 0x36, 0x11, 0xcc, 0x00, 0xab, 0x20, 0x40, 0x01, 0x50, 0x00, 0x00, 0x4f,
            0x59, 0xaa, 0x61, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x10, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00,
        ],
    );
    let [first, second] = pre_roll(&outer).access_units.as_slice() else {
        panic!()
    };
    span(
        &tree,
        "frame[0].access_unit.element[1].usac_sbr_data.sbr_invf[0].band[0].bs_invf_mode",
        130,
        132,
    );
    let (continued, _) = after(new, &outer, reuse);
    let tables = &controls(first).spectrum().unwrap().frequencies;
    for frame in [second, &outer, &continued] {
        assert!(std::sync::Arc::ptr_eq(
            tables,
            &controls(frame).spectrum().unwrap().frequencies
        ));
    }
    let (stale, _) = after(old, &outer, reuse);
    assert_eq!(stale.end, FrameEnd::NeedsPreviousSbrInfo);
    // An explicit replacement with no children cannot inherit an old header.
    let (before, _) = checked(
        old,
        &[0x80, 0x00, 0x02, 0x7a, 0xcd, 0x53, 0x08, 0x00, 0x00, 0x00],
    );
    let (cold, _) = after(
        old,
        &before,
        &[
            0x40, 0xec, 0x36, 0x11, 0xcc, 0x00, 0xab, 0x20, 0x00, 0x00, 0x00, 0x40, 0x00, 0x00,
        ],
    );
    assert_eq!(cold.end, FrameEnd::NeedsPreviousSbrInfo);
}

#[test]
fn a_partial_frame_cannot_hide_a_changed_slot_or_core_tool() {
    // An info-only update cannot reach the fill slot without a header.
    let with_fill = &[0x1b, 0x08, 0x85, 0x59, 0x30, 0x00];
    let (short, _) = checked(PVC, CHANGE);
    let (long, _) = checked(with_fill, CHANGE);
    assert_eq!(short.end, FrameEnd::NeedsPreviousSbrHeader);
    let (same, _) = after(with_fill, &long, REUSE);
    assert_eq!(same.end, FrameEnd::NeedsPreviousSbrHeader);

    assert_eq!(short.elements.len(), long.elements.len());
    for (config, previous) in [(with_fill.as_slice(), &short), (PVC, &long)] {
        let (next, tree) = after(config, previous, REUSE);
        assert_eq!(next.end, FrameEnd::NeedsPreviousSbrInfo);
        assert!(tree.find_by_path("sbr_invf[0]").is_none());
    }
    // Only the core noise filling flag changed. It adds eight zero bits.
    let (new_tool, _) = after(&[0x1b, 0x08, 0x0d, 0x59, 0], &short, &[0, 0, 0, 1, 0, 0]);
    assert_eq!(new_tool.end, FrameEnd::NeedsPreviousSbrInfo);
}

#[test]
fn sbr_history_does_not_cross_incompatible_tool_configuration() {
    let (first, _) = checked(PVC, FIRST);
    let (new_rate, _) = after(&[0x23, 0x08, 0x05, 0x59, 0], &first, REUSE);
    assert_eq!(new_rate.end, FrameEnd::NeedsPreviousSbrInfo);
    assert!(controls(&new_rate).spectrum().is_none());
    let no_pvc = &[0x1b, 0x08, 0x04, 0x59, 0x00];
    let (changed, _) = after(no_pvc, &first, REUSE);
    assert_eq!(controls(&changed).update, SbrUpdate::Reuse(None));
}

#[test]
fn the_decisive_sbr_field_reports_reserved_pvc_or_truncation() {
    let (err, t) = rejected(PVC, &[0x80, 0x00, 0x00, 0x1a, 0x88]);
    assert!(matches!(
        err,
        AACCodecError::InvalidSyntax("reserved USAC PVC mode")
    ));
    let mode = t.find_by_path("sbr_info.bs_pvc_mode").unwrap();
    assert_eq!(mode.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, mode.id);
    assert!(t.find_by_path("sbr_use_dflt_header").is_none());
    for (bytes, field) in [
        (&FIRST[..3], "sbr_info.bs_xover_band"),
        (&FIRST[..4], "patching[0].sbr_pitch_in_bins_flag"),
        (&FIRST[..5], "sbr_grid[0].bs_noise_position"),
        (&FULL[..4], "sbr_use_dflt_header"),
        (&FULL[..5], "sbr_header.bs_stop_freq"),
        (&FULL[..6], "extra2.bs_limiter_bands"),
        (&FULL[..7], "patching[0].sbr_pitch_in_bins_flag"),
    ] {
        let (_, t) = rejected(PVC, bytes);
        let node = t
            .find_by_path(field)
            .unwrap_or_else(|| panic!("missing {field}"));
        assert_eq!(node.status, NodeStatus::Truncated);
        assert_eq!(node.span.end, BitPos::from_byte(bytes.len()));
        assert_eq!(t.diagnostics[0].node_id, node.id);
    }
}

const ENVELOPE: &[u8] = &[0x1b, 0x08, 0x00, 0x59, 0x00];

fn timing(frame: &UsacFrame) -> &SbrTiming {
    controls(frame).timing().unwrap()
}

fn envelope(frame: &UsacFrame) -> &EnvelopeGrid {
    let SbrGrid::Envelope(grid) = &timing(frame).grids[0] else {
        panic!()
    };
    grid
}

#[test]
fn differential_resets_belong_to_the_first_affected_direction_flag() {
    // bs_amp_res = 1. A single FIXFIX envelope uses 1.5 dB and two use 3 dB.
    let (one, _) = checked(
        ENVELOPE,
        &[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x02,
        ],
    );
    let (two, _) = checked(
        ENVELOPE,
        &[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0x58, 0, 0xc0, 0, 0x16, 0,
        ],
    );
    let env = "sbr_dtdf[0].envelope[0].bs_df_env";
    let noise = "sbr_dtdf[0].noise[0].bs_df_noise";
    for (previous, data, path, bit) in [
        (
            &one,
            [0x14, 0x80, 0x17, 0xd1, 0x70, 0x2f, 0, 0, 0, 0, 0].as_slice(),
            env,
            44,
        ),
        (
            &two,
            &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x1c, 0, 0, 0, 0, 0, 0],
            env,
            44,
        ),
        // Changing only bs_xover_band invalidates both sets of predictors
        // even if the new frequency borders all fit the old table.
        (
            &one,
            &[0x14, 0x80, 0x17, 0xd1, 0x72, 0x90, 0x10, 0, 0, 0x2c, 0],
            env,
            51,
        ),
        (
            &one,
            &[0x14, 0x80, 0x17, 0xd1, 0x72, 0x90, 0x08, 0x03, 0, 0, 0],
            noise,
            52,
        ),
    ] {
        let tree = rejected_after(ENVELOPE, previous, data);
        let node = tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, node.id);
        span(&tree, path, bit, bit + 1);
    }
    // Amplitude steps have no bearing on noise. A second envelope
    // can already reference this frame's first in the new units.
    let (frame, _) = after(
        ENVELOPE,
        &one,
        &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x27, 0, 0x18, 0, 0, 0],
    );
    let flags = &timing(&frame).coding[0];
    assert_eq!(flags.envelope(), &[false, true]);
    assert!(flags.noise()[0]);
}

#[test]
fn eight_fixed_envelopes_share_one_resolution_and_infer_the_first_flags() {
    // Independent FD core, default SBR header, then FIXFIX 11 1 and 1010101 1.
    let (frame, t) = checked(
        ENVELOPE,
        &zero_levels::<27>(&[0x80, 0x00, 0x04, 0x13, 0xd5, 0x80]),
    );
    let grid = envelope(&frame);
    assert_eq!(grid.frame_class(), FrameClass::FixFix);
    assert_eq!(grid.fixed_exponent(), Some(3));
    assert_eq!(grid.high_resolution(), &[true; 8]);
    assert_eq!(grid.borders(), [0, 2, 4, 6, 8, 10, 12, 14, 16]);
    assert_eq!((grid.middle(), grid.attack()), (4, None));
    let dt = &timing(&frame).coding[0];
    assert_eq!(
        dt.envelope(),
        &[false, true, false, true, false, true, false, true]
    );
    assert_eq!(dt.noise(), &[false, true]);
    span(&t, "sbr_grid[0].bs_num_env", 30, 32);
    span(&t, "sbr_grid[0].bs_freq_res", 32, 33);
    assert!(t.find_by_path("sbr_dtdf[0].envelope[0]").is_none());
    span(&t, "sbr_dtdf[0].envelope[1].bs_df_env", 33, 34);
    span(&t, "sbr_dtdf[0].noise[1].bs_df_noise", 40, 41);
    assert_eq!(frame.tail(), 210..216);
}

#[test]
fn variable_grids_keep_wire_order_for_steps_and_time_order_for_resolution() {
    let (frame, t) = checked(
        ENVELOPE,
        &zero_levels::<15>(&[0x80, 0x00, 0x04, 0x16, 0x8a, 0xd4]),
    );
    let g = envelope(&frame);
    assert_eq!(g.frame_class(), FrameClass::FixVar);
    assert_eq!(g.leading(), None);
    assert_eq!(g.trailing(), Some((2, &[0, 2][..])));
    assert_eq!(g.borders(), [0, 10, 16, 18]);
    assert_eq!((g.pointer(), g.attack(), g.middle()), (Some(2), Some(2), 2));
    assert_eq!(g.high_resolution(), &[false, true, true]);
    span(&t, "sbr_grid[0].relative[1].bs_rel_bord_1", 36, 38);
    span(&t, "sbr_grid[0].resolution[2].bs_freq_res", 40, 41);
    span(&t, "sbr_grid[0].resolution[0].bs_freq_res", 42, 43);

    let (frame, t) = checked(
        ENVELOPE,
        &zero_levels::<15>(&[0x80, 0x00, 0x04, 0x1b, 0x84, 0x50]),
    );
    let g = envelope(&frame);
    assert_eq!(g.frame_class(), FrameClass::VarFix);
    assert_eq!(g.leading(), Some((3, &[0, 1][..])));
    assert_eq!(g.trailing(), None);
    assert_eq!(g.borders(), [3, 5, 9, 16]);
    assert_eq!((g.pointer(), g.attack(), g.middle()), (Some(0), None, 1));
    span(&t, "sbr_grid[0].resolution[0].bs_freq_res", 40, 41);

    let (frame, t) = checked(
        ENVELOPE,
        &zero_levels::<18>(&[0x80, 0x00, 0x04, 0x1d, 0x99, 0x18, 0xac]),
    );
    let g = envelope(&frame);
    assert_eq!(g.frame_class(), FrameClass::VarVar);
    assert_eq!(g.leading(), Some((1, &[1][..])));
    assert_eq!(g.trailing(), Some((2, &[0, 1][..])));
    assert_eq!(g.borders(), [1, 5, 12, 16, 18]);
    assert_eq!((g.pointer(), g.attack(), g.middle()), (Some(4), Some(1), 1));
    span(&t, "sbr_grid[0].relative[0].bs_rel_bord_0", 38, 40);
    span(&t, "sbr_grid[0].relative[1].bs_rel_bord_1", 40, 42);
    span(&t, "sbr_grid[0].bs_pointer", 44, 47);
    assert_eq!(frame.tail(), 138..144);
}

#[test]
fn a_coupled_pair_shares_the_grid_but_signals_both_sets_of_directions() {
    let (frame, t) = checked(
        STEREO,
        &zero_levels::<27>(&[0x80, 0, 0, 0, 0, 1, 0xa1, 0xc8]),
    );
    let s = timing(&frame);
    assert_eq!(s.grids.len(), 1);
    assert_eq!(s.coding.len(), 2);
    assert_eq!(s.coding[0].envelope(), &[false, true]);
    assert_eq!(s.coding[0].noise(), &[false, false]);
    assert_eq!(s.coding[1].envelope(), &[false, false]);
    assert_eq!(s.coding[1].noise(), &[false, true]);
    assert!(t.find_by_path("sbr_grid[1]").is_none());
    span(&t, "sbr_dtdf[1].envelope[1].bs_df_env", 59, 60);
    span(&t, "sbr_dtdf[1].noise[1].bs_df_noise", 60, 61);

    let (frame, t) = checked(
        STEREO,
        &zero_levels::<34>(&[0x80, 0, 0, 0, 0, 1, 0x48, 0, 0x16, 0xc0]),
    );
    let s = timing(&frame);
    assert_eq!(s.grids.len(), 2);
    assert_eq!(s.coding[0].envelope(), &[false]);
    assert_eq!(s.coding[1].envelope(), &[false, true, false, true]);
    span(&t, "sbr_grid[1].bs_frame_class", 65, 67);
    span(&t, "sbr_dtdf[1].envelope[1].bs_df_env", 70, 71);
}

#[test]
fn pvc_trailing_codes_are_self_delimiting_and_limit_the_next_split() {
    for (last, code, end, width) in [
        (0, PvcLength::Zero, 16, 1),
        (8, PvcLength::One, 17, 3),
        (10, PvcLength::Two, 18, 3),
        (12, PvcLength::Three, 19, 3),
    ] {
        let mut bytes = [0x80, 0, 4, 0xf5, 0x9a, 0, 0, 0, 0];
        bytes[5] = last;
        let (frame, t) = checked(PVC, &bytes);
        let SbrGrid::Pvc(grid) = &timing(&frame).grids[0] else {
            panic!()
        };
        assert_eq!((grid.bs_var_len_hf, grid.end()), (code, end));
        span(&t, "sbr_grid[0].bs_var_len_hf", 44, 44 + width);
        assert_eq!(timing(&frame).grids[0].envelope_count(), 1);
        assert!(timing(&frame).coding[0].envelope().is_empty());
        assert_eq!(timing(&frame).coding[0].noise(), &[false]);
        assert_eq!(frame.tail(), 69 + width..72);
    }

    let (previous, _) = checked(PVC, &[0x80, 0x00, 0x04, 0xf5, 0x9a, 0x0c, 0x00, 0x00, 0x00]);
    let (frame, t) = after(
        PVC,
        &previous,
        &[0x00, 0x00, 0x01, 0x4b, 0x80, 0x00, 0x00, 0x00],
    );
    let SbrGrid::Pvc(grid) = &timing(&frame).grids[0] else {
        panic!()
    };
    assert_eq!(
        (grid.start, grid.bs_noise_position, grid.end()),
        (Some(3), 4, 18)
    );
    assert!(timing(&frame).coding[0].envelope().is_empty());
    assert_eq!(timing(&frame).grids[0].envelope_count(), 2);
    assert_eq!(timing(&frame).coding[0].noise(), &[true, true]);
    span(&t, "sbr_dtdf[0].noise[0].bs_df_noise", 31, 32);
    let t = rejected_after(PVC, &previous, &[0x00, 0x00, 0x01, 0x20, 0x00]);
    let split = t.find_by_path("sbr_grid[0].bs_noise_position").unwrap();
    assert_eq!(split.status, NodeStatus::Invalid);
    assert_eq!(t.diagnostics[0].node_id, split.id);
}

#[test]
fn only_a_missing_pvc_choice_stops_before_the_grid() {
    let (frame, t) = checked(PVC, REUSE);
    assert_eq!(frame.end, FrameEnd::NeedsPreviousSbrInfo);
    assert!(controls(&frame).timing().is_none());
    assert!(t.find_by_path("previous_sbr_info_missing").is_some());
    assert!(t.find_by_path("sbr_grid[0]").is_none());
    span(&t, "sbr_data", 24, 56);
    let (frame, t) = checked(&[0x1b, 0x08, 0x04, 0x59, 0x00], REUSE);
    assert_eq!(frame.end, FrameEnd::NeedsPreviousSbrHeader);
    assert!(t.find_by_path("previous_sbr_info_missing").is_none());
    span(&t, "sbr_grid[0].bs_frame_class", 24, 26);
    span(&t, "sbr_dtdf[0].envelope[0].bs_df_env", 29, 30);
}

#[test]
fn invalid_counts_pointers_crossings_and_truncation_stop_on_the_decisive_field() {
    for (cfg, data, path, status) in [
        (
            ENVELOPE,
            [0x80, 0x00, 0x04, 0x18, 0x4c].as_slice(),
            "bs_pointer",
            NodeStatus::Invalid,
        ),
        (
            ENVELOPE,
            &[0x80, 0x00, 0x04, 0x1c, 0x38],
            "bs_num_rel_1",
            NodeStatus::Invalid,
        ),
        (
            ENVELOPE,
            &[0x80, 0x00, 0x04, 0x1c, 0x17, 0xc0],
            "relative[1].bs_rel_bord_1",
            NodeStatus::Invalid,
        ),
        (
            ENVELOPE,
            &[0x80, 0x00, 0x04, 0x13],
            "bs_freq_res",
            NodeStatus::Truncated,
        ),
        (
            ENVELOPE,
            &[0x80, 0x00, 0x04, 0x13, 0xd5],
            "noise[1].bs_df_noise",
            NodeStatus::Truncated,
        ),
        (
            PVC,
            &[0x80, 0x00, 0x04, 0xf5, 0x9a, 0x0e],
            "bs_var_len_hf",
            NodeStatus::Invalid,
        ),
        (
            PVC,
            &[0x00, 0x00, 0x02, 0x01, 0x41],
            "bs_var_len_hf",
            NodeStatus::Truncated,
        ),
        (
            PVC,
            &[0x80, 0x00, 0x04, 0x15, 0x04],
            "sbr_invf[0].band[0].bs_invf_mode",
            NodeStatus::Truncated,
        ),
    ] {
        let (_, t) = rejected(cfg, data);
        let node = t
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(node.status, status, "{path}");
        assert_eq!(t.diagnostics[0].node_id, node.id, "{path}");
        if status == NodeStatus::Truncated {
            assert_eq!(node.span.end, BitPos::from_byte(data.len()), "{path}");
        }
    }
}
