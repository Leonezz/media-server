//! H.274 §§7.3 and 8.17.2. SARI is forbidden even when it only cancels.
use super::*;
use sei_declarations::{nested, single};

const SARI: &[u8] = include_bytes!("../../../../tests/vtm-sari.vvc");
const RATIO: &[u8] = &[204, 6, 0x7f, 0xc0, 1, 0, 0, 0xe0];
const CANCEL: &[u8] = &[204, 1, 0xc0];

fn constant() -> Vec<VvcNalUnit> {
    // VTM 24.0 with --AspectRatioInfoPresent=1 --AspectRatioIdc=1.
    // Disabling --SEISampleAspectRatioInfo removes NAL 2 and sets this
    // single VUI bit. All remaining NAL bytes are identical.
    let mut units = first(SARI, 6);
    assert_eq!(units[2], prefix(0, RATIO.to_vec()));
    units[0] = edited(&units[0], |sps| sps[111] |= 4);
    units
}

#[test]
fn constant_vui_excludes_sari_in_both_assemblers_only_for_valid_prefix_signals() {
    let mut reader = VvcAccessUnitAssembler::default();
    let mut check = |units: &[VvcNalUnit], expected| {
        assert_eq!(physical(units.to_vec()).err(), expected);
        assert_eq!(single(&mut reader, units).err(), expected);
    };
    check(&first(SARI, 6), None);
    let mut units = constant();
    for message in [RATIO, CANCEL] {
        for body in [message.to_vec(), nested(message)] {
            for skip in [0, 4096] {
                let mut payload = [42, 1, 0x59].repeat(skip);
                payload.extend(&body);
                units[2] = prefix(0, payload);
                check(&units, Some(2));
            }
        }
    }
    for msg in [vec![204, 0], vec![47, 1, 0x68]] {
        units[2] = prefix(0, msg);
        check(&units, None);
    }
    units.push(nal(VvcNaluType::SuffixSeiNut, &[204, 1, 0xc0, 0x80]));
    check(&units, None);
    check(&first(SARI, 6), None);
}

#[test]
fn nested_sari_checks_the_active_sps_of_each_target_before_ols_filtering() {
    let mut units = first(SEPARATE, 15);
    // Layer 0 has no VUI. Only the second PU declares a constant SAR.
    units[9] = VvcNalUnit::try_new(
        units[9].header(),
        sequence::with_vui(&units[9], 898, &[0x0c, 4, 0x40]),
    )
    .unwrap();
    units.insert(7, prefix(0, vec![133, 4, 0x18, 204, 1, 0xc0]));
    assert!(physical(units.clone()).is_ok());
    units[7] = prefix(0, nested(CANCEL));
    assert_eq!(physical(units).err(), Some(7));
}
