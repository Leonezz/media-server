//! AV2-ISOBMFF §3.5.1.2. A single sample entry carrying two layers.

use super::*;
use codec_av2::assembly::Av2Output;
use mp4_adapter::{
    demux::{Av2AnnexBExtractor, Av2DirectBinding, decode_av2_file_sample},
    mux::Av2RemuxEntry,
    track::{Av2EmbeddedAlpha, Av2EmbeddedAlphaPair, Av2EmbeddedLayer},
};
use wire_codec::WireDecodeWith;

// AVM 1.0.0 scalable_encoder. Replace only the local LCR at 2..8.
// Both originals and the replacement decode to the same six 64x64
// pictures with avmdec --all-layers. X0/M1 depends on M0, both view 1.
const TIP: &[u8] = include_bytes!("../../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
const LCR: &[u8] = &[
    13, 0x40, 4, 0, 0x10, 3, 0x10, 0, 0x18, 0x10, 0x10, 0, 0x1c, 0x40,
];
const COLOUR: &[u8] = &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x60, 0x80];
const AU2C: &[u8] = &[7, 255]; // Configurable profile, level 31, High tier.
const TEXTURE: Av2EmbeddedLayer = Av2EmbeddedLayer {
    stream_id: 0,
    mlayer_id: 0,
};
const ALPHA: Av2EmbeddedLayer = Av2EmbeddedLayer {
    stream_id: 0,
    mlayer_id: 1,
};
const PAIR: Av2EmbeddedAlphaPair = Av2EmbeddedAlphaPair {
    texture: TEXTURE,
    alpha: ALPHA,
};

fn pixi() -> Av2PixelInformationBox {
    Av2PixelInformationBox::decode_exact(COLOUR).unwrap()
}

fn config(kind: Av2SampleEntryKind, lcr: &[u8]) -> Av2CodecConfiguration {
    let bytes = match kind {
        Av02 => [&[0, 2][..], lcr, &TIP[8..42]].concat(),
        Au02 => AU2C.to_vec(),
    };
    Av2CodecConfiguration::decode_with_exact(bytes.as_slice(), kind).unwrap()
}

fn entry(config: &Av2CodecConfiguration) -> Bytes {
    let mut body = VisualSampleEntryHeader::new(64, 64)
        .encode_to_vec()
        .unwrap();
    body.extend(encode_raw_box(FourCC::PIXI, COLOUR).unwrap());
    body.extend(encode_raw_box(FourCC::COLR, b"nclx\0\x02\0\x02\0\x02\0").unwrap());
    let box_type = match config.kind() {
        Av02 => FourCC::AV2C,
        Au02 => FourCC::AU2C,
    };
    body.extend(encode_raw_box(box_type, config.as_bytes()).unwrap());
    encode_raw_box(config.kind().fourcc(), &body).unwrap()
}

#[test]
fn av02_is_known_before_media_and_au02_follows_selected_layers() {
    let alpha = [&TIP[..2], LCR, &TIP[8..]].concat();
    for kind in [Av02, Au02] {
        let config = config(kind, LCR);
        let mut state = Av2EmbeddedAlpha::new(&config, Some(&pixi())).unwrap();
        assert_eq!(state.pairs(), if kind == Av02 { &[PAIR][..] } else { &[] });
        let mut assembler = Av2TemporalAssembler::default();
        if let Some(start) = config.first_obu_offset() {
            assembler
                .install_external_parameters(start, config.obus())
                .unwrap();
        }
        let bytes = entry(&config);
        if kind == Av02 {
            let err = Av2RemuxEntry::decode_exact(bytes.clone(), 1).unwrap_err();
            assert!(
                matches!(err, Mp4AdapterError::UnsupportedCodec(ref reason)
                if reason.contains("embedded alpha")),
                "{err:?}"
            );
        }
        let mut extractor = Av2AnnexBExtractor::decode_exact(bytes).unwrap();
        let mut binding = Av2DirectBinding::default();
        for (i, (start, end)) in [(0, 94), (94, 121), (121, 138)].into_iter().enumerate() {
            let pos = if start == 0 && kind == Av02 {
                50
            } else {
                start + 2
            };
            let sample = Bytes::copy_from_slice(&alpha[pos..end]);
            let unit = decode_av2_file_sample(&mut assembler, &config, pos as u64, sample.clone())
                .unwrap();
            let direct = Some(binding.observe(&unit).unwrap());
            state.observe(&unit, direct).unwrap();
            assert_eq!(state.pairs(), &[PAIR]);
            let [texture, auxiliary] = unit.frames() else {
                panic!("two frames")
            };
            assert!(TEXTURE.matches(texture) && ALPHA.matches(auxiliary));
            assert!(!ALPHA.matches(texture) && !TEXTURE.matches(auxiliary));
            assert!(
                unit.frames()
                    .iter()
                    .all(|f| f.output() != Av2Output::NotOutput)
            );
            assert_eq!(TEXTURE.physical(&unit), Some((0, 0)));
            assert_eq!(ALPHA.physical(&unit), Some((0, 1)));
            assert_eq!(state.observe(&unit, None).is_err(), kind == Au02);
            assert_eq!(state.pairs(), &[PAIR]);
            let raw = extractor
                .extract_file_sample(pos as u64, sample_clock(i as u64), sample)
                .unwrap();
            assert_eq!(raw, &alpha[start..end]);
        }
    }
}

