use super::{
    END, GOV, OBJECT, SEQUENCE, USER,
    b_frames::{EARLY, FUTURE, LATE, bar},
    bidirectional::prefix,
    check,
    inter::{FIELD_STEP, FIRST, copy_previous},
    plane, predictive, rectangular_vol, syntax,
};
use bytes::Bytes;
use codec_mpeg_video::{
    VideoError,
    visual::{
        Context,
        access::Timeline,
        decode::{
            ComponentPlane::{Cb, Cr, Luma},
            Decoder, Direction, SampleDecoder,
        },
    },
};

fn sample(parts: &[&[u8]]) -> Bytes {
    Bytes::from(parts.concat())
}

fn vol() -> Vec<u8> {
    rectangular_vol(8, 32, 16, false, false)
}

#[test]
fn a_sequence_end_preserves_the_last_pictures_signal() {
    let visual = syntax(0xb5, &[(1, 0), (4, 1), (1, 1), (3, 5), (1, 1), (1, 0)]);
    let mut d = SampleDecoder::from_timeline(Timeline::default()).unwrap();
    let last = d
        .decode(
            sample(&[SEQUENCE, &visual, OBJECT, &vol(), FIRST, END]),
            || false,
        )
        .unwrap();
    assert!(d.configuration().is_none());
    let config = last.configuration().unwrap();
    assert!(config.signal().unwrap().video_range);
    let bare = Decoder::try_from(config.layer())
        .unwrap()
        .decode(FIRST, || false)
        .unwrap();
    assert!(bare.configuration().is_none());
    for component in [Luma, Cb, Cr] {
        assert!(
            last.visible_rows(component)
                .eq(bare.visible_rows(component))
        );
    }
}

#[test]
fn recovery_replays_the_new_layer_with_its_inherited_object_only() {
    let visual = syntax(0xb5, &[(1, 0), (4, 1), (1, 1), (3, 5), (1, 1), (1, 0)]);
    let initial = sample(&[SEQUENCE, &visual, OBJECT, &vol()]);
    let cfg = SampleDecoder::from_config(initial)
        .unwrap()
        .configuration()
        .unwrap()
        .clone();
    let mut timeline = Timeline::after_gap(cfg.context());
    let mut decoder = SampleDecoder::from_timeline(timeline.clone()).unwrap();
    assert!(matches!(
        decoder.decode(Bytes::from_static(FIRST), || false),
        Err(VideoError::Missing {
            syntax: "video_object_layer"
        })
    ));
    assert!(decoder.configuration().is_none());
    let raw = sample(&[&vol(), FIRST]);
    let headers = check(&raw, timeline.context()).0;
    let plan = timeline.advance(&headers).unwrap();
    assert!(plan.resets_references());
    assert_eq!(plan.configuration(), &cfg);
    let picture = decoder.decode(raw, || false).unwrap();
    assert_eq!(picture.configuration(), Some(&cfg));
    assert_eq!(decoder.configuration(), timeline.configuration());
    assert!(
        picture
            .configuration()
            .unwrap()
            .signal()
            .unwrap()
            .video_range
    );
}

#[test]
fn headers_keep_sample_coordinates_and_only_successful_sequence_end_deactivates() {
    let init = sample(&[&vol(), USER]);
    let raw = sample(&[&[0, 0], &init, GOV, USER, FIRST, USER]);
    let mut d = SampleDecoder::default();
    let first = d.decode(raw.clone(), || false).unwrap();
    let headers = check(&raw, Context::default()).0;
    assert_eq!(first.header(), plane(&headers, 4).available().unwrap());
    let config = d.configuration().unwrap().clone();
    assert_eq!(first.configuration(), Some(&config));
    let from_init = SampleDecoder::from_config(init).unwrap();
    assert_eq!(from_init.configuration(), Some(&config));
    assert!(SampleDecoder::from_config(raw).is_err());
    let mut fresh = SampleDecoder::from_configuration(config.clone()).unwrap();
    assert!(matches!(
        fresh.decode(Bytes::from_static(FUTURE), || false),
        Err(VideoError::MissingReference {
            direction: Direction::Forward
        })
    ));
    assert!(
        d.decode(sample(&[&FUTURE[..FUTURE.len() - 1], END]), || false)
            .is_err()
    );
    assert_eq!(d.configuration(), Some(&config));
    d.advance_references(sample(&[FUTURE]), || false).unwrap();
    let last = d.decode(sample(&[EARLY, USER, END]), || false).unwrap();
    bar(&last, 6);
    assert_eq!(last.configuration(), Some(&config));
    assert_eq!(d.configuration(), None);
    assert!(matches!(
        d.decode(sample(&[FIRST]), || false),
        Err(VideoError::Missing {
            syntax: "video_object_layer"
        })
    ));
    d.advance_references(sample(&[&vol(), FIRST, END]), || false)
        .unwrap();
    assert_eq!(d.configuration(), None);
    bar(&first, 8);
}

