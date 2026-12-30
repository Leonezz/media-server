//! Independently packed 2-1-2 AUs. Checkpoints use the same FDK AAC
//! 2.0.3 settings as the other core tests. Indices count both speakers.
use super::*;
use crate::{
    mpeg4_configuration::usac_specific_config::{StereoConfig, TemporalShaping},
    usac_frame::{BandIndices, MpsLimit, SynthesisEntry},
};

const DOWNMIX: &[u8] = &[0x1b, 0x10, 0x20, 0x59, 0x12, 0, 0];
const FIRST_MPS: &[u8] = &[
    0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x03, 0x9d,
    0xd9, 0xf0,
];
const KEEP: &[u8] = &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x1c, 0, 0, 0, 0, 0, 0x05];

#[test]
fn one_core_restores_two_banks_and_carries_the_previous_matrix() {
    let mut measured = decoder(DOWNMIX);
    let mut plain = decoder(DOWNMIX);
    let first = measured.decode(Bytes::from_static(FIRST_MPS)).unwrap();
    assert_eq!(first.pcm, decode(&mut plain, FIRST_MPS));
    assert_eq!(first.channels.len(), 1);
    assert_eq!(first.pcm.len(), 4096);
    assert_eq!(first.sbr.len(), 1);
    assert_eq!(first.sbr[0].bits, 47..119);
    let [pair] = first.spatial.as_slice() else {
        panic!()
    };
    assert_eq!((pair.first_core, pair.first_output, pair.sets), (0, 0, 1));
    assert_eq!(pair.bits, 119..141);
    assert!(pair.previous.is_none());
    for (i, v) in [(2167, -28), (2724, -36), (3437, -163)] {
        check(first.pcm[i], v);
    }
    // An incomplete new CLD must not replace either the retained
    // predictors or the filters used by the following Keep modes.
    assert!(matches!(
        measured.decode_pcm(Bytes::from_static(&FIRST_MPS[..16])),
        Err(DecodeError::Syntax(_))
    ));
    let second = measured.decode(Bytes::from_static(KEEP)).unwrap();
    assert_eq!(second.pcm, decode(&mut plain, KEEP));
    let previous = second.spatial[0].previous.as_ref().unwrap();
    assert_eq!(previous.bits, pair.bits);
    assert_eq!(previous.inputs_back, 1);
    for (i, v) in [(16, -9), (492, 252), (2324, -297), (2991, 1686)] {
        check(second.pcm[i], v);
    }
    measured.reset();
    assert!(matches!(
        measured.decode_pcm(Bytes::from_static(KEEP)),
        Err(DecodeError::MissingHistory { .. })
    ));
    assert_eq!(decode(&mut measured, FIRST_MPS), first.pcm);
}

#[test]
fn residual_with_zero_active_bands_decodes_both_cores_but_only_uses_the_downmix() {
    let cfg = &[0x1b, 0x10, 0x20, 0x59, 0x22, 0, 0];
    let first = &[
        0x85, 0, 0x04, 0x12, 0x78, 0xdb, 0x4e, 0, 0x41, 0x27, 0x8d, 0xb4, 0x10, 0, 0x0c, 0x8e,
        0x80, 0x2e, 0xca, 0x40, 0x0e, 0x77, 0x67, 0xc0,
    ];
    let second = &[
        0x85, 0, 0x04, 0x12, 0x78, 0xdb, 0x4e, 0, 0x41, 0x27, 0x8d, 0xb4, 0x10, 0, 0x0c, 0x8e,
        0x80, 0x2e, 0xca, 0x40, 0x0e, 0x78, 0x67, 0x40,
    ];
    let mut main = decoder(cfg);
    let mut other = decoder(cfg);
    let mut changed = *first;
    // Separate FD windows. Only the second global gain changes.
    changed[6] ^= 2;
    let a = main.decode(Bytes::from_static(first)).unwrap();
    let b = other.decode(Bytes::copy_from_slice(&changed)).unwrap();
    assert_eq!(a.channels.len(), 2);
    assert_ne!(
        fd_evidence(&a.channels[1]).spectrum,
        fd_evidence(&b.channels[1]).spectrum
    );
    assert_eq!(a.pcm, b.pcm);
    assert_eq!(a.sbr.len(), 1);
    assert_eq!(a.sbr[0].bits, 93..165);
    assert_eq!(a.spatial[0].bits, 165..187);
    for (i, v) in [(2167, -17), (3437, -103)] {
        check(a.pcm[i], v);
    }
    let next = decode(&mut main, second);
    assert_eq!(next, decode(&mut other, second));
    for (i, v) in [(16, -9), (2324, 97), (2991, 615)] {
        check(next[i], v);
    }
}