#[test]
fn view_auxiliary_type_and_direct_colour_are_all_required() {
    let pair = |lcr: &[u8]| Av2EmbeddedAlpha::new(&config(Av02, lcr), Some(&pixi())).unwrap();
    for (index, value) in [(12, 0x2c), (11, 0x10)] {
        let mut modified = LCR.to_vec();
        modified[index] = value;
        assert!(pair(&modified).pairs().is_empty());
    }
    // Reserved view codes are ignored even when the two bytes agree.
    let mut reserved = LCR.to_vec();
    reserved[8] = 0x58;
    reserved[12] = 0x5c;
    assert!(pair(&reserved).pairs().is_empty());

    let mut explicit = vec![
        15, 0x40, 4, 0, 0x10, 3, 0x10, 0, 0x40, 0x78, 0x10, 0x10, 0, 0x40, 0x7c, 0x40,
    ];
    assert_eq!(pair(&explicit).pairs(), &[PAIR]);
    explicit[14] = 0x8c;
    assert!(pair(&explicit).pairs().is_empty());
    let config = config(Av02, LCR);
    for idc in [0, 1, 5, 6] {
        let pixels =
            Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, idc << 5][..]).unwrap();
        assert!(
            Av2EmbeddedAlpha::new(&config, Some(&pixels))
                .unwrap()
                .pairs()
                .is_empty()
        );
    }
    assert!(
        Av2EmbeddedAlpha::new(&config, None)
            .unwrap()
            .pairs()
            .is_empty()
    );
}

// Two physical streams, one M each. Except for activating local LCR 1
// in the two sequence headers, the original AVM picture data is untouched.
const X: &[u8] = include_bytes!("../../../../../codec/av2/tests/data/avm-x-restart.obu");
const X_TEXTURE: &[u8] = &[9, 0x40, 4, 0, 0x10, 1, 0x10, 0, 0x18, 0x40];
const X_ALPHA: &[u8] = &[11, 0xc0, 1, 4, 0, 0x10, 1, 0x10, 0x10, 0, 0x18, 0x40];
const OTHER: Av2EmbeddedLayer = Av2EmbeddedLayer {
    stream_id: 1,
    mlayer_id: 0,
};
const X_PAIR: Av2EmbeddedAlphaPair = Av2EmbeddedAlphaPair {
    texture: TEXTURE,
    alpha: OTHER,
};

fn sequences() -> (Vec<u8>, Vec<u8>) {
    let mut colour = X[11..33].to_vec();
    let mut alpha = X[251..276].to_vec();
    colour[4] |= 0x20; // seq_lcr_id = 1 (4:2:0)
    alpha[5] |= 0x08; // seq_lcr_id = 1 (monochrome)
    (colour, alpha)
}

fn first_pair(texture: &[u8], colour: &[u8], alpha: &[u8]) -> Vec<u8> {
    [
        &X[2..11],
        texture,
        colour,
        &X[33..251],
        X_ALPHA,
        alpha,
        &X[276..291],
    ]
    .concat()
}

fn external(records: &[&[u8]]) -> Av2CodecConfiguration {
    let mut bytes = vec![0, (records.len() - 1) as u8];
    for record in records {
        bytes.extend(*record);
    }
    Av2CodecConfiguration::decode_with_exact(bytes.as_slice(), Av02).unwrap()
}