#[test]
fn invalid_or_cancelled_layer_change_preserves_both_references() {
    let mut d = SampleDecoder::from_config(vol().into()).unwrap();
    d.advance_references(sample(&[FIRST]), || false).unwrap();
    d.advance_references(sample(&[FUTURE]), || false).unwrap();
    let old = d.configuration().unwrap().clone();
    let mut changed = vol();
    changed[3] += 1;
    assert!(matches!(
        d.decode(sample(&[&changed, FUTURE]), || false),
        Err(VideoError::MissingReference {
            direction: Direction::Forward
        })
    ));

    assert!(
        d.decode(sample(&[&changed, FIRST, END, USER]), || false)
            .is_err()
    );
    // Tick 2 is a valid future instant for the leading B at tick 1.
    let replacement = sample(&[&changed, &intra(2)]);
    for stop in 1..=5 {
        let mut checks = 0;
        assert!(matches!(
            d.decode(replacement.clone(), || {
                checks += 1;
                checks == stop
            }),
            Err(VideoError::Cancelled)
        ));
        assert_eq!(d.configuration(), Some(&old));
        bar(&d.decode(sample(&[LATE]), || false).unwrap(), 4);
    }
    bar(&d.decode(replacement, || false).unwrap(), 8);
    assert_ne!(d.configuration(), Some(&old));
    assert!(matches!(
        d.decode(sample(&[EARLY]), || false),
        Err(VideoError::MissingReference {
            direction: Direction::Forward
        })
    ));
}

fn group(h: u64, m: u64, s: u64, closed: bool, broken: bool) -> Vec<u8> {
    syntax(
        0xb3,
        &[
            (5, h),
            (6, m),
            (1, 1),
            (6, s),
            (1, closed.into()),
            (1, broken.into()),
        ],
    )
}

fn intra(tick: u8) -> Vec<u8> {
    let mut first = FIRST.to_vec();
    first[4] |= tick << 1;
    first
}

