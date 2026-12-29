use super::*;
use codec_mpeg_video::{
    VideoError,
    visual::access::{AccessUnit, Configuration},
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
            assert_eq!(plan.resets_references(), flags != 0);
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
        [VOL, I].concat(),
        [VOL, VOL].concat(),
        SEQUENCE.to_vec(),
        I.to_vec(),
    ] {
        let headers = check(&raw, Context::default()).0;
        assert!(Configuration::from_headers(&headers).is_err());
    }
    for raw in [
        [I, P].concat(),
        [I, END, P].concat(),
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
