//! Independent LD-MPS sequences. Slot and band outputs cross-checked with
//! FDK-AAC 2.0.3 MODE_212, before gain dequantization or stereo synthesis.
use super::*;
use crate::decode::spatial::{BandIndices, ParameterData, SpatialFrame};

// One fine PCM set with CLD [-13, 7, 15, -11, 9] and ICC 3. Then coarse
// time differences [-1, 1, 0, 2, -1] and +2. Both sets use 23 bands.
const START: &[u8] = &[0x93, 0x39, 0x45, 0x6f, 0x13, 0x19, 0xd8];
const DELTA: &[u8] = &[0x93, 0x1b, 0x2b, 0x19, 0x77, 0x58, 0];
const HOLD: &[u8] = &[0x93, 0x0a, 0];

fn inspect(reader: &RawInspector<'_>, bytes: Bytes) -> SpatialFrame {
    let report = reader.inspect(bytes.clone());
    check_tree(&report.tree, bytes.len());
    let block = report.parsed.unwrap();
    let mut plain = ByteReader::from_bytes(bytes);
    let normal = RawDataBlock::decode_wire_with(&mut plain, reader).unwrap();
    assert_eq!(plain.remaining(), 0);
    assert_eq!(block.extensions, normal.extensions);
    block
        .extensions
        .into_iter()
        .find_map(|e| e.ld_spatial?.spatial_frame)
        .unwrap()
}

fn row(data: &ParameterData, set: usize) -> &[i8] {
    data.indices[set].values().unwrap()
}

#[test]
fn coarse_time_prediction_uses_signed_endpoints_and_only_committed_sets() {
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    let start = inspect(&reader, packet(START));
    assert_eq!(
        row(&start.ott_cld, 0),
        [&[-13; 4][..], &[7; 4], &[15; 5], &[-11; 5], &[9; 5]].concat()
    );
    let cold = reader.inspect(packet(DELTA));
    assert!(cold.parsed.unwrap().needs_spatial_history());
    assert!(
        cold.tree
            .find_by_path("ott_cld.resolved_set[0].missing_reference")
            .is_some()
    );
    assert!(
        cold.tree
            .find_by_path("ott_cld.resolved_set[0].band[0].index")
            .is_none()
    );
    reader.advance(packet(START)).unwrap();
    let next = inspect(&reader, packet(DELTA));
    assert_eq!(
        row(&next.ott_cld, 0),
        [&[-15; 4][..], &[8; 4], &[15; 5], &[-6; 5], &[6; 5]].concat()
    );
    assert_eq!(row(&next.ott_icc, 0), [6; 23]);
    let held = inspect(&reader, packet(HOLD));
    assert_eq!(held.ott_cld.indices, start.ott_cld.indices);
    reader.advance(packet(DELTA)).unwrap();
    let held = inspect(&reader, packet(HOLD));
    assert_eq!(held.ott_cld.indices, next.ott_cld.indices);
    assert_eq!(held.ott_icc.indices, next.ott_icc.indices);
    reader.reset();
    let held = inspect(&reader, packet(HOLD));
    assert_eq!(held.ott_icc.indices, [BandIndices::MissingReference]);
}

#[test]
fn paired_directions_and_implicit_sets_chain_in_slot_order() {
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    reader.advance(packet(START)).unwrap();
    reader.advance(packet(DELTA)).unwrap();
    // CLD has frequency then time. ICC has time then time.
    let pair = packet(&[0x93, 0x5f, 0x64, 0xab, 0xef, 0xdb, 0x4e, 0x80]);
    let two = inspect(&reader, pair.clone());
    for (i, cld, icc) in [(0, 12, 7), (1, 7, 4)] {
        assert_eq!(row(&two.ott_cld, i), [cld; 23]);
        assert_eq!(row(&two.ott_icc, i), [icc; 23]);
    }
    reader.advance(pair).unwrap();
    // The sole possible interpolated set is the left endpoint in LD.
    let held = inspect(&reader, packet(&[0x93, 0x56, 0x7a, 0x20, 0]));
    assert_eq!(row(&held.ott_cld, 0), [7; 23]);
    assert_eq!(row(&held.ott_cld, 1), [5; 23]);
    assert_eq!(row(&held.ott_icc, 0), [4; 23]);
    assert_eq!(row(&held.ott_icc, 1), [0; 23]);
    // Default in the first slot changes the predictor for the second.
    let reset = inspect(&reader, packet(&[0x93, 0x46, 0x6b, 0xe8, 0x80]));
    assert_eq!(row(&reset.ott_cld, 0), [0; 23]);
    assert_eq!(row(&reset.ott_cld, 1), [-5; 23]);
    assert_eq!(row(&reset.ott_icc, 1), [0; 23]);
}

