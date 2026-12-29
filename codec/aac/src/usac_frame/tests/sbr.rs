use super::*;

const PVC: &[u8] = &[0x1b, 0x08, 0x05, 0x59, 0x00];
const FIRST: &[u8] = &[0x80, 0x00, 0x04, 0xf5, 0x9a, 0xa6];

fn controls(frame: &UsacFrame) -> &SbrPrefix {
    let FrameElement::Channel { sbr: Some(sbr), .. } = &frame.elements[0] else {
        panic!("missing SBR controls")
    };
    sbr
}

#[test]
fn independent_pvc_uses_the_configured_header_and_explicit_pitch() {
    let (u, t) = checked(PVC, FIRST);
    let s = controls(&u);
    assert_eq!(s.bits, 21..40);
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
    assert_eq!(u.end, FrameEnd::Sbr);
    assert_eq!(u.elements[0].bits(), 1..40);
    assert_eq!(u.tail(), 40..48);
    assert!(t.find_by_path("sbr_info_present").is_none());
    span(&t, "sbr_info.bs_xover_band", 22, 26);
    span(&t, "sbr_info.bs_pvc_mode", 27, 29);
    span(&t, "sbr_use_dflt_header", 29, 30);
    span(&t, "patching[0].sbr_pitch_in_bins", 33, 40);
    span(&t, "sbr_data", 40, 48);
}

const STEREO: &[u8] = &[0x1b, 0x10, 0x24, 0x59, 0x00];
const REUSE: &[u8] = &[0x00, 0x00, 0x01, 0x51];
const CHANGE: &[u8] = &[0x00, 0x00, 0x02, 0x11, 0xa8, 0x80];
const FULL: &[u8] = &[0x00, 0x00, 0x03, 0x90, 0x53, 0xf9, 0x6c, 0x28, 0x80];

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

    let (first, _) = checked(PVC, FIRST);
    let (edited, _) = after(PVC, &first, CHANGE);
    let params = controls(&edited).update.parameters().unwrap();
    assert_eq!(params.info.bs_pvc_mode, Some(PvcMode::Mode1));
    assert_eq!(params.header, Some(HeaderSource::Configured));
    let (next, _) = after(PVC, &edited, REUSE);
    assert_eq!(controls(&next).update, SbrUpdate::Reuse(Some(params)));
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
    let (changed, _) = after(PVC, &first, CHANGE);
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
    let (separate, t) = checked(
        STEREO,
        &[0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0x48, 0x05, 0x10],
    );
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
    let (coupled, t) = checked(STEREO, &[0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa5, 0x10]);
    assert_eq!(
        controls(&coupled).channels,
        SbrChannels::Coupled(Patching::Harmonic(HarmonicPatching {
            sbr_oversampling_flag: true,
            sbr_pitch_in_bins: None
        }))
    );
    assert!(t.find_by_path("patching[1]").is_none());
    span(&t, "sbr_data", 52, 64);
}

#[test]
fn residual_pairs_use_their_sbr_layout_even_with_two_core_channels() {
    // Both cores are FD. Stereo config 2 carries one SBR channel,
    // stereo config 3 carries two. Bit 48 changes meaning with the layout.
    let mono = &[0x1b, 0x10, 0x24, 0x59, 0x22, 0x00, 0x04];
    let stereo = &[0x1b, 0x10, 0x24, 0x59, 0x32, 0x00, 0x04];
    let data = &[0x80, 0x00, 0x00, 0x00, 0x00, 0x01, 0xa5, 0x10];
    let (one, t) = checked(mono, data);
    assert_eq!(
        controls(&one).channels,
        SbrChannels::Single(Patching::Conventional)
    );
    span(&t, "patching[0].sbr_patching_mode", 48, 49);
    assert!(t.find_by_path("bs_coupling").is_none());
    let (two, t) = checked(stereo, data);
    assert!(matches!(controls(&two).channels, SbrChannels::Coupled(_)));
    span(&t, "bs_coupling", 48, 49);
    span(&t, "patching[0].sbr_patching_mode", 49, 50);
}

#[test]
fn sbr_history_does_not_cross_incompatible_tool_configuration() {
    let (first, _) = checked(PVC, FIRST);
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
        (&FIRST[..5], "sbr_data"),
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
