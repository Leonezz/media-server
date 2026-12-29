//! D.4.1 and D.4.2 require the actual BP, not simply the last BP in the NAL.
use super::{
    buffering::{DU, Readers},
    *,
};
use wire_codec::{BitWrite, MsbBitWriter};

fn short() -> VvcNalUnit {
    prefix(0, vec![1, 1, 0x68])
}

#[test]
fn pt_uses_the_cvs_period_and_reports_the_actual_message_not_the_closing_picture() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    let mut readers = Readers::default();
    let mut bad_idr = idr.to_vec();
    bad_idr[3] = short();
    readers.picture(&bad_idr, Some(3));
    readers.picture(idr, None);
    let mut bad_p = p.to_vec();
    bad_p[0] = short();
    readers.picture(&bad_p, Some(0));
    readers.picture(idr, None);
    readers.picture(p, None);
    // Reset on a new CVS. With no BP in-band, Annex C.1 permits
    // out-of-band timing. Do not parse even a short PT under the old BP.
    bad_idr.remove(2);
    readers.picture(&bad_idr, None);
    readers.picture(&bad_p, None);
    // The PT can also follow its own BP in the same NAL.
    let mut same = idr.to_vec();
    let mut both = wire_codec::ebsp::unescape_ebsp_to_rbsp(idr[2].payload()).into_owned();
    assert_eq!(both.pop(), Some(0x80));
    both.extend([1, 1, 0x68]);
    same[2] = prefix(0, both);
    same.remove(3);
    readers.picture(&same, Some(2));
}

#[test]
fn a_new_period_replaces_or_invalidates_the_old_layout_for_its_target() {
    let stream = first(DU, 17);
    let (idr, p) = stream.split_at(10);
    let du_in_pt = edited(&idr[2], |b| b[5] |= 8); // type, size, then bit 28 of BP
    for (bp, pt, reject) in [
        (idr[2].clone(), short(), true),
        (du_in_pt.clone(), p[0].clone(), true),
        (du_in_pt, prefix(0, vec![1, 4, 0, 0, 0x20, 0x10]), false),
        (prefix(0, vec![0, 1, 0x58]), short(), false),
    ] {
        let mut readers = Readers::default();
        readers.picture(idr, None);
        let mut second = p.to_vec();
        second[0] = pt;
        second.insert(0, bp);
        readers.picture(&second, reject.then_some(1));
    }
}

#[test]
fn physical_pt_uses_applicable_ols_before_the_unselected_pu_is_removed() {
    // OLS 0 is the base layer. OLS 1 contains both layers, so only the
    // second wrapper selects the direct PT in the following PU.
    for (target, fail) in [(0xb8, false), (0x97, true)] {
        let mut source = first(GROUPED, 13);
        source.insert(11, prefix(1, vec![1, 1, 0x60]));
        source.insert(6, prefix(0, vec![133, 7, target, 0, 4, 0x80, 0, 0, 0xc8]));
        assert_eq!(physical(source).err(), fail.then_some(12));
    }
}

#[test]
fn pt_checks_du_and_nal_counts_against_the_actual_two_ctu_pictures() {
    let mut units = first(DU, 10);
    units[2] = edited(&units[2], |b| b[5] |= 8);
    for (count, nalus, reject) in [(1, 0, false), (2, 1, false), (2, 2, true), (3, 0, true)] {
        let mut b = MsbBitWriter::new();
        b.write_bits(18, 0).unwrap();
        b.write_ue(count - 1).unwrap();
        if count > 1 {
            b.write_bit(true);
            b.write_bits(7, 4).unwrap();
            for _ in 0..count {
                b.write_ue(nalus).unwrap();
            }
        }
        b.write_bits(8, 0).unwrap();
        if !b.bits_written().is_multiple_of(8) {
            b.write_bit(true);
        }
        let body = b.into_vec();
        units[3] = prefix(0, [&[1, body.len() as u8][..], &body].concat());
        Readers::default().picture(&units, reject.then_some(3));
    }
}

#[test]
fn active_sps_limits_the_display_period_and_dpb_delay_independently() {
    let units = first(DU, 10);
    let mut field = units.clone();
    let mut slot = units.clone();
    // FFmpeg trace_headers locates sps_field_seq_flag at NAL bit
    // 1173 and dpb_max_dec_pic_buffering_minus1[0] at bits 111..116.
    field[0] = edited(&units[0], |body| body[144] |= 4);
    let bytes = units[0].payload();
    let mut b = MsbBitWriter::new();
    let copy = |range: std::ops::Range<usize>, b: &mut MsbBitWriter| {
        for bit in range {
            b.write_bit(bytes[bit / 8] & (0x80 >> (bit % 8)) != 0);
        }
    };
    copy(0..95, &mut b);
    b.write_ue(0).unwrap();
    copy(100..bytes.len() * 8 - 7, &mut b);
    slot[0] = VvcNalUnit::try_new(
        units[0].header(),
        wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(b.into_vec()),
    )
    .unwrap();
    for (mut picture, field, slot) in [
        (units, false, false),
        (field, true, false),
        (slot, false, true),
    ] {
        let seq = VvcSequenceHeader::inspect_bytes(picture[0].payload().clone())
            .parsed
            .unwrap();
        assert_eq!(seq.sps_field_seq_flag, field);
        assert_eq!(
            seq.dpb_parameters[0].dpb_max_dec_pic_buffering_minus1 == 0,
            slot
        );
        Readers::default().picture(&picture, None);
        picture[3] = prefix(0, vec![1, 4, 0, 0, 0, 0x60]); // display period minus one = 1
        Readers::default().picture(&picture, field.then_some(3));
        picture[3] = prefix(0, vec![1, 4, 0, 0, 0x40, 0x20]); // DPB output delay = 1
        Readers::default().picture(&picture, slot.then_some(3));
    }
}

#[test]
fn all_rasl_constraint_uses_the_projected_ols_not_the_layer_carrying_pt() {
    let source = first(GROUPED, 18);
    for (base_only, rasl, expected) in [
        (false, [true, true], true),
        (false, [true, false], false),
        (true, [true, false], true),
        (true, [false, true], false),
    ] {
        let make = |mut body: Vec<u8>| {
            if base_only {
                body.splice(..0, [133, body.len() as u8 + 1, 0xb8]);
            }
            prefix(0, body)
        };
        let mut idr = source[..13].to_vec();
        let mut next = source[13..].to_vec();
        idr.insert(6, make(vec![0, 4, 0x80, 0, 0, 0xd4]));
        for (i, flag) in [1, 3].into_iter().zip(rasl) {
            if flag {
                let mut h = next[i].header();
                h.nal_unit_type = VvcNaluType::RaslNut;
                next[i] = VvcNalUnit::try_new(h, next[i].payload().clone()).unwrap();
            }
        }
        // 1 + 1 bit delays, alternative flag, one 4-bit NAL row, display period and marker.
        next.insert(1, make(vec![1, 2, 0x20, 1]));
        let mut split = VvcAccessUnitSplitter::default();
        for (units, reject) in [(&idr, false), (&next, expected)] {
            for (i, nal) in units.iter().enumerate() {
                assert!(split.push(nal.clone(), i).unwrap().is_none());
            }
            let mut at = None;
            let result = split.finish_access_unit_tracked(|&id| at = Some(id), Err);
            assert_eq!(
                result.is_err(),
                reject,
                "{base_only} {rasl:?} {:?}",
                result.err()
            );
            if reject {
                assert_eq!(at, Some(1));
            }
        }
    }
}