#[test]
fn seven_bands_have_distinct_output_and_prediction_boundaries_without_sbr() {
    // 48 kHz, 512-sample ELD without SBR. Zero time differences change
    // resolution from two groups to seven and back again.
    let config =
        AudioSpecificConfig::parse(&[0xf8, 0xe6, 0x20, 0x24, 0x33, 0xd7, 8, 0, 0]).unwrap();
    let mut reader = RawInspector::try_new(&config).unwrap();
    assert!(reader.needs_ordered_replay());
    let split = [4, 4, 4, -2, -2, -2, -2];
    let full = [4, 4, 4, 4, -2, -2, -2];
    for (data, expected) in [
        (&[0x93, 0x39, 0x66, 0xdc, 0xec][..], split),
        (HOLD, split),
        (&[0x93, 0x18, 0x20, 8], full),
        (&[0x93, 0x19, 0x21, 0], split),
        (&[0x93, 0x18, 0x20, 8], full),
    ] {
        let bytes = Bytes::from([&[0xa0, 0x14, 0x0a][..], data].concat());
        let frame = inspect(&reader, bytes.clone());
        assert_eq!(row(&frame.ott_cld, 0), expected);
        assert_eq!(row(&frame.ott_icc, 0), [3; 7]);
        reader.advance(bytes).unwrap();
    }
}

#[test]
fn missing_predictors_do_not_cross_independent_frames_fragments_or_absent_payloads() {
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    reader.advance(packet(START)).unwrap();
    // An independent Keep lacks CLD but has an absolute ICC. Its missing
    // smoothing suffix does not destroy the complete ICC vector.
    let first = Bytes::from_static(FIRST);
    let candidate = reader.inspect(first.clone()).parsed.unwrap();
    assert!(!candidate.needs_spatial_history());
    reader.advance(first).unwrap();
    let held = inspect(&reader, packet(HOLD));
    assert_eq!(held.ott_cld.indices, [BandIndices::MissingReference]);
    assert_eq!(row(&held.ott_icc, 0), [3; 23]);
    for gap in [&[][..], &[0x92, 0, 0], &[0x97, 0, 0], &[0x93, 0x2a, 0]] {
        reader.advance(packet(START)).unwrap();
        reader.advance(packet(gap)).unwrap();
        let held = inspect(&reader, packet(HOLD));
        assert_eq!(held.ott_cld.indices, [BandIndices::MissingReference]);
        assert_eq!(held.ott_icc.indices, [BandIndices::MissingReference]);
    }
}

#[test]
fn a_failed_vector_or_following_extension_cannot_commit_predictors() {
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    reader.advance(packet(START)).unwrap();
    for (tail, value) in [
        (&[0x93, 0x19, 0xae, 0xa0][..], -16),
        (&[0x93, 0x19, 0x05, 0x3c, 0xd0, 0], 16),
    ] {
        let bytes = packet(tail);
        let report = reader.inspect(bytes.clone());
        let plain = reader.advance(bytes).unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        assert!(
            matches!(plain,DecodeError::Invalid{field:"groups",bit:92,value:v} if v==value),
            "{plain}"
        );
        let group = report.tree.find_by_path("ott_cld.groups[0]").unwrap();
        assert_eq!(group.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].span, group.span);
    }
    // The completed candidate would update both histories. Invalid fill
    // in the same AAC raw block rolls the entire submission back.
    let failed = packet(&[DELTA, &[0x11]].concat());
    assert!(reader.advance(failed).is_err());
    let held = inspect(&reader, packet(HOLD));
    assert_eq!(row(&held.ott_cld, 0)[0], -13);
    assert_eq!(row(&held.ott_icc, 0)[0], 3);
}

#[test]
fn gain_prediction_is_independent_of_the_ott_level_difference() {
    let mut cfg = ASC.to_vec();
    cfg[9] |= 0x40;
    let asc = AudioSpecificConfig::parse(&cfg).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    reader
        .advance(packet(&[0x93, 0x39, 0xe3, 0x9e, 0x99, 0xd0]))
        .unwrap();
    let next = inspect(&reader, packet(&[0x93, 0x0a, 0x66, 0xb8]));
    assert_eq!(row(&next.ott_cld, 0), [2; 23]);
    assert_eq!(row(&next.ott_icc, 0), [5; 23]);
    assert_eq!(
        row(next.tail.unwrap().arbitrary_downmix.as_ref().unwrap(), 0),
        [-4; 23]
    );
}