#[test]
fn sparse_streams_keep_their_logical_roles_across_a_partial_restart() {
    let (colour, alpha) = sequences();
    let msdo = &X[2..11];
    let out = external(&[msdo, X_TEXTURE, &colour, X_ALPHA, &alpha]);
    assert_eq!(
        Av2EmbeddedAlpha::new(&out, Some(&pixi())).unwrap().pairs(),
        &[X_PAIR]
    );

    let first = first_pair(X_TEXTURE, &colour, &alpha);
    let restart = [msdo, X_TEXTURE, &colour, &X[577..795]].concat();
    let pictures = [&X[33..251], &X[276..291]].concat();
    for (config, label) in [(config(Au02, &[]), 1), (out, 1), (config(Au02, &[]), 2)] {
        // At X0's restart the absent second stream may be reassigned.
        let mut restart = restart.clone();
        restart[6] = label << 1;
        let mut both = X[797..1045].to_vec();
        both[1029 - 797] = label;
        let mut state = Av2EmbeddedAlpha::new(&config, Some(&pixi())).unwrap();
        let mut assembler = Av2TemporalAssembler::default();
        let mut binding = Av2DirectBinding::default();
        let (first, restart) = if let Some(offset) = config.first_obu_offset() {
            assembler
                .install_external_parameters(offset, config.obus())
                .unwrap();
            (pictures.as_slice(), &X[577..795])
        } else {
            (first.as_slice(), restart.as_slice())
        };
        for (i, (sample, tx, ax)) in [
            (first, Some(0), Some(1)),
            (&X[293..523], Some(0), None),
            (&X[525..544], None, Some(1)),
            (restart, Some(0), None),
            (&both, Some(0), Some(label)),
            (&X[1047..], Some(0), None),
        ]
        .into_iter()
        .enumerate()
        {
            let unit = decode_av2_file_sample(
                &mut assembler,
                &config,
                (i as u64 + 1) * 1000,
                Bytes::copy_from_slice(sample),
            )
            .unwrap_or_else(|error| panic!("TU {i}, {:?}: {error}", config.kind()));
            let direct = Some(binding.observe(&unit).unwrap());
            state.observe(&unit, direct).unwrap();
            assert_eq!(state.pairs(), &[X_PAIR], "TU {i}, {:?}", config.kind());
            assert_eq!(TEXTURE.physical(&unit), tx.map(|x| (x, 0)));
            assert_eq!(OTHER.physical(&unit), ax.map(|x| (x, 0)));
            if i == 4 && label == 2 {
                let frame = &unit.frames()[1];
                assert_eq!(frame.header().xlayer_id(), 2);
                assert_eq!(frame.stream_id(), 1);
                let source = frame.layer_selection().unwrap().local().unwrap();
                assert_eq!(source.offset(), 1_259);
                assert_eq!(source.obu().header().xlayer_id(), 1);
                assert_eq!(frame.config().sequence_offset(), 1_271);
                let record = source.obu().layer_configuration_record().unwrap();
                assert_eq!(source.xlayer_info(2), record.xlayer(1));
                assert!(record.xlayer(2).is_none());
                assert!(
                    record
                        .validate_sequence(2, frame.config().syntax())
                        .is_err()
                );
                assert!(record.validate_frame(frame.header(), 64, 64).is_err());
                // Unchanged bit depth, but the selected LCR declares alpha.
                let wrong =
                    Av2PixelInformationBox::decode_exact(&[0, 0, 0, 1, 1, 8, 0x40][..]).unwrap();
                wrong
                    .validate_sequence(&frame.config().syntax().prefix)
                    .unwrap();
                assert!(wrong.validate_layer(frame).is_err());
            }
            if i == 2 && config.kind() == Au02 {
                // A newly selected entry has no prior texture declaration.
                let mut fresh = Av2EmbeddedAlpha::new(&config, Some(&pixi())).unwrap();
                fresh.observe(&unit, direct).unwrap();
                assert!(fresh.pairs().is_empty());
            }
        }
    }
}

// Global LCR 1 for X0/M0 and X1/M0. Both use view 1, segment 0 of
// global atlas 5. Its two 64x64 rectangles take inputs X1 then X0.
const GLOBAL: &[u8] = &[
    29, 0xc0, 31, 0x20, 0, 0, 0, 0xca, 2, 0xa0, 8, 0x10, 1, 0x10, 0, 0, 0, 0, 0x18, 9, 0x10, 1,
    0x10, 0, 0, 0, 0x10, 0, 0x18, 0x40,
];
const ATLAS: &[u8] = &[
    16, 0xc4, 31, 0xa5, 2, 8, 16, 0x54, 0x1c, 8, 0x20, 0x41, 0x83, 2, 8, 16, 0x48,
];

