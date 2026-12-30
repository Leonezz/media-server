//! H.274 §8.5.2 and H.266 D.12.2. Test the SPS referenced by the
//! picture, independently of the optional SEI detail budget.
use super::*;
use wire_codec::{BitWrite, MsbBitWriter};

fn grain(model: u8, component: usize, value: i64, separate: bool) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    b.write_bits(3, u64::from(model)).unwrap(); // cancel = 0
    b.write_bit(separate);
    if separate {
        b.write_bits(3, 4).unwrap(); // 12-bit model for all components
        b.write_bits(3, 4).unwrap();
        b.write_bit(false);
        b.write_bytes(&[1, 1, 1]).unwrap();
    }
    b.write_bits(6, 4).unwrap(); // additive, log2_scale_factor = 4
    b.write_bits(3, 4 >> component).unwrap();
    b.write_bits(11, 0).unwrap(); // one interval, one coefficient
    b.write_bytes(&[0, 255]).unwrap();
    b.write_se(value).unwrap();
    b.write_bit(true);
    if !b.is_byte_aligned() {
        b.write_rbsp_trailing_bits();
    }
    let data = b.into_vec();
    let mut message = vec![19, data.len() as u8];
    message.extend(data);
    message
}

fn check(units: &[VvcNalUnit], expected: Option<usize>) {
    assert_eq!(physical(units.to_vec()).err(), expected);
    assert_eq!(
        single(&mut VvcAccessUnitAssembler::default(), units).err(),
        expected
    );
}

#[test]
fn inherited_coefficients_obey_the_referenced_depth_even_after_detail_omission() {
    // The VTM stream has 10-bit 4:2:0. External colour description
    // remains possible even if VUI colour fields are absent.
    for (model, component, value, valid) in [
        (0, 0, 1023, true),
        (0, 0, 1024, false),
        (1, 1, -512, true),
        (1, 1, -513, false),
        (1, 2, 511, true),
        (1, 2, 512, false),
    ] {
        let msg = grain(model, component, value, false);
        for lead in [vec![], [42, 1, 0x59].repeat(4096)] {
            for body in [msg.clone(), nested(&msg)] {
                let units = picture(0, &[&[lead.as_slice(), &body].concat()]);
                check(&units, (!valid).then_some(5));
            }
        }
    }
    let mut reader = VvcAccessUnitAssembler::default();
    single(&mut reader, &picture(0, &[])).unwrap();
    let bad = grain(0, 1, 1024, false);
    assert_eq!(single(&mut reader, &picture(1, &[&bad])), Err(1));
    single(&mut reader, &picture(0, &[&grain(0, 1, 1024, true)])).unwrap();
    let mut units = picture(0, &[]);
    let mut suffix = bad;
    suffix.push(0x80);
    units.insert(
        6,
        VvcNalUnit::try_new(
            VvcNaluHeader::new(VvcNaluType::SuffixSeiNut),
            wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(suffix),
        )
        .unwrap(),
    );
    check(&units, None);
}

#[test]
fn monochrome_prohibits_only_inherited_chroma_and_a_separate_model_has_its_own_depth() {
    let mono = include_bytes!("../../../../tests/vtm-mono8-p.vvc");
    let twelve = include_bytes!("../../../../tests/vtm-420-12bit-p.vvc");
    for (source, msg, bad) in [
        (mono.as_slice(), grain(0, 0, 255, false), false),
        (mono, grain(0, 0, 256, false), true),
        (mono, grain(0, 1, 0, false), true),
        (mono, grain(0, 2, 0, false), true),
        (mono, grain(0, 1, 4095, true), false),
        (mono, grain(2, 1, 0, false), false), // reserved, ignore
        (twelve, grain(0, 1, 4095, false), false),
        (twelve, grain(0, 1, 4096, false), true),
    ] {
        let stream = VvcAnnexB::decode_exact(source).unwrap();
        let mut units: Vec<_> = stream.units()[..5].iter().map(|n| n.nal.clone()).collect();
        units.insert(3, prefix(0, msg));
        check(&units, bad.then_some(3));
    }
}

#[test]
fn film_grain_repetition_and_scope_precede_layer_extraction() {
    let msg = grain(0, 0, 1, false);
    let other = grain(0, 0, 2, false);
    let nest = nested(&msg);
    check(&picture(0, &[&msg, &nest, &msg, &nest]), None);
    check(&picture(0, &[&msg, &nest, &msg, &nest, &msg]), Some(9));
    check(&picture(0, &[&msg, &nested(&other)]), Some(6));

    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-spatial.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..14].iter().map(|n| n.nal.clone()).collect();
    units.insert(12, prefix(1, other));
    units.insert(6, prefix(0, msg));
    let survey: VvcLayerSurvey = units.iter().map(VvcNalUnit::header).collect();
    let valid = physical(units.clone()).unwrap();
    let plan = survey
        .select(
            &valid,
            Some(VvcOperatingPoint::try_new(0, 0).unwrap()),
            None,
        )
        .unwrap();
    plan.extract_au(valid.units().to_vec()).unwrap();
    units[13] = prefix(1, grain(0, 0, 1024, false));
    assert_eq!(physical(units.clone()).err(), Some(13));
    // A nesting on layer 0 can also target layer 1, conflicting with
    // the later message there even if layer 1 will not be extracted.
    units[13] = prefix(1, nested(&grain(0, 0, 1, false)));
    units[6] = prefix(0, nested(&grain(0, 0, 2, false)));
    assert_eq!(physical(units).err(), Some(13));
}

#[test]
fn subpicture_grain_scope_follows_the_referenced_sps() {
    let stream =
        VvcAnnexB::decode_exact(include_bytes!("../../../../tests/vtm-subpic-id31.vvc").as_slice())
            .unwrap();
    let mut units: Vec<_> = stream.units()[..6].iter().map(|n| n.nal.clone()).collect();
    let scoped = |id: u8, value| {
        let msg = grain(0, 0, value, false);
        let mut wrapper = vec![133, 2 + msg.len() as u8, 0x5a, id << 6 | 0x20];
        wrapper.extend(msg);
        wrapper
    };
    // D.6.2 maps both subsets to the sole subpicture in a different
    // stream. Their contents need only agree when targets intersect.
    let parts = [scoped(3, 1), scoped(1, 2)].concat();
    units.insert(2, prefix(0, parts.clone()));
    check(&units, None);
    check(&picture(0, &[&parts]), Some(5));
    check(&picture(0, &[&scoped(3, 1024)]), Some(5));
}
