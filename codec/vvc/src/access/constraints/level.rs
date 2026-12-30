//! H.266 V4 Annex A.1 and A.4. Apply level limits to a referenced
//! parameter set, not to a spare SPS/PPS or a borrowed SPS's PTL.
use super::{MAX_TEMPORAL_ID, ProfileMode, VvcPictureParameters, VvcSequenceHeader};
use crate::access::pps::{MAX_SLICES, MAX_TILE_COLS, MAX_TILES};
use codec_h26x::VvcLevelIdc;

const LEVEL_4_SAMPLES: u32 = 2_228_224;

#[derive(Clone, Copy)]
struct Limits {
    samples: u32,
    slices: u32,
    tiles: u32,
    columns: u32,
}

impl Limits {
    // Table A.2. Neither a reserved code nor level 15.5 implies a
    // finite maximum. At 15.5 the decoder also ignores a Main tier bit.
    fn for_level(level: VvcLevelIdc) -> Option<Self> {
        use VvcLevelIdc::*;
        let (samples, slices, tiles, columns) = match level {
            L1 => (36_864, 16, 1, 1),
            L2 => (122_880, 16, 1, 1),
            L2_1 => (245_760, 20, 1, 1),
            L3 => (552_960, 30, 4, 2),
            L3_1 => (983_040, 40, 9, 3),
            L4 | L4_1 => (LEVEL_4_SAMPLES, 75, 25, 5),
            L5 | L5_1 | L5_2 => (8_912_896, 200, 110, 10),
            L6 | L6_1 | L6_2 => (35_651_584, 600, 440, 20),
            L6_3 => (80_216_064, MAX_SLICES, MAX_TILES, MAX_TILE_COLS),
            L15_5 => return None,
        };
        Some(Self {
            samples,
            slices,
            tiles,
            columns,
        })
    }