#[test]
fn only_the_atlas_composition_using_this_alpha_and_texture_consumes_the_pair() {
    let (colour, alpha) = sequences();
    let mut disabled = ATLAS.to_vec();
    disabled[12] = 3; // ats_msi_alpha_segment_flag[0] = 0
    let mut reversed = ATLAS.to_vec();
    reversed[8] = 0x0c;
    reversed[12] = 0x87; // X0 as alpha for X1 is a different composition
    let mut different_segment = GLOBAL.to_vec();
    different_segment[23] = 0x10; // X1/M0 uses segment 1
    for (global, atlas, matches) in [
        (GLOBAL, ATLAS, false),
        (GLOBAL, &disabled, true),
        (GLOBAL, &reversed, true),
        (&different_segment, &disabled, false),
    ] {
        let out = external(&[&X[2..11], global, atlas, &colour, &alpha]);
        let fixed = Av2EmbeddedAlpha::new(&out, Some(&pixi())).unwrap();
        let expected = if matches { &[X_PAIR][..] } else { &[] };
        assert_eq!(fixed.pairs(), expected);
        let bytes = [
            &X[2..11],
            global,
            atlas,
            &colour,
            &X[33..251],
            &alpha,
            &X[276..291],
        ]
        .concat();
        let config = config(Au02, &[]);
        let mut selected = Av2EmbeddedAlpha::new(&config, Some(&pixi())).unwrap();
        let unit = decode_av2_file_sample(
            &mut Av2TemporalAssembler::default(),
            &config,
            500,
            bytes.into(),
        )
        .unwrap();
        selected
            .observe(
                &unit,
                Some(Av2DirectBinding::default().observe(&unit).unwrap()),
            )
            .unwrap();
        assert_eq!(selected.pairs(), expected);
    }
}

#[test]
fn dormant_records_and_a_previous_entry_cannot_supply_the_missing_pair() {
    let mut dormant = LCR.to_vec();
    dormant[2] = 8; // Local record 2. The actual sequence selects 1.
    let external = external(&[&dormant, &TIP[2..8], &TIP[8..17], &TIP[17..42]]);
    assert!(
        Av2EmbeddedAlpha::new(&external, Some(&pixi()))
            .unwrap()
            .pairs()
            .is_empty()
    );
    let au = config(Au02, &[]);
    let mut selected = Av2EmbeddedAlpha::new(&au, Some(&pixi())).unwrap();
    let mut fixed = Av2EmbeddedAlpha::new(&config(Av02, LCR), Some(&pixi())).unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    for (i, lcr) in [LCR, &TIP[2..8]].into_iter().enumerate() {
        let sample = [lcr, &TIP[8..86]].concat();
        let unit = decode_av2_file_sample(&mut assembler, &au, 500 + i as u64 * 100, sample.into())
            .unwrap();
        let direct = Some(Av2DirectBinding::default().observe(&unit).unwrap());
        if i == 1 {
            assert!(selected.observe(&unit, None).is_err());
            assert_eq!(selected.pairs(), &[PAIR]);
        }
        selected.observe(&unit, direct).unwrap();
        assert_eq!(selected.pairs(), if i == 0 { &[PAIR][..] } else { &[] });
        // Sample evidence never rewrites the out-of-band declaration.
        fixed.observe(&unit, direct).unwrap();
        assert_eq!(fixed.pairs(), &[PAIR]);
    }
}

fn renamed(raw: &[u8], x: u8) -> Vec<u8> {
    let obu = Av2Obu::decode_exact(raw).unwrap();
    let h = obu.header();
    let next = Av2ObuHeader::try_new(h.obu_type, h.tlayer_id(), Some((h.mlayer_id(), x))).unwrap();
    Av2Obu::try_new(next, obu.payload().clone())
        .unwrap()
        .encode_to_vec()
        .unwrap()
}

fn renamed_msdo() -> Vec<u8> {
    let mut msdo = X[2..11].to_vec();
    msdo[4] = 0x42; // stream 0 now X1
    msdo[6] = 4; // stream 1 now X2
    msdo
}

#[test]
fn initial_msdo_preserves_the_absent_texture_when_alpha_takes_its_old_number() {
    let (colour, alpha) = sequences();
    let config = config(Au02, &[]);
    let mut state = Av2EmbeddedAlpha::new(&config, Some(&pixi())).unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    let mut binding = Av2DirectBinding::default();
    let texture = [
        renamed(X_TEXTURE, 1),
        renamed(&colour, 1),
        renamed(&X[33..251], 1),
    ]
    .concat();
    let join = [
        renamed_msdo(),
        renamed(X_ALPHA, 2),
        renamed(&alpha, 2),
        renamed(&X[276..291], 2),
    ]
    .concat();
    // Physical X1 becomes index 0, X2 becomes index 1. The original
    // colour LCR remains meaningful while only X2 contributes a picture.
    for (i, bytes) in [texture, join, renamed(&X[293..523], 1)]
        .into_iter()
        .enumerate()
    {
        let unit =
            decode_av2_file_sample(&mut assembler, &config, 1000 * (i as u64 + 1), bytes.into())
                .unwrap();
        let layer = binding.observe(&unit).unwrap();
        assert_eq!(layer.physical(&unit), (i != 1).then_some((1, 0)));
        let direct = Some(layer);
        state.observe(&unit, direct).unwrap();
        if i == 0 {
            assert!(state.pairs().is_empty());
        } else {
            assert_eq!(state.pairs(), &[X_PAIR]);
        }
    }
}

