use std::sync::Arc;

use super::*;
use crate::{
    decode::tiles::{Cdef, Edges, Leaf, Restoration, Transform},
    headers::{
        self, FilmGrain,
        tests::{KEY, coded, context, sequence},
    },
    seq::Av1BitDepth,
};

fn frame_header(w: usize, h: usize) -> FrameHeader {
    let mut header = *coded(KEY, context(&sequence()));
    header.width = w;
    header.upscaled_width = w;
    header.height = h;
    header.mi_cols = w.div_ceil(8) * 2;
    header.mi_rows = h.div_ceil(8) * 2;
    header
}

fn tile(header: &FrameHeader) -> Tile {
    Tile {
        bounds: headers::Tile {
            index: 0,
            row: 0,
            col: 0,
            mi_row_start: 0,
            mi_row_end: header.mi_rows,
            mi_col_start: 0,
            mi_col_end: header.mi_cols,
            range: 0..1,
        },
        group: 0,
        blocks: Vec::new(),
        transforms: Vec::new(),
        levels: Vec::new(),
        restoration: Vec::new(),
        cdef: Vec::new(),
    }
}

#[test]
fn deblock_uses_transform_edges_and_avoids_skipped_interiors() {
    let mut h = frame_header(16, 8);
    h.loop_filter.delta_enabled = false;
    h.loop_filter.level = [24, 0, 0, 0];
    let mut t = tile(&h);
    let mut frame = Frame::new(16, 8, sequence().color_config).unwrap();
    for y in 0..8 {
        for x in 0..16 {
            frame.planes[0].set(x, y, if x < 8 { 96 } else { 104 });
        }
    }
    t.blocks.push(Leaf {
        width: 16,
        height: 8,
        transforms: 0..2,
        ..Leaf::default()
    });
    for x in [0, 8] {
        t.transforms.push(Transform {
            plane: 0,
            x,
            y: 0,
            width: 8,
            height: 8,
            size: 1,
            kind: None,
            eob: 0,
            levels: 0..0,
            edges: Edges::default(),
        });
    }
    let (filtered, stages) = apply(
        &sequence(),
        &h,
        std::slice::from_ref(&t),
        frame.clone(),
        true,
        &mut || false,
    )
    .unwrap();
    assert!(Arc::ptr_eq(stages.deblocked.as_ref().unwrap(), &filtered));
    assert!(stages.enhanced.is_none() && stages.upscaled.is_none());
    for line in filtered.planes[0].rows() {
        assert_eq!(&line[4..12], &[96, 97, 98, 99, 101, 102, 103, 104]);
    }
    t.blocks[0].skip = true;
    t.blocks[0].ref_frame = [1, -1];
    let (skipped, stages) =
        apply(&sequence(), &h, &[t], frame.clone(), false, &mut || false).unwrap();
    assert_eq!(skipped.planes[0].samples(), frame.planes[0].samples());
    assert!(stages.deblocked.is_none());
}

#[test]
fn cdef_filters_only_non_skipped_blocks_and_keeps_the_source_immutable() {
    let mut h = frame_header(8, 8);
    h.cdef = headers::Cdef {
        damping: 3,
        ..headers::Cdef::default()
    };
    h.cdef.y_sec_strength[0] = 4;
    let mut t = tile(&h);
    t.blocks.push(Leaf {
        width: 8,
        height: 8,
        ..Leaf::default()
    });
    t.cdef.push(Cdef {
        x: 0,
        y: 0,
        index: 0,
    });
    let mut source = Frame::new(8, 8, sequence().color_config).unwrap();
    source.planes[0].data.fill(128);
    source.planes[0].set(3, 3, 132);
    let filtered = cdef::run(&h, std::slice::from_ref(&t), &source, &mut || false)
        .unwrap()
        .unwrap();
    assert_eq!(source.planes[0].at(3, 3), 132);
    assert_eq!(filtered.planes[0].at(3, 3), 130);
    assert_eq!(filtered.planes[0].at(4, 3), 128);
    t.blocks[0].skip = true;
    assert!(
        cdef::run(&h, &[t], &source, &mut || false)
            .unwrap()
            .is_none()
    );
}

#[test]
fn superres_uses_native_phase_and_accounts_for_padded_columns_at_the_right_edge() {
    let mut h = frame_header(85, 96);
    h.upscaled_width = 128;
    h.superres_denom = 12;
    let mut frame = Frame::new(85, 96, sequence().color_config).unwrap();
    for (plane, p) in frame.planes.iter_mut().enumerate() {
        let scale = Upscale::new(&h, u32::from(plane != 0));
        for x in 0..=scale.last as usize {
            p.set(x, 0, (2 * x) as u16);
        }
        let width = if plane == 0 { 128 } else { 64 };
        for x in 0..width {
            let c = scale.coded(x);
            assert!(scale.edge(c) <= x && x < scale.edge(c + 1));
            let (_, _, taps) = scale.kernel(x);
            assert_eq!(taps.iter().sum::<i32>(), 128);
        }
    }
    let scale = Upscale::new(&h, 0);
    assert_eq!(scale.last, 87);
    assert_eq!(scale.kernel(0).0, -1);
    assert_eq!(scale.kernel(0).1, 53);
    assert_eq!((scale.kernel(127).0, scale.kernel(127).1), (84, 11));
    let (out, stages) = apply(&sequence(), &h, &[], frame, true, &mut || false).unwrap();
    assert!(Arc::ptr_eq(&out, stages.upscaled.as_ref().unwrap()));
    assert_eq!(out.width, 128);
    assert_eq!(
        [0, 1, 64, 126, 127].map(|x| out.planes[0].at(x, 0)),
        [0, 1, 85, 167, 168]
    );
    assert_eq!(
        [0, 1, 32, 62, 63].map(|x| out.planes[1].at(x, 0)),
        [0, 1, 43, 83, 84]
    );
}