#[test]
fn spatial_mask_disables_ms_without_reading_complex_prediction() {
    // A shared FD window with one active band. Only bits 15..17
    // change between the two streams. No prediction data follows.
    let cfg = &[0x1b, 0x10, 0x20, 0x59, 0x22, 0, 0];
    let plain = &[
        0x88, 0x06, 0x32, 0x02, 0x4f, 0x1b, 0x65, 0x7a, 0xd0, 0x40, 0, 0x32, 0x3a, 0, 0xbb, 0x29,
        0, 0x39, 0xdd, 0x9f, 0,
    ];
    let mut masked = *plain;
    masked[1] |= 1;
    masked[2] |= 0x80;
    let mut a = decoder(cfg);
    let mut b = decoder(cfg);
    for _ in 0..2 {
        let expected = a.decode(Bytes::copy_from_slice(plain)).unwrap();
        let actual = b.decode(Bytes::copy_from_slice(&masked)).unwrap();
        assert_eq!(actual.pcm, expected.pcm);
        assert_eq!(actual.spatial[0].bits, 139..161);
    }
}

#[test]
fn a_short_variable_grid_continues_smoothing_into_the_next_frame() {
    // Five processing bands, decorrelation mode 2. Slots 8 and 24,
    // paired absolute indices, Keep, then All followed by Previous.
    let config: &[u8] = &[0x1b, 0x10, 0x20, 0x59, 0x1c, 0x0a, 0];
    let mut d = decoder(config);
    let packets: &[&[u8]] = &[
        &[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x03,
            0x28, 0xc7, 0xc5, 0x26, 0x87, 0xaf, 0x7f, 0x40, 0xc9, 0xf8, 0x88, 0x5a, 0x4c, 0xc0, 0,
        ],
        &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x1c, 0, 0, 0, 0, 0, 0, 0x50],
        &[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x03,
            0x28, 0xc7, 0xc5, 0x26, 0x87, 0xaf, 0x7f, 0x40, 0xc9, 0xf8, 0x88, 0x5a, 0x4c, 0xc1,
            0x08,
        ],
        &[
            0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x02,
            0x19, 0xd9, 0x9d, 0x80,
        ],
    ];
    let cfg = UsacConfig::decode_exact(config).unwrap();
    let mut edited = UsacFrame::decode_with_exact(packets[0], FrameContext::new(&cfg)).unwrap();
    let FrameElement::Channel { mps: Some(m), .. } = &mut edited.elements[0] else {
        panic!()
    };
    let BandIndices::Values { bands, .. } = &mut m.icc.indices[0] else {
        panic!()
    };
    // The last set is intact, only the first set is out of range.
    bands[0] = i8::MAX;
    assert!(edited.syntax_history(&cfg).is_some());
    assert!(edited.synthesis_history(&cfg).is_none());
    assert_eq!(edited.synthesis_entry(&cfg), Err(SynthesisLimit::Layout));

    let mut pcm = Vec::new();
    for (&au, sets) in packets.iter().zip([2, 1, 2, 1]) {
        let frame = d.decode(Bytes::copy_from_slice(au)).unwrap();
        assert_eq!(frame.spatial[0].sets, sets);
        pcm.extend(frame.pcm);
    }
    for (i, v) in [
        (2167, -144),
        (3437, -479),
        (4588, 17),
        (7087, 1357),
        (9406, 108),
        (12630, 40),
        (13664, 48),
        (13816, 67),
        (15161, 883),
    ] {
        check(pcm[i], v);
    }
}