#[test]
fn a_leading_b_can_predict_only_from_the_future_frame_or_fields() {
    // FFmpeg, 32x16 Advanced Simple with low_delay=0. A distinct black
    // frame precedes a closed GOV. The backward B shifts the bar left by
    // one pixel, or swaps the fields (distinguishable in both chroma planes).
    // A seek to the I must reproduce that B without the black frame.
    for (layer, black, step, backward) in [
        (
            &b"\0\0\x01\x20\x08\x86\x84\0\x22\x80\x82\x01\x0a\x31"[..],
            &b"\0\0\x01\xb6\x11\x81\xc6\x08\xf6\xdf\xc6\xdb\x7e"[..],
            FIRST,
            &b"\0\0\x01\xb6\x93\x81\x92\x92\xa7\x7f"[..],
        ),
        (
            &b"\0\0\x01\x20\x08\x86\x84\0\x22\x80\x82\x01\x0e\x31"[..],
            &b"\0\0\x01\xb6\x11\x80\x71\x81\x1e\xdb\xf8\xcd\xb7\xef"[..],
            FIELD_STEP,
            &b"\0\0\x01\xb6\x93\x88\x64\xa7\x7a\x77\xbf"[..],
        ),
    ] {
        let mut future = step.to_vec();
        future[4] |= 2 << 1;
        for (closed, broken) in [(true, false), (false, true), (false, false)] {
            let mut d = SampleDecoder::from_config(Bytes::copy_from_slice(layer)).unwrap();
            let mut timeline = Timeline::from(d.configuration().unwrap().clone());
            let past = d.decode(sample(&[black]), || false).unwrap();
            timeline
                .advance(&check(black, timeline.context()).0)
                .unwrap();
            let mut cold = SampleDecoder::from_timeline(timeline).unwrap();
            let mut first = SampleDecoder::from_config(Bytes::copy_from_slice(layer)).unwrap();
            let entry = sample(&[&group(0, 0, 0, closed, broken), &future]);
            for decoder in [&mut d, &mut cold, &mut first] {
                let anchor = decoder.decode(entry.clone(), || false).unwrap();
                assert!(!anchor.visible_rows(Luma).eq(past.visible_rows(Luma)));
                let picture = decoder.decode(sample(&[backward]), || false).unwrap();
                if step == FIRST {
                    bar(&anchor, 8);
                    bar(&picture, 7);
                } else {
                    assert!(!picture.visible_rows(Cb).eq(anchor.visible_rows(Cb)));
                    for component in [Luma, Cb, Cr] {
                        let rows: Vec<_> = anchor.visible_rows(component).collect();
                        for (y, row) in picture.visible_rows(component).enumerate() {
                            assert_eq!(row, rows[y ^ 1]);
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn a_missing_past_rejects_the_first_dependent_block_without_committing_the_sample() {
    let mut d = SampleDecoder::from_config(vol().into()).unwrap();
    d.advance_references(sample(&[&intra(2)]), || false)
        .unwrap();
    let mut backward = prefix(1, 1, false, 3);
    backward.extend([(2, 1), (3, 1), (2, 3)]);
    for second in [
        &[(1, 1)][..],
        &[(2, 1), (1, 1), (1, 1), (3, 2)], // direct with delta (0,+1)
        &[(2, 1), (4, 1), (2, 3)],
        &[(2, 1), (2, 1), (4, 15)],
    ] {
        let mut bits = backward.clone();
        bits.extend_from_slice(second);
        assert!(matches!(
            d.decode(sample(&[&syntax(0xb6, &bits), END]), || false),
            Err(VideoError::MissingReference {
                direction: Direction::Forward
            })
        ));
    }
    backward.extend([(2, 1), (3, 1), (2, 3)]);
    for tick in [2, 3] {
        let mut invalid = backward.clone();
        invalid[3] = (3, tick);
        let error = d
            .decode(sample(&[&syntax(0xb6, &invalid), END]), || false)
            .unwrap_err();
        assert_eq!(
            yams_diagnostics::Diagnostic::diagnostic(&error)
                .unwrap()
                .code(),
            "mpeg_video.invalid"
        );
    }
    let b = syntax(0xb6, &backward);
    let mut calls = 0;
    assert!(matches!(
        d.decode(sample(&[&b, END]), || {
            calls += 1;
            calls == 4
        }),
        Err(VideoError::Cancelled)
    ));
    bar(&d.decode(sample(&[&b]), || false).unwrap(), 8);
    bar(&d.decode(sample(&[FUTURE]), || false).unwrap(), 2);
}

#[test]
fn the_forward_direction_of_field_prediction_still_needs_a_past_image() {
    let layer = Bytes::from(rectangular_vol(8, 32, 16, true, true));
    let mut d = SampleDecoder::from_config(layer.clone()).unwrap();
    let mut future = FIELD_STEP.to_vec();
    future[4] |= 2 << 1;
    d.advance_references(sample(&[&future]), || false).unwrap();
    for fields in [
        &[(2, 1), (4, 1), (1, 1), (2, 1), (4, 15)][..], // forward
        &[(2, 1), (2, 1), (1, 1), (4, 5), (8, 255)],    // interpolated
    ] {
        let mut bits = prefix(1, 1, true, 3);
        for _ in 0..2 {
            bits.extend_from_slice(fields);
        }
        let coded = syntax(0xb6, &bits);
        assert!(matches!(
            d.decode(sample(&[&coded]), || false),
            Err(VideoError::MissingReference {
                direction: Direction::Forward
            })
        ));
        // With a genuine pair of reference images, the same fields must parse.
        let mut warm = SampleDecoder::from_config(layer.clone()).unwrap();
        warm.advance_references(sample(&[FIELD_STEP]), || false)
            .unwrap();
        warm.advance_references(sample(&[&future]), || false)
            .unwrap();
        warm.decode(sample(&[&coded]), || false).unwrap();
    }
}

#[test]
fn leading_b_uses_the_new_group_second_including_at_midnight() {
    let mut bits = prefix(1, 1, false, 3);
    bits[3] = (3, 0);
    bits.extend([(1, 1), (1, 1)]);
    let b = syntax(0xb6, &bits);
    for (h, m, s, next) in [(0, 0, 0, 1), (23, 59, 59, 0)] {
        for (closed, broken) in [(false, false), (true, false), (false, true)] {
            let mut d = SampleDecoder::default();
            d.advance_references(
                sample(&[&vol(), &group(h, m, s, false, false), &intra(7)]),
                || false,
            )
            .unwrap();
            let entry = sample(&[&vol(), &group(0, 0, next, closed, broken), &intra(2)]);
            d.advance_references(entry.clone(), || false).unwrap();
            let frame = d.decode(sample(&[&b]), || false);
            if closed || broken {
                assert!(matches!(
                    frame,
                    Err(VideoError::MissingReference {
                        direction: Direction::Forward
                    })
                ));
            } else {
                bar(&frame.unwrap(), 8);
            }
            // A seek to the I can bypass a leading B even with no past.
            let mut cold = SampleDecoder::default();
            cold.advance_references(entry, || false).unwrap();
            let mut late = bits.clone();
            for tick in [2, 3] {
                late[3] = (3, tick);
                let error = cold
                    .advance_references(sample(&[&syntax(0xb6, &late), END]), || false)
                    .unwrap_err();
                assert_eq!(
                    yams_diagnostics::Diagnostic::diagnostic(&error)
                        .unwrap()
                        .code(),
                    "mpeg_video.invalid"
                );
            }
            cold.advance_references(sample(&[&b]), || false).unwrap();
            bar(&cold.decode(sample(&[FUTURE]), || false).unwrap(), 2);
        }
    }
}

#[test]
fn skipping_a_non_reference_checks_its_header_and_never_claims_its_texture() {
    let mut d = SampleDecoder::from_config(vol().into()).unwrap();
    d.advance_references(sample(&[FIRST]), || false).unwrap();
    d.advance_references(sample(&[FUTURE]), || false).unwrap();
    let uncoded = syntax(0xb6, &[(2, 2), (1, 0), (1, 1), (3, 1), (1, 1), (1, 0)]);
    for result in [
        d.advance_references(sample(&[&uncoded]), || false),
        d.decode(sample(&[&uncoded]), || false).map(drop),
    ] {
        assert!(matches!(
            result,
            Err(VideoError::Unsupported {
                field: "vop_coded",
                value: 0
            })
        ));
    }
    let bad = sample(&[EARLY, &[0xff]]);
    assert!(d.decode(bad.clone(), || false).is_err());
    d.advance_references(bad, || false).unwrap();
    let mut checks = 0;
    assert!(matches!(
        d.advance_references(sample(&[LATE, END]), || {
            checks += 1;
            checks == 2
        }),
        Err(VideoError::Cancelled)
    ));
    bar(&d.decode(sample(&[LATE]), || false).unwrap(), 4);
    bar(&d.decode(sample(&[&copy_previous()]), || false).unwrap(), 2);
}

#[test]
fn replayed_b_header_establishes_the_same_field_period_as_a_decoded_b() {
    let mut p = predictive::prefix(1, true);
    p[3] = (3, 3);
    p.extend([(4, 7), (1, 1), (2, 2), (5, 0b10011), (5, 0b10011), (1, 1)]);
    let mut b = prefix(1, 1, true, 3);
    b.push((1, 1));
    let first = syntax(0xb6, &b);
    b[3] = (3, 2);
    let second = syntax(0xb6, &b);
    let layer = rectangular_vol(8, 32, 16, true, false);
    let replay = |skip| {
        let mut d = SampleDecoder::from_config(layer.clone().into()).unwrap();
        d.advance_references(sample(&[FIELD_STEP]), || false)
            .unwrap();
        d.advance_references(sample(&[&syntax(0xb6, &p)]), || false)
            .unwrap();
        if skip {
            d.advance_references(sample(&[&first]), || false).unwrap();
        } else {
            d.decode(sample(&[&first]), || false).unwrap();
        }
        let frame = d.decode(sample(&[&second]), || false).unwrap();
        let pixels = frame
            .visible_rows(Luma)
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        (d, pixels)
    };
    let (mut d, expected) = replay(false);
    assert_eq!(replay(true).1, expected);
    // Identical VOL re-establishes Tframe on the first B after it.
    let reset = d.decode(sample(&[&layer, &second]), || false).unwrap();
    assert_ne!(
        reset
            .visible_rows(Luma)
            .flatten()
            .copied()
            .collect::<Vec<_>>(),
        expected
    );
}

#[test]
fn a_skipped_b_still_requires_the_future_reference_and_cannot_replace_the_layer() {
    let mut d = SampleDecoder::default();
    let missing = |result| {
        assert!(matches!(
            result,
            Err(VideoError::MissingReference {
                direction: Direction::Backward
            })
        ))
    };
    missing(d.advance_references(sample(&[&vol(), EARLY]), || false));
    assert!(d.configuration().is_none());
    d = SampleDecoder::from_config(vol().into()).unwrap();
    let config = d.configuration().unwrap().clone();
    missing(d.advance_references(sample(&[EARLY, END]), || false));
    assert_eq!(d.configuration(), Some(&config));
    d.advance_references(sample(&[FIRST]), || false).unwrap();
    d.advance_references(sample(&[FUTURE]), || false).unwrap();
    let mut changed = vol();
    changed[3] += 1;
    for suffix in [&[][..], END] {
        missing(d.advance_references(sample(&[&changed, EARLY, suffix]), || false));
        let mut too_late = EARLY.to_vec();
        too_late[4] = 0x97;
        let error = d
            .advance_references(sample(&[&vol(), &too_late, suffix]), || false)
            .unwrap_err();
        assert_eq!(
            yams_diagnostics::Diagnostic::diagnostic(&error)
                .unwrap()
                .code(),
            "mpeg_video.invalid"
        );
        assert_eq!(d.configuration(), Some(&config));
        bar(&d.decode(sample(&[LATE]), || false).unwrap(), 4);
    }
}

#[test]
fn group_only_restart_keeps_the_period_until_a_vol_is_sent() {
    let layer = rectangular_vol(8, 32, 16, true, false);
    let mut p = predictive::prefix(1, true);
    p[3] = (3, 3);
    p.extend([(4, 7), (1, 1), (2, 2), (5, 0b10011), (5, 0b10011), (1, 1)]);
    let mut b = prefix(1, 1, true, 3);
    b.push((1, 1));
    let first = [
        sample(&[FIELD_STEP]),
        Bytes::from(syntax(0xb6, &p)),
        Bytes::from(syntax(0xb6, &b)),
    ];
    let mut i = FIELD_STEP.to_vec();
    i[4] |= 5 << 1;
    p[1] = (2, 2);
    p[3] = (3, 0);
    b[3] = (3, 7);
    for (closed, broken) in [(true, false), (false, true)] {
        let mut d = SampleDecoder::from_config(layer.clone().into()).unwrap();
        for raw in &first {
            d.advance_references(raw.clone(), || false).unwrap();
        }
        let gov = group(0, 0, 0, closed, broken);
        assert!(
            d.advance_references(sample(&[&gov, &i[..i.len() - 1]]), || false)
                .is_err()
        );
        d.decode(first[2].clone(), || false).unwrap();
        d.advance_references(sample(&[&gov, &i]), || false).unwrap();
        assert!(matches!(
            d.decode(first[2].clone(), || false),
            Err(VideoError::MissingReference {
                direction: Direction::Forward
            })
        ));
        d.advance_references(syntax(0xb6, &p).into(), || false)
            .unwrap();
        // Recomputing Tframe at B7 would collapse B7 and P8 after rounding.
        d.decode(syntax(0xb6, &b).into(), || false).unwrap();
        let err = d
            .decode(sample(&[&layer, &syntax(0xb6, &b)]), || false)
            .unwrap_err();
        assert_eq!(
            yams_diagnostics::Diagnostic::diagnostic(&err)
                .unwrap()
                .code(),
            "mpeg_video.invalid"
        );
    }
}

#[test]
fn reconstruction_errors_keep_the_original_sample_unit_and_reason() {
    let prefix = sample(&[&vol(), USER, GOV]);
    let bad = sample(&[&prefix, FIRST, &[0xff]]);
    let e = SampleDecoder::default().decode(bad, || false).unwrap_err();
    let report = yams_diagnostics::DiagnosticReport::capture(&e);
    assert_eq!(
        report.frames().first().map(|f| f.operation()),
        Some("mpeg_video.unit")
    );
    assert!(
        report
            .to_string()
            .contains(&format!("index=3 offset={}", prefix.len()))
    );
    assert_eq!(report.code(), "mpeg_video.invalid");
}

#[test]
fn random_access_at_later_intra_uses_the_first_b_period_of_the_layer() {
    // At 8 Hz the first pair has B at 1, the next has B at 6, two
    // ticks after the new I. Both field directions depend on Tframe.
    let vol = rectangular_vol(8, 32, 16, true, false);
    let mut p = predictive::prefix(1, true);
    p[3] = (3, 3);
    p.extend([(4, 7), (1, 1), (2, 2), (5, 0b10011), (5, 0b10011), (1, 1)]);
    let mut b = prefix(1, 1, true, 3);
    b.push((1, 1));
    let first = [
        sample(&[FIELD_STEP]),
        Bytes::from(syntax(0xb6, &p)),
        Bytes::from(syntax(0xb6, &b)),
    ];
    let mut i = FIELD_STEP.to_vec();
    i[4] |= 4 << 1;
    p[3] = (3, 7);
    b[3] = (3, 6);
    let second = [
        Bytes::from(i),
        Bytes::from(syntax(0xb6, &p)),
        Bytes::from(syntax(0xb6, &b)),
    ];

    let mut linear = SampleDecoder::from_config(vol.into()).unwrap();
    let mut timeline = Timeline::from(linear.configuration().unwrap().clone());
    for raw in &first {
        let context = timeline.configuration().unwrap().context();
        timeline.advance(&check(raw, context).0).unwrap();
        linear.decode(raw.clone(), || false).unwrap();
    }
    let mut closed =
        SampleDecoder::from_configuration(timeline.configuration().unwrap().clone()).unwrap();
    for raw in &first {
        closed.advance_references(raw.clone(), || false).unwrap();
    }
    let mut seek = SampleDecoder::from_timeline(timeline).unwrap();
    assert!(matches!(
        seek.decode(first[1].clone(), || false),
        Err(VideoError::MissingReference {
            direction: Direction::Forward
        })
    ));
    assert!(matches!(
        seek.advance_references(sample(&[&first[2], END]), || false),
        Err(VideoError::MissingReference {
            direction: Direction::Backward
        })
    ));
    for (index, raw) in second.iter().enumerate() {
        let a = linear.decode(raw.clone(), || false).unwrap();
        // Closed GOV without a new VOL retires references, keeps Tframe.
        let block = if index == 0 {
            sample(&[&group(0, 0, 0, true, false), raw])
        } else {
            raw.clone()
        };
        let c = closed.decode(block, || false).unwrap();
        let b = seek.decode(raw.clone(), || false).unwrap();
        for component in [Luma, Cb, Cr] {
            assert!(a.visible_rows(component).eq(c.visible_rows(component)));
            assert!(a.visible_rows(component).eq(b.visible_rows(component)));
        }
    }
}
