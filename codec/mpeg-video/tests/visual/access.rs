use super::*;
use codec_mpeg_video::{
    VideoError,
    visual::access::{AccessUnit, Configuration, Timeline},
};

fn configuration(raw: &[u8]) -> Configuration {
    let headers = check(raw, Context::default()).0;
    let config = Configuration::from_headers(&headers).unwrap();
    assert_eq!(config.context(), headers.context());
    config
}

#[test]
fn one_vop_owns_its_exact_range_between_headers_and_sequence_end() {
    let description = [SEQUENCE, USER, VISUAL, USER, OBJECT, VOL, USER].concat();
    let config = configuration(&description);
    assert_eq!(config.combined().dimensions(), (160, 96));
    let raw = [&description[..], GOV, USER, I, END].concat();
    let start = description.len() + GOV.len() + USER.len();
    for split in 1..raw.len() {
        let headers =
            Headers::decode_with_exact(split_at(&raw, split), Context::default()).unwrap();
        assert_eq!(headers.context(), Context::default());
        let plan = AccessUnit::plan(&headers, None).unwrap();
        assert_eq!(plan.configuration(), &config);
        assert!(plan.next_configuration().is_none());
        assert!(plan.resets_references());
        assert_eq!(plan.plane_index(), 9);
        assert_eq!(plan.plane_range(), start..start + I.len());
        assert_eq!(&raw[plan.plane_range()], I);
        let data = &plan.plane().coded.as_ref().unwrap().macroblocks;
        assert_eq!(data.start, (start + 4) * 8 + 18);
        assert_eq!(data.end, (start + I.len()) * 8);
    }
}

#[test]
fn repeated_headers_preserve_the_open_group_but_closed_or_broken_groups_reset_it() {
    let prefix = [SEQUENCE, VISUAL, OBJECT, VOL, USER].concat();
    let previous = configuration(&prefix);
    for flags in 0..4 {
        let mut group = GOV.to_vec();
        group[6] |= flags << 4;
        for leading in [&prefix[..], VOL, &[]] {
            let headers = check(&[leading, &group, I].concat(), previous.context()).0;
            let plan = AccessUnit::plan(&headers, Some(&previous)).unwrap();
            let gov = plan.group().unwrap();
            assert_eq!(gov.closed_gov, flags & 2 != 0);
            assert_eq!(gov.broken_link, flags & 1 != 0);
            assert!(!plan.configuration_changed());
            assert_eq!(plan.resets_references(), flags != 0);
            assert_eq!(plan.starts_layer(), !leading.is_empty());
            assert_eq!(plan.next_configuration(), Some(&previous));
        }
    }
    for (raw, kind) in [
        (I, CodingType::Intra),
        (P, CodingType::Predictive),
        (B, CodingType::Bidirectional),
    ] {
        let headers = check(raw, previous.context()).0;
        let plan = AccessUnit::plan(&headers, Some(&previous)).unwrap();
        assert_eq!(plan.plane().vop_coding_type, kind);
        assert!(!plan.starts_layer());
        assert_eq!(plan.plane_index(), 0);
        assert!(!plan.resets_references());
    }
}

#[test]
fn switching_object_or_layer_identity_resets_even_with_the_same_layout() {
    let previous = configuration(&[OBJECT, VOL].concat());
    let mut layer = VOL.to_vec();
    layer[3] += 1;
    let mut object = OBJECT.to_vec();
    object[3] += 1;
    for prefix in [layer, [&object[..], VOL].concat()] {
        let headers = check(&[&prefix[..], I].concat(), previous.context()).0;
        let plan = AccessUnit::plan(&headers, Some(&previous)).unwrap();
        assert!(plan.resets_references());
        assert!(plan.configuration_changed());
        assert_ne!(plan.configuration(), &previous);
        assert_eq!(plan.configuration().combined(), previous.combined());
    }
}