#[test]
fn texture_can_restart_at_the_previous_alpha_label_with_the_same_local_id() {
    let (colour, alpha) = sequences();
    let first = first_pair(X_TEXTURE, &colour, &alpha);
    let restart = [
        renamed_msdo(),
        renamed(X_TEXTURE, 1),
        renamed(&colour, 1),
        renamed(&X[33..251], 1),
    ]
    .concat();
    let inter = renamed(&X[525..544], 2);

    let config = config(Au02, &[]);
    let mut state = Av2EmbeddedAlpha::new(&config, Some(&pixi())).unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    let mut binding = Av2DirectBinding::default();
    for (i, (bytes, tx, ax)) in [
        (first, Some(0), Some(1)),
        (restart, Some(1), None),
        (inter, None, Some(2)),
    ]
    .into_iter()
    .enumerate()
    {
        let unit = decode_av2_file_sample(
            &mut assembler,
            &config,
            1_000 * (i as u64 + 1),
            bytes.into(),
        )
        .unwrap_or_else(|error| panic!("TU {i}: {error:?}"));
        let current = binding.observe(&unit).unwrap();
        let direct = Some(current);
        assert_eq!(current.physical(&unit), tx.map(|x| (x, 0)));
        assert_eq!(OTHER.physical(&unit), ax.map(|x| (x, 0)));
        state.observe(&unit, direct).unwrap();
        assert_eq!(state.pairs(), &[X_PAIR]);
        if i != 0 {
            let frame = &unit.frames()[0];
            let source = frame.layer_selection().unwrap().local().unwrap();
            assert_eq!(frame.stream_id(), if i == 1 { 0 } else { 1 });
            assert_eq!(source.offset(), if i == 1 { 2_009 } else { 1_259 });
            assert_eq!(source.obu().header().xlayer_id(), 1);
            if i == 2 {
                assert_eq!(source.obu().encode_to_vec().unwrap(), X_ALPHA);
                assert_eq!(frame.config().sequence_offset(), 1_271);
            }
        }
    }
}

#[test]
fn an_absent_direct_layer_keeps_its_original_lcr_colour_when_both_labels_move() {
    use codec_av2::content::Av2Color;
    let (colour, alpha) = sequences();
    let mut texture = X_TEXTURE.to_vec();
    texture[4] = 0x33; // Embedded-layer map and full-range BT.709
    let first = first_pair(&texture, &colour, &alpha);

    let restart = [
        renamed_msdo(),
        renamed(X_ALPHA, 2),
        renamed(&alpha, 2),
        renamed(&X[276..291], 2),
    ]
    .concat();
    let inter = renamed(&X[293..523], 1);

    let config = config(Au02, &[]);
    let mut state = Av2EmbeddedAlpha::new(&config, Some(&pixi())).unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    let mut binding = Av2DirectBinding::default();
    for (i, (bytes, physical)) in [
        (first, Some((0, 0))),
        (restart, None),
        (inter, Some((1, 0))),
    ]
    .into_iter()
    .enumerate()
    {
        let unit = decode_av2_file_sample(
            &mut assembler,
            &config,
            1_000 * (i as u64 + 1),
            bytes.into(),
        )
        .unwrap();
        let current = binding.observe(&unit).unwrap();
        let direct = Some(current);
        assert_eq!(current.physical(&unit), physical);
        state.observe(&unit, direct).unwrap();
        assert_eq!(state.pairs(), &[X_PAIR]);
        if physical.is_some() {
            current
                .validate_color(&unit, Av2Color::try_new(1, 1, 1, true).unwrap())
                .unwrap();
            assert!(
                current
                    .validate_color(&unit, Av2Color::try_new(1, 1, 1, false).unwrap())
                    .is_err()
            );
            let source = unit.frames()[0].layer_selection().unwrap().local().unwrap();
            assert_eq!(source.offset(), 1_009);
            assert_eq!(source.obu().header().xlayer_id(), 0);
        }
    }
}
