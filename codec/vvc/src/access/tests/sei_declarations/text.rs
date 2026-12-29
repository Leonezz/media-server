//! H.274 §8.35.2. Tag URI and encoder descriptions are keyed CLVS
//! declarations. The prefix examples use the text payloads from VTM 24.0.
use super::*;
use codec_h26x::{VvcTextOperation, VvcTextPurpose};

const ENCODER: &[u8] = b"\xdb\x0f\x06\x7d\xfd\0zxx\0VTM-24\0";
const COMMENT: &[u8] = b"\xdb\x0c\x03\x01\x6d\0en\0Blue\0";

fn named(purpose: u8, id: u16, body: &str) -> Vec<u8> {
    let mut v = vec![219, (9 + body.len()) as u8, purpose];
    v.extend(((id << 2) | 1).to_be_bytes());
    v.extend(b"\0und\0");
    v.extend(body.bytes());
    v.push(0);
    v
}

#[test]
fn text_description_keys_are_checked_at_declared_clvs_starts_only() {
    for (purpose, a, b) in [
        (6, "Encoder-A", "Encoder-B"),
        (5, "tag:example.org,2023:clip", "tag:example.org,2024:clip"),
    ] {
        let one = named(purpose, 91, a);
        let other = named(purpose, 92, a);
        let changed = named(purpose, 91, b);
        let cancel = [219, 2, purpose, 0xc0];
        let mut r = VvcAccessUnitAssembler::default();
        single(&mut r, &picture(0, &[COMMENT])).unwrap();
        assert_eq!(single(&mut r.clone(), &picture(1, &[&one])), Err(1));
        // A new IDR starts a fresh CLVS. The two purposes use independent IDs.
        single(&mut r, &picture(0, &[COMMENT, &one])).unwrap();
        assert_eq!(single(&mut r.clone(), &picture(1, &[&other])), Err(1));
        assert_eq!(single(&mut r.clone(), &picture(1, &[&changed])), Err(1));
        let mut extension = one.clone();
        extension[1] += 1;
        extension.push(0x80);
        assert_eq!(single(&mut r.clone(), &picture(1, &[&extension])), Err(1));
        single(&mut r, &picture(1, &[&cancel, &nested(&one)])).unwrap();
        assert_eq!(single(&mut r.clone(), &picture(2, &[&changed])), Err(1));
        single(&mut r, &picture(2, &[&one])).unwrap();

        let first = VvcAccessUnit::try_new(None, picture(0, &[])).unwrap();
        let mut cold = VvcAccessUnitAssembler::with_config(first.config().clone());
        single(&mut cold, &picture(1, &[&one])).unwrap();
        assert_eq!(single(&mut cold.clone(), &picture(2, &[&changed])), Err(1));
        single(&mut cold, &picture(2, &[&other])).unwrap();
    }
}

#[test]
fn text_description_distinct_payloads_and_exact_repetition_have_different_limits() {
    let mut other = ENCODER.to_vec();
    other[15] = b'5';
    for n in [0, 4096] {
        let mut raw = [42, 1, 0x59].repeat(n);
        raw.extend(nested(ENCODER));
        raw.extend(COMMENT);
        let au = VvcAccessUnit::try_new(None, picture(0, &[&raw, &named(3, 91, "Green")])).unwrap();
        let updates: Vec<_> = au.text_description_updates().collect();
        assert_eq!(updates.len(), 3);
        let last = updates[2];
        assert!(last.whole);
        assert_eq!(last.signal.purpose, VvcTextPurpose::Encoder);
        assert_eq!(last.signal.id, Some(8063));
        assert_eq!(
            last.signal.operation,
            VvcTextOperation::Signalled {
                persistent: true,
                count: 1,
                omitted: n != 0
            }
        );
        assert_eq!((last.nal, last.rbsp_offset), (5, (n * 3 + 5) as u32));
        let bad = picture(0, &[&raw, &other]);
        assert_eq!(physical(bad.clone()).err(), Some(6));
        assert_eq!(single(&mut VvcAccessUnitAssembler::default(), &bad), Err(6));
    }
    assert!(physical(picture(0, &[&COMMENT.repeat(4)])).is_ok());
    assert_eq!(physical(picture(0, &[&COMMENT.repeat(5)])).err(), Some(5));
    let au = VvcAccessUnit::try_new(None, picture(0, &[&[219, 2, 7, 0xc0], &[219, 3, 3, 0, 3]]))
        .unwrap();
    assert_eq!(au.text_description_updates().len(), 0);
}

#[test]
fn text_description_each_ols_keeps_its_actual_source() {
    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../../../tests/vtm-ols.vvc"
    )))
    .unwrap();
    let mut idr: Vec<_> = stream.units()[..15].iter().map(|u| u.nal.clone()).collect();
    let different = named(6, 8063, "other layer");
    idr.insert(13, prefix(3, different));
    idr.insert(7, prefix(0, ENCODER.to_vec()));
    let survey: VvcLayerSurvey = idr.iter().map(VvcNalUnit::header).collect();
    let group = physical(idr.clone()).unwrap();
    for (index, layer, original) in [(0, 0u8, 7), (1, 3u8, 14)] {
        let layer = VvcLayerId::try_from(layer).unwrap();
        let u = group.text_description_updates(layer).next().unwrap();
        assert_eq!((u.nal, u.rbsp_offset), (original, 2));
        let plan = survey
            .select(
                &group,
                Some(VvcOperatingPoint::try_new(index, 0).unwrap()),
                None,
            )
            .unwrap();
        let mut reader = plan.assembler().unwrap();
        for (nal, tag) in plan.extract_au(group.units().to_vec()).unwrap() {
            assert!(reader.push(nal, tag).unwrap().is_none());
        }
        let au = reader.finish_access_unit().unwrap().unwrap();
        let update = au.text_description_updates().next().unwrap();
        assert_eq!(update.signal, u.signal);
        assert_eq!(au.units()[update.nal].1.original(), &original);
    }
    // The same earlier declaration can also target the second layer.
    idr[7] = prefix(0, nested(ENCODER));
    assert_eq!(physical(idr).err(), Some(14));
}