#[test]
fn in_band_clock_replacement_is_local_and_cannot_reinterpret_an_earlier_vop() {
    let previous = configuration(VOL);
    let next = configuration(&simple_clock(8));
    let skip = syntax(0xb6, &[(2, 1), (3, 6), (1, 1), (3, 7), (1, 1), (1, 0)]);
    let raw = [simple_clock(8), skip.clone()].concat();
    let headers = check(&raw, previous.context()).0;
    let plan = AccessUnit::plan(&headers, Some(&previous)).unwrap();
    assert_eq!(plan.next_configuration(), Some(&next));
    assert!(plan.resets_references());
    assert!(plan.plane().coded.is_none());
    assert_eq!(plan.plane().vop_time_increment, 7);
    assert_eq!(plan.plane().modulo_time_base, 2);
    assert_eq!(
        previous.context().resolution().unwrap().ticks_per_second(),
        12
    );

    // The sequence end hides the entry clock from the final Context.
    let tail = check(&[skip.as_slice(), END].concat(), next.context()).0;
    assert!(AccessUnit::plan(&tail, Some(&previous)).is_err());
    assert!(AccessUnit::plan(&tail, Some(&next)).is_ok());
    let stale = check(&[SEQUENCE, VOL, I].concat(), next.context()).0;
    assert!(AccessUnit::plan(&stale, None).is_ok());
}

#[test]
fn binding_retains_source_colour_and_object_version_across_a_bare_layer() {
    let visual = syntax(
        0xb5,
        &[
            (1, 1),
            (4, 5),
            (3, 1),
            (4, 1),
            (1, 1),
            (3, 5),
            (1, 1),
            (1, 0),
        ],
    );
    let cfg = configuration(&[SEQUENCE, &visual, OBJECT, VOL].concat());
    let headers = check(&[INHERITED, I].concat(), cfg.context()).0;
    let plan = AccessUnit::plan(&headers, Some(&cfg)).unwrap();
    let next = plan.configuration();
    assert!(next.signal().unwrap().video_range);
    assert_eq!(cfg.signal(), next.signal());
    assert_eq!(headers.context(), next.context());
    assert!(next.layer().identifier.is_none());
    assert_eq!(next.combined().dimensions(), (160, 96));
    let standalone = check(&[INHERITED, USER].concat(), cfg.context()).0;
    assert_eq!(
        Configuration::in_band(&standalone).unwrap().as_ref(),
        Some(next)
    );
    assert!(Configuration::from_headers(&standalone).is_err());
    // A reader with header context but no replay layer must bind a new
    // VOL, even when the old layout still describes the following VOP.
    let mut restart = Timeline::after_gap(cfg.context());
    let old = check(I, cfg.context()).0;
    assert!(matches!(
        restart.advance(&old),
        Err(VideoError::Missing {
            syntax: "video_object_layer"
        })
    ));
    assert!(restart.configuration().is_none());
    let bound = restart.advance(&headers).unwrap();
    assert!(bound.resets_references());
    assert_eq!(bound.configuration(), next);
    for prefix in [SEQUENCE, VISUAL] {
        let raw = [prefix, VOL, I].concat();
        let headers = check(&raw, cfg.context()).0;
        let plan = AccessUnit::plan(&headers, Some(&cfg)).unwrap();
        assert!(plan.resets_references());
        assert!(plan.configuration().signal().is_none());
        assert_eq!(plan.configuration().context(), headers.context());
        assert_eq!(
            plan.configuration().context().profile(),
            cfg.context().profile()
        );
    }
}

#[test]
fn failed_activation_never_falls_back_to_a_preceding_vol() {
    let previous = configuration(VOL);
    for prefix in [SEQUENCE, VISUAL, OBJECT] {
        let headers = check(&[prefix, I].concat(), previous.context()).0;
        assert!(matches!(
            AccessUnit::plan(&headers, Some(&previous)),
            Err(VideoError::Missing {
                syntax: "video_object_layer"
            })
        ));
    }
    let mut sprite = VOL.to_vec();
    sprite[13] |= 2;
    let headers = check(&[&sprite[..], I].concat(), previous.context()).0;
    assert!(matches!(
        AccessUnit::plan(&headers, Some(&previous)),
        Err(VideoError::DeferredLayer {
            reason: DeferredReason::Sprite
        })
    ));
    let mesh = syntax(0xb5, &[(1, 0), (4, 3)]);
    let headers = check(&[&mesh[..], VOL, I].concat(), previous.context()).0;
    assert!(matches!(
        AccessUnit::plan(&headers, Some(&previous)),
        Err(VideoError::Unsupported {
            field: "visual_object_type",
            ..
        })
    ));
}

