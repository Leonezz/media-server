use super::*;
use analyzer_playback::{AudioChannels, AudioSharing};

const MONO_MPS: &[u8] = &[0xf9, 0x46, 0x43, 0x62, 0x04, 0x0b, 0x22, 0x40, 0];
const FIRST_MPS: &[u8] = &[
    0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x03, 0x9d,
    0xd9, 0xf0,
];

#[test]
fn downmix_and_parameters_belong_to_both_outputs_across_a_seek() {
    let held = &[0x14, 0x80, 0x17, 0xd1, 0x70, 0x1c, 0, 0, 0, 0, 0, 0x05];
    let session = file(&[(MONO_MPS, &[FIRST_MPS, held])]);
    assert!(
        session
            .track_capabilities(TrackId(0))
            .unwrap()
            .preview_compatible
    );
    let mut d = UsacDecoder::default();
    let first = d.decode_audio(&session, FrameId(1)).unwrap();
    let warm = d.decode_audio(&session, FrameId(2)).unwrap();
    let seek = UsacDecoder::default()
        .decode_audio(&session, FrameId(2))
        .unwrap();
    assert_eq!(warm.samples, seek.samples);
    assert_eq!(first.samples.len(), 4096);
    let base = |id| (session.frame(FrameId(id)).unwrap().payload_range.start * 8) as u64;
    let first = base(1);
    let second = base(2);
    let probe = seek.probe.unwrap();
    assert!(
        probe
            .fields
            .iter()
            .any(|(k, v)| *k == "Core channels" && v == "1")
    );
    assert!(
        probe
            .synthesis
            .as_ref()
            .unwrap()
            .transform
            .contains("MPEG Surround")
    );
    let [controls, downmix, grid, _, _, left, right] = probe.regions.as_slice() else {
        panic!("unexpected output regions")
    };
    for region in [controls, downmix, grid] {
        assert_eq!(region.channels.sharing(), Some(AudioSharing::MpegSurround));
    }
    assert_eq!(controls.sources[0].bits, second + 91..second + 96);
    assert_eq!(controls.sources[1].bits, first + 119..first + 141);
    assert_eq!(downmix.sources[0].bits, second + 1..second + 38);
    assert_eq!(grid.sources[0].bits, second + 38..second + 91);
    assert_eq!(left.sources, right.sources);
    for source in [
        &downmix.sources[0],
        &grid.sources[0],
        &controls.sources[0],
        &controls.sources[1],
    ] {
        assert!(left.sources.contains(source));
    }
    for (i, output) in [left, right].into_iter().enumerate() {
        assert_eq!(output.channels, AudioChannels::Output(i));
        assert!(
            output.series[0]
                .values
                .iter()
                .eq(seek.samples.iter().skip(i).step_by(2))
        );
    }
}

#[test]
fn expansion_preserves_following_lfe_other_pair_and_single_channel() {
    // Explicit order FL, FR, LFE, SL, SR, FC. The first pair consumes
    // one core and the second consumes two. Only the first channel of
    // each pair has SBR, and the residual has no active bands.
    let group = &[
        0xf9, 0x46, 0x03, 0x60, 0x30, 0x02, 0x32, 0x14, 0x46, 0x81, 0x64, 0x48, 0x01, 0x20, 0x59,
        0x22, 0, 0, 0x01, 0x64, 0,
    ];
    let au = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x03,
        0x9d, 0xd9, 0xf5, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x05, 0, 0x04, 0x12, 0x78, 0xdb, 0x4e, 0,
        0x41, 0x27, 0x8d, 0xb4, 0x10, 0, 0x0c, 0x8e, 0x80, 0x2e, 0xca, 0x40, 0x0e, 0x77, 0x67,
        0xc5, 0x20, 0x04, 0x12, 0x78, 0xdb, 0x41, 0, 0, 0xc8, 0xe8, 0x02, 0xec, 0xa4, 0, 0x80,
    ];
    let res = &[0xf9, 0x46, 0x43, 0x62, 0x04, 0x0b, 0x24, 0x40, 0, 0];
    let pair = &[
        0x85, 0, 0x04, 0x12, 0x78, 0xdb, 0x4e, 0, 0x41, 0x27, 0x8d, 0xb4, 0x10, 0, 0x0c, 0x8e,
        0x80, 0x2e, 0xca, 0x40, 0x0e, 0x77, 0x67, 0xc0,
    ];
    let single = &[0xf9, 0x46, 0x23, 0x61, 0, 0x0b, 0x20];
    let center = &[
        0x94, 0x80, 0x10, 0x49, 0xe3, 0x6d, 0x04, 0, 0x03, 0x23, 0xa0, 0x0b, 0xb2, 0x90, 0x02,
    ];
    let mixed = file(&[(group, &[au, au])]);
    let a = file(&[(MONO_MPS, &[FIRST_MPS, FIRST_MPS])]);
    let b = file(&[(res, &[pair, pair])]);
    let c = file(&[(single, &[center, center])]);
    for id in [FrameId(1), FrameId(2)] {
        let get = |s| UsacDecoder::default().decode_audio(s, id).unwrap();
        let result = get(&mixed);
        let (left, right, center) = (get(&a), get(&b), get(&c));
        assert_eq!(result.samples.len(), 6 * 2048);
        for (i, row) in result.samples.as_chunks::<6>().0.iter().enumerate() {
            assert_eq!(row[..2], left.samples[2 * i..2 * i + 2]);
            assert_eq!(row[3..5], right.samples[2 * i..2 * i + 2]);
            assert_eq!(row[5], center.samples[i]);
        }
        let probe = result.probe.unwrap();
        assert!(
            probe
                .regions
                .iter()
                .any(|r| r.channels == AudioChannels::Unmapped && r.label.contains("Residual"))
        );
        let pcm = &probe.regions[probe.regions.len() - 6..];
        assert_eq!(pcm[0].sources, pcm[1].sources);
        assert_eq!(pcm[3].sources, pcm[4].sources);
        assert_eq!(pcm[2].sources.len(), 1);
        assert!(pcm[3].sources.iter().all(|s| !pcm[0].sources.contains(s)
            && !pcm[2].sources.contains(s)
            && !pcm[5].sources.contains(s)));
        let grids: Vec<_> = probe
            .regions
            .iter()
            .filter(|r| r.label.starts_with("SBR · "))
            .collect();
        for (grid, outputs) in grids.iter().zip([[0, 1], [3, 4]]) {
            let AudioChannels::Shared(group) = &grid.channels else {
                panic!()
            };
            assert_eq!(group.outputs(), outputs);
        }
        assert_eq!(grids[2].channels, AudioChannels::Output(5));
    }
}