#[test]
fn self_guided_restoration_preserves_twelve_bit_intermediates() {
    let mut h = frame_header(8, 8);
    h.restoration.unit_size = [64, 32, 32];
    h.restoration.frame_restoration_type = [2, 0, 0];
    let mut t = tile(&h);
    t.restoration.push(Restoration {
        plane: 0,
        row: 0,
        col: 0,
        kind: 2,
        wiener: [[0; 3]; 2],
        sgr_set: 0,
        sgr_xqd: [0; 2],
    });
    let mut src = Frame::new(
        8,
        8,
        crate::seq::Av1ColorConfig {
            bit_depth: Av1BitDepth::Bit12,
            ..sequence().color_config
        },
    )
    .unwrap();
    src.planes[0].data.fill(3072);
    // A flat neighborhood has slope 1. The Q12 reciprocal products
    // exceed i32::MAX for both radii, before rounding to 783169 / 784125.
    for (weights, expected) in [([0, 0], 3071), ([31, 97], 3073)] {
        t.restoration[0].sgr_xqd = weights;
        let out =
            restoration::run(&h, std::slice::from_ref(&t), &src, &src, &mut || false).unwrap();
        assert!(out.planes[0].rows().flatten().all(|&v| v == expected));
    }
}

#[test]
fn restoration_uses_pre_cdef_rows_only_when_a_kernel_crosses_a_stripe() {
    let mut h = frame_header(8, 64);
    h.restoration.unit_size = [64, 32, 32];
    h.restoration.frame_restoration_type = [1, 0, 0];
    let mut t = tile(&h);
    t.restoration.push(Restoration {
        plane: 0,
        row: 0,
        col: 0,
        kind: 1,
        wiener: [[0; 3], [0, 0, 32]],
        sgr_set: 0,
        sgr_xqd: [0; 2],
    });
    let mut before = Frame::new(
        8,
        64,
        crate::seq::Av1ColorConfig {
            bit_depth: Av1BitDepth::Bit10,
            ..sequence().color_config
        },
    )
    .unwrap();
    let mut after = before.clone();
    before.planes[0].data.fill(80);
    after.planes[0].data.fill(400);
    let filtered =
        restoration::run(&h, std::slice::from_ref(&t), &before, &after, &mut || false).unwrap();
    // The vertical [1,2,1]/4 kernel crosses the first stripe at y=56.
    assert_eq!(
        [0, 54, 55, 56, 57, 63].map(|y| filtered.planes[0].at(2, y)),
        [400, 400, 320, 320, 400, 400]
    );
    h.restoration.frame_restoration_type[0] = 2;
    t.restoration[0].kind = 2;
    t.restoration[0].sgr_xqd = [-32, 31];
    for set in [0, 10, 15] {
        t.restoration[0].sgr_set = set;
        let filtered =
            restoration::run(&h, std::slice::from_ref(&t), &after, &after, &mut || false).unwrap();
        assert!(filtered.planes[0].rows().flatten().all(|&v| v == 400));
    }
}

#[test]
fn seeded_grain_preserves_the_reference_and_matches_both_sides_of_overlaps() {
    let mut h = frame_header(66, 50);
    let mut seq = sequence();
    let model = FilmGrain {
        seed: 0x2244,
        points: [vec![(0, 255)], vec![], vec![]],
        chroma_scaling_from_luma: true,
        grain_scaling: 8,
        ar_coeff_shift: 6,
        ar_coeffs: [vec![], vec![32], vec![0]],
        overlap_flag: true,
        ..FilmGrain::default()
    };
    for (depth, expected) in [
        (
            8,
            [
                [160, 131, 137, 104, 128, 131, 151],
                [107, 123, 141, 155, 135, 94, 121],
                [154, 138, 94, 85, 113, 131, 191],
            ],
        ),
        (
            10,
            [
                [642, 527, 550, 419, 514, 528, 608],
                [431, 492, 564, 626, 543, 376, 483],
                [620, 555, 377, 342, 449, 527, 767],
            ],
        ),
    ] {
        seq.color_config.bit_depth = Av1BitDepth::try_from_u8(depth).unwrap();
        let mut src = Frame::new(66, 50, seq.color_config).unwrap();
        let mid = (1 << (depth - 1)) - 1;
        for p in &mut src.planes {
            p.data.fill(mid);
        }
        let src = Arc::new(src);
        h.grain = Some(model.clone());
        let out = display(&seq, &h, &src, &mut || false).unwrap();
        assert!(!Arc::ptr_eq(&src, &out));
        for (i, p) in out.planes.iter().enumerate() {
            let n = if i == 0 { 32 } else { 16 };
            let selected = [
                (0, 0),
                (n - 1, 0),
                (n, 0),
                (0, n),
                (n, n),
                (n + 1, n + 1),
                (p.width - 1, p.height - 1),
            ];
            assert_eq!(selected.map(|(x, y)| p.at(x, y)), expected[i]);
            assert!(src.planes[i].samples().iter().all(|&v| v == mid));
        }
        h.grain = None;
        assert!(Arc::ptr_eq(
            &src,
            &display(&seq, &h, &src, &mut || false).unwrap()
        ));
    }
}

#[test]
fn cancellation_prevents_filter_or_display_commit() {
    let h = frame_header(66, 50);
    let frame = Frame::new(66, 50, sequence().color_config).unwrap();
    assert!(matches!(
        apply(&sequence(), &h, &[], frame.clone(), true, &mut || true),
        Err(TileError::Cancelled)
    ));
    assert!(matches!(
        display(&sequence(), &h, &Arc::new(frame), &mut || true),
        Err(TileError::Cancelled)
    ));
}