#[test]
fn header_inspection_accepts_more_than_a_single_picture_plan() {
    let cfg = configuration(VOL);
    for raw in [
        [VOL, GOV].concat(),
        [VOL, END].concat(),
        [VOL, VOL].concat(),
        SEQUENCE.to_vec(),
        I.to_vec(),
    ] {
        let headers = check(&raw, Context::default()).0;
        assert!(Configuration::from_headers(&headers).is_err());
        assert_eq!(Configuration::in_band(&headers).unwrap(), None);
    }
    for raw in [
        [I, END, USER].concat(),
        [I, VOL].concat(),
        [I, GOV].concat(),
        [I, END, END].concat(),
        [I, b"\0\0\x01\xb4"].concat(),
        [GOV, P].concat(),
        [GOV, B].concat(),
        [GOV, GOV, I].concat(),
        [VOL, VOL, I].concat(),
        [b"\0\0\x01\xb8", I].concat(),
        VOL.to_vec(),
    ] {
        let headers = check(&raw, cfg.context()).0;
        assert!(AccessUnit::plan(&headers, Some(&cfg)).is_err(), "{raw:?}");
    }
    let headers = check(I, Context::default()).0;
    assert!(AccessUnit::plan(&headers, None).is_err());
    assert!(AccessUnit::plan(&headers, Some(&cfg)).is_err());
}

#[test]
fn distinguish_packed_vops_from_a_picture_in_a_description_or_after_the_end() {
    let cfg = configuration(VOL);
    let config = check(&[VOL, I].concat(), Context::default()).0;
    let after_end = check(&[I, END, P].concat(), cfg.context()).0;
    let packed = check(&[I, P].concat(), cfg.context()).0;
    for error in [
        Configuration::from_headers(&config).unwrap_err(),
        AccessUnit::plan(&after_end, Some(&cfg)).err().unwrap(),
    ] {
        assert!(matches!(
            error,
            VideoError::Invalid {
                field: "visual start_code",
                value: 0xb6
            }
        ));
    }
    assert!(matches!(
        AccessUnit::plan(&packed, Some(&cfg)),
        Err(VideoError::Unsupported {
            field: "additional vop_start_code",
            value: 0xb6
        })
    ));
    for plane in [I, P, B] {
        let headers = check(&[plane, USER, END].concat(), cfg.context()).0;
        let plan = AccessUnit::plan(&headers, Some(&cfg)).unwrap();
        assert!(!plan.resets_references());
        assert!(plan.next_configuration().is_none());
    }
}

#[test]
fn uncoded_vops_are_not_group_access_points() {
    let cfg = configuration(VOL);
    let vop = syntax(0xb6, &[(2, 0), (1, 0), (1, 1), (4, 0), (1, 1), (1, 0)]);
    for flags in 0..4 {
        let mut group = GOV.to_vec();
        group[6] |= flags << 4;
        let raw = [&group[..], &vop].concat();
        let headers = check(&raw, cfg.context()).0;
        assert!(plane(&headers, 1).available().unwrap().coded.is_none());
        assert!(matches!(
            AccessUnit::plan(&headers, Some(&cfg)),
            Err(VideoError::Unsupported {
                field: "first GOV vop_coded",
                value: 0
            })
        ));
    }
}