    // Eq. (1595). Use the maximum luma area, not the current PPS or
    // cropped output. Multiplication is bounded after the area check.
    fn dpb_size(self, area: u64) -> u8 {
        let samples = u64::from(self.samples);
        if 2 * area <= samples {
            16
        } else if 3 * area <= 2 * samples {
            12
        } else {
            8
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Issue {
    Tier,
    Area,
    Axis,
    Subpictures,
    Columns,
    Tiles,
    Width,
    Slices,
    Dpb,
}

impl Issue {
    fn reason(self) -> &'static str {
        match self {
            Self::Tier => "High tier below level 4",
            Self::Area => "PicSizeMaxInSamplesY exceeds MaxLumaPs",
            Self::Axis => "maximum picture dimension exceeds level limit",
            Self::Subpictures => "subpicture count exceeds MaxSlicesPerAu",
            Self::Columns => "NumTileColumns exceeds MaxTileCols",
            Self::Tiles => "NumTilesInPic exceeds MaxTilesPerAu",
            Self::Width => "tile column width exceeds level limit",
            Self::Slices => "rectangular slice count exceeds MaxSlicesPerAu",
            Self::Dpb => "DPB capacity exceeds MaxDpbSize",
        }
    }
}

#[derive(Default)]
struct Partition {
    subpictures: usize,
    columns: u32,
    tiles: u32,
    column_samples: u64,
    slices: usize,
}

impl Partition {
    fn bound(s: &VvcSequenceHeader, pps: Option<&VvcPictureParameters>) -> Self {
        // §§7.4.3.4–5. The physical splitter knows the SPS, but the
        // tile grid and slice layout need a complete PPS binding.
        let mut result = Self {
            subpictures: s.subpictures.as_ref().map_or(1, |p| p.regions.len()),
            ..Self::default()
        };
        if let Some(p) = pps {
            let ctb = 1u32 << (s.prefix.sps_log2_ctu_size_minus5 + 5);
            result.tiles = p.tile_count();
            let width = if let Some(grid) = &p.grid {
                result.columns = grid.columns();
                // A raster-scan tile count is not a slice count.
                result.slices = grid.rectangular_slices().len();
                // §6.5.1 repeats the final explicit column, clipping
                // the last one. None can be wider than this maximum.
                grid.pps_tile_column_width_minus1
                    .iter()
                    .max()
                    .copied()
                    .expect("explicit tile column")
                    + 1
            } else {
                p.prefix.pps_pic_width_in_luma_samples.div_ceil(ctb)
            };
            result.column_samples = u64::from(width) * u64::from(ctb);
        }
        result
    }

    fn check(&self, limits: Limits) -> Option<Issue> {
        // §A.4.1 e) limits the full CTU width including padding.
        // floor(0.5 * sqrt(8m)) = floor(sqrt(2m)).
        if self.subpictures > limits.slices as usize {
            Some(Issue::Subpictures)
        } else if self.columns > limits.columns {
            Some(Issue::Columns)
        } else if self.tiles > limits.tiles {
            Some(Issue::Tiles)
        } else if self.column_samples > (2 * u64::from(limits.samples.max(LEVEL_4_SAMPLES))).isqrt()
        {
            Some(Issue::Width)
        } else if self.slices > limits.slices as usize {
            Some(Issue::Slices)
        } else {
            None
        }
    }
}

const TIDS: usize = MAX_TEMPORAL_ID as usize + 1;

#[derive(Default, PartialEq, Eq)]
pub(super) struct SingleLayer {
    by_tid: [Option<Issue>; TIDS],
    general: [Option<Issue>; TIDS],
    max_tid: u8,
    has_vps: bool,
}

impl SingleLayer {
    pub(super) fn bound(s: &VvcSequenceHeader, pps: Option<&VvcPictureParameters>) -> Self {
        let p = &s.prefix;
        let Some(ptl) = p.profile_tier_level.as_deref() else {
            return Self::default();
        };
        let Some((_, mode)) = ptl.profile() else {
            return Self::default();
        };
        let partition = Partition::bound(s, pps);
        let mut result = Self {
            max_tid: p.sps_max_sublayers_minus1,
            has_vps: p.sps_video_parameter_set_id != 0,
            ..Self::default()
        };
        let width = u64::from(p.sps_pic_width_max_in_luma_samples);
        let height = u64::from(p.sps_pic_height_max_in_luma_samples);
        let area = width * height;
        let axis = width.max(height);
        for tid in 0..=result.max_tid {
            let check = |code: u8| {
                let level = VvcLevelIdc::try_from(code).ok()?;
                let limits = Limits::for_level(level)?;
                if ptl.general_tier_flag && code < u8::from(VvcLevelIdc::L4) {
                    return Some(Issue::Tier);
                }
                if area > u64::from(limits.samples) {
                    return Some(Issue::Area);
                }
                if axis * axis > 8 * u64::from(limits.samples) {
                    return Some(Issue::Axis);
                }
                partition.check(limits).or_else(|| {
                    // §A.4.2 excludes Still Picture profiles. An omitted
                    // DPB row inherits the highest one per §7.4.5.
                    (mode != ProfileMode::Still
                        && s.dpb_for_tid(tid).is_some_and(|d| {
                            d.dpb_max_dec_pic_buffering_minus1 >= limits.dpb_size(area)
                        }))
                    .then_some(Issue::Dpb)
                })
            };
            let id = ptl.level_for_sublayer(tid);
            let problem = check(id);
            result.by_tid[usize::from(tid)] = problem;
            result.general[usize::from(tid)] = if id == ptl.general_level_idc {
                problem
            } else {
                check(ptl.general_level_idc)
            };
        }
        result
    }

    pub(super) fn witnessed(&self, tid: u8) -> Option<&'static str> {
        if tid > self.max_tid {
            return None;
        }
        let first = usize::from(tid);
        let issue = self.by_tid[first]?;
        // With an applicable VPS this single-layer OLS has a VCL at
        // exactly tIdTarget (§C.6). Without one, a raw header does not
        // say whether Htid was supplied externally. Only report a
        // violation here if every possible choice proves it.
        if !self.has_vps {
            let range = first..=usize::from(self.max_tid);
            if self.by_tid[range.clone()]
                .iter()
                .chain(&self.general[range])
                .any(|&v| v != Some(issue))
            {
                return None;
            }
        }
        Some(issue.reason())
    }

    pub(super) fn selected(&self, htid: u8, external: bool) -> Option<&'static str> {
        // §A.1. Without a VPS, an OPI selects the DPB row but does
        // not replace the general level with a sublayer level.
        let levels = if external {
            &self.by_tid
        } else {
            &self.general
        };
        levels
            .get(usize::from(htid))
            .copied()
            .flatten()
            .map(Issue::reason)
    }
}

#[test]
fn table_a2_separates_tiles_slices_subpictures_and_width() {
    let limits = Limits::for_level(VvcLevelIdc::L3).unwrap();
    let mut partition = Partition {
        subpictures: 30,
        columns: 2,
        tiles: 4,
        slices: 30,
        column_samples: 2080,
    };
    assert!(partition.check(limits).is_none());
    partition.tiles += 1;
    assert!(partition.check(limits) == Some(Issue::Tiles));
    partition.tiles -= 1;
    partition.slices += 1;
    assert!(partition.check(limits) == Some(Issue::Slices));
    partition.slices -= 1;
    partition.subpictures += 1;
    assert!(partition.check(limits) == Some(Issue::Subpictures));
    partition.subpictures -= 1;
    partition.column_samples += 32;
    assert!(partition.check(limits) == Some(Issue::Width));
    assert!(
        partition
            .check(Limits::for_level(VvcLevelIdc::L5).unwrap())
            .is_none()
    );
}