fn mismatched(cfg: &UsacConfig, frame: &UsacFrame) {
    assert!(frame.syntax_history(cfg).is_none());
    assert!(frame.synthesis_history(cfg).is_none());
    assert_eq!(frame.synthesis_entry(cfg), Err(SynthesisLimit::Layout));
}

#[test]
fn edited_frames_must_still_match_the_spatial_slot() {
    let cfg = UsacConfig::decode_exact(DOWNMIX).unwrap();
    let mut f = UsacFrame::decode_with_exact(FIRST_MPS, FrameContext::new(&cfg)).unwrap();
    let FrameElement::Channel { mps, .. } = &mut f.elements[0] else {
        panic!()
    };
    let parameters = mps.take().unwrap();
    mismatched(&cfg, &f);

    let cfg = UsacConfig::decode_exact(MONO).unwrap();
    let mut f = UsacFrame::decode_with_exact(FIRST, FrameContext::new(&cfg)).unwrap();
    let FrameElement::Channel { mps, .. } = &mut f.elements[0] else {
        panic!()
    };
    *mps = Some(parameters);
    mismatched(&cfg, &f);
}

#[test]
fn incomplete_spatial_indices_cannot_be_promoted_to_synthesis_history() {
    let cfg = UsacConfig::decode_exact(DOWNMIX).unwrap();
    let mut f = UsacFrame::decode_with_exact(FIRST_MPS, FrameContext::new(&cfg)).unwrap();
    assert!(f.synthesis_history(&cfg).is_some());
    let FrameElement::Channel { mps: Some(m), .. } = &mut f.elements[0] else {
        panic!()
    };
    m.icc.indices[0] = BandIndices::MissingReference;
    assert!(f.syntax_history(&cfg).is_some());
    assert!(f.synthesis_history(&cfg).is_none());
    assert_eq!(f.synthesis_entry(&cfg), Ok(SynthesisEntry::Dependent));
}

#[test]
fn unsupported_spatial_configurations_report_the_exact_tool() {
    use StereoConfig::{MonoMps, ResidualMonoSbr, ResidualStereoSbr};
    for (fields, mode, tool) in [
        ([0x22, 0, 4], ResidualMonoSbr, MpsLimit::ResidualBands(1)),
        ([0x22, 0, 2], ResidualMonoSbr, MpsLimit::PseudoLr),
        ([0x32, 0, 0], ResidualStereoSbr, MpsLimit::StereoSbr),
        ([0x22, 1, 0], ResidualMonoSbr, MpsLimit::Phase),
        (
            [0x12, 0x10, 0],
            MonoMps,
            MpsLimit::TemporalShaping(TemporalShaping::Stp),
        ),
        (
            [0x12, 0x20, 0],
            MonoMps,
            MpsLimit::TemporalShaping(TemporalShaping::Ges),
        ),
        (
            [0x12, 0x30, 0],
            MonoMps,
            MpsLimit::TemporalShaping(TemporalShaping::Tsd),
        ),
    ] {
        let mut bytes = DOWNMIX.to_vec();
        bytes[4..].copy_from_slice(&fields);
        let cfg = UsacConfig::decode_exact(&bytes[..]).unwrap();
        let expected = SynthesisLimit::Mps { mode, tool };
        assert_eq!(cfg.check_synthesis(), Err(expected));
        assert!(matches!(Decoder::try_new(&cfg),Err(DecodeError::Limit(limit)) if limit==expected));
        assert!(expected.diagnostic().is_some());
    }
}