#[test]
fn configuration_is_self_contained_and_preflights_pixel_limits() {
    let cfg = configuration(VOL);
    let borrowed = check(VOL, cfg.context()).0;
    assert!(matches!(
        Configuration::from_headers(&borrowed),
        Err(VideoError::Missing {
            syntax: "matching visual header context"
        })
    ));
    let fresh = check(&[SEQUENCE, VOL].concat(), cfg.context()).0;
    assert!(Configuration::from_headers(&fresh).is_ok());
    let large = rectangular_vol(12, 8191, 8191, false, false);
    let headers = check(&large, Context::default()).0;
    assert!(codec_mpeg_video::visual::picture::Combined::try_from(layer(&headers, 0)).is_ok());
    assert!(matches!(
        Configuration::from_headers(&headers),
        Err(VideoError::Limit {
            resource: "image pixels",
            ..
        })
    ));
    let sample = check(&[&large[..], I].concat(), cfg.context()).0;
    assert!(matches!(
        AccessUnit::plan(&sample, Some(&cfg)),
        Err(VideoError::Limit {
            resource: "image pixels",
            ..
        })
    ));
}

#[test]
fn a_readable_but_partitioned_vol_never_reuses_the_old_combined_layer() {
    // FFmpeg -data_partitioning 1. This VOL has a four-bit clock too.
    let partitioned = b"\0\0\x01\x20\x00\xc4\x8d\x88\x00\x85\x03\x04\x08\x14\x71";
    let cfg = configuration(VOL);
    let headers = check(&[&partitioned[..], I].concat(), cfg.context()).0;
    assert!(plane(&headers, 1).available().is_ok());
    assert!(matches!(
        AccessUnit::plan(&headers, Some(&cfg)),
        Err(VideoError::Unsupported {
            field: "data_partitioned",
            value: 1
        })
    ));
    let raw = [&b"\0\0\x01\xb0\xe1"[..], VISUAL, OBJECT, VOL, I].concat();
    let studio = check(&raw, cfg.context()).0;
    assert!(matches!(
        AccessUnit::plan(&studio, Some(&cfg)),
        Err(VideoError::DeferredLayer {
            reason: DeferredReason::Studio
        })
    ));
}

#[test]
fn an_inherited_context_cannot_hide_out_of_order_configuration_headers() {
    let current = configuration(VOL);
    for raw in [
        [SEQUENCE, SEQUENCE, VOL, I].concat(),
        [VISUAL, SEQUENCE, VOL, I].concat(),
        [OBJECT, VISUAL, VOL, I].concat(),
        [GOV, VOL, I].concat(),
        [VOL, SEQUENCE, VOL, I].concat(),
    ] {
        let headers = check(&raw, current.context()).0;
        assert!(matches!(
            AccessUnit::plan(&headers, Some(&current)),
            Err(VideoError::Invalid {
                field: "visual start_code",
                ..
            })
        ));
    }
}

#[test]
fn a_failed_sample_cannot_update_or_clear_the_indexed_clock() {
    let mut state = Timeline::default();
    let first = check(&[VOL, I].concat(), Context::default()).0;
    let plan = state.advance(&first).unwrap();
    assert!(plan.starts_layer());
    let ctx = plan.configuration().context();
    assert_eq!(state.configuration(), Some(plan.configuration()));
    let future = check(P, ctx).0;
    assert!(!state.advance(&future).unwrap().starts_layer());
    let old = state.clone();
    let mut late = B.to_vec();
    late[4] = 0x93; // same tick as the P
    let headers = check(&[&late, END].concat(), ctx).0;
    assert!(matches!(
        state.advance(&headers),
        Err(VideoError::Invalid {
            field: "b_vop_time",
            value: 3
        })
    ));
    assert_eq!(state, old);
    let uncoded = syntax(0xb6, &[(2, 2), (1, 0), (1, 1), (4, 1), (1, 1), (1, 0)]);
    let headers = check(&[&uncoded, END].concat(), ctx).0;
    assert!(matches!(
        state.advance(&headers),
        Err(VideoError::Unsupported {
            field: "vop_coded",
            value: 0
        })
    ));
    assert_eq!(state, old);
    state.advance(&check(B, ctx).0).unwrap();
    assert_ne!(state, old);
    state.advance(&check(&[I, END].concat(), ctx).0).unwrap();
    assert_eq!(state, Timeline::default());
}
