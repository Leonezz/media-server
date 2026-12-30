//! H.266 V4 Annex A.1 and A.4. Apply level limits to a referenced
//! parameter set, not to a spare SPS/PPS or a borrowed SPS's PTL.
use super::{MAX_TEMPORAL_ID, ProfileMode, VvcPictureParameters, VvcSequenceHeader};
use crate::{
    VvcCodecError, VvcCodecResult, VvcNaluHeader, VvcProfileTierLevel,
    access::{
        VvcConfig, VvcCpbSchedule, VvcDpbParameters, VvcGeneralTimingHrd, VvcHrdSublayer,
        VvcVideoParameters, layers,
        pps::{MAX_SLICES, MAX_TILE_COLS, MAX_TILES},
    },
};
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
    // Table A.2. At level 15.5 there is no finite maximum, and the
    // decoder ignores a Main tier bit.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Issue {
    Tier,
    Area,
    Axis,
    Subpictures,
    Columns,
    Tiles,
    Width,
    Slices,
    Partition,
    Aggregate,
    Dpb,
    VclRate,
    NalRate,
    VclCpb,
    NalCpb,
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
            Self::Partition => "picture partition exceeds VPS OLS level limits",
            Self::Aggregate => "aggregate AU partition exceeds VPS OLS level limits",
            Self::Dpb => "DPB capacity exceeds MaxDpbSize",
            Self::VclRate => "VCL HRD BitRate exceeds BrVclFactor * MaxBR",
            Self::NalRate => "NAL HRD BitRate exceeds BrNalFactor * MaxBR",
            Self::VclCpb => "VCL HRD CpbSize exceeds CpbVclFactor * MaxCPB",
            Self::NalCpb => "NAL HRD CpbSize exceeds CpbNalFactor * MaxCPB",
        }
    }
}

#[derive(Default)]
pub(super) struct Partition {
    subpictures: usize,
    columns: u32,
    tiles: u32,
    column_samples: u64,
    slices: usize,
}

impl Partition {
    pub(super) fn bound(s: &VvcSequenceHeader, pps: Option<&VvcPictureParameters>) -> Self {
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

    pub(super) fn minimum(&self) -> Option<VvcLevelIdc> {
        minimum(|limits| self.check(limits).is_none())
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

// Reduce monotonic geometry and partition bounds to a single byte.
// None also meets level 1. Levels with identical limits need one test.
fn minimum(accepts: impl Fn(Limits) -> bool) -> Option<VvcLevelIdc> {
    use VvcLevelIdc::*;
    [L1, L2, L2_1, L3, L3_1, L4, L5, L6, L6_3, L15_5]
        .into_iter()
        .find(|&level| Limits::for_level(level).is_none_or(&accepts))
        .filter(|&level| level != L1)
}

/// A.4 limits are monotone. Keep two one-byte lower bounds per OLS
/// even if the DCI has not arrived yet. Combine the DPB row with its
/// own picture dimensions *before* accumulating requirements, or a
/// larger picture and another layer's longer DPB could cause a false
/// conflict. Still-picture alternatives do not test DPB capacity.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(super) struct Shape {
    layout: Option<VvcLevelIdc>,
    video: Option<VvcLevelIdc>,
}

impl Shape {
    pub(super) fn grid(layout: Option<VvcLevelIdc>) -> Self {
        Self {
            layout,
            video: None,
        }
    }

    pub(super) fn union(self, other: Self) -> Self {
        Self {
            layout: self.layout.max(other.layout),
            video: self.video.max(other.video),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::access) struct Required {
    pub(super) shape: Shape,
    pub(super) hrd: Hrd,
}

// Table A.4 gives a 10:11 VCL:NAL factor ratio for *both* the
// rate and size of every profile, including the High tier multiplier.
// Round the observed minima up to these units. All finite bounds are
// exact multiples, and even the largest rate ceiling in these units
// (2 * 800 * 1_600_000) is below u32::MAX, so saturation still fails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Hrd {
    rate: u32,
    size: u32,
}

const VCL_UNIT: u64 = 10;
const NAL_UNIT: u64 = 11;

impl Hrd {
    fn units(value: u64, divisor: u64) -> u32 {
        value.div_ceil(divisor).try_into().unwrap_or(u32::MAX)
    }

    fn limits(ptl: &VvcProfileTierLevel, level: VvcLevelIdc) -> Option<Self> {
        let bounds = ptl.hrd_bounds(level).ok()?;
        let vcl = bounds.vcl;
        let nal = bounds.nal;
        debug_assert_eq!(
            vcl.bit_rate.map(|n| n * NAL_UNIT),
            nal.bit_rate.map(|n| n * VCL_UNIT)
        );
        debug_assert_eq!(vcl.cpb_size_bits * NAL_UNIT, nal.cpb_size_bits * VCL_UNIT);
        Some(Self {
            rate: vcl.bit_rate.map_or(u32::MAX, |n| Self::units(n, VCL_UNIT)),
            size: Self::units(vcl.cpb_size_bits, VCL_UNIT),
        })
    }

    pub(super) fn union(self, other: Self) -> Self {
        Self {
            rate: self.rate.max(other.rate),
            size: self.size.max(other.size),
        }
    }
}

pub(super) enum Capability {
    Unknown,
    InvalidTier,
    Known {
        level: VvcLevelIdc,
        mode: ProfileMode,
        hrd: Hrd,
    },
}

impl Capability {
    pub(super) fn bound(ptl: &VvcProfileTierLevel) -> Self {
        let (Some((_, mode)), Some(level)) = (
            ptl.profile(),
            ceiling(ptl.general_level_idc, ptl.general_tier_flag),
        ) else {
            return Self::Unknown;
        };
        if invalid_tier(level, ptl.general_tier_flag) {
            Self::InvalidTier
        } else if let Some(hrd) = Hrd::limits(ptl, level) {
            Self::Known { level, mode, hrd }
        } else {
            Self::Unknown
        }
    }

    // §7.4.3.1 requires a complete PTL alternative for this OLS.
    // Compare witnessed requirements, not two advertised maxima.
    pub(super) fn covers(&self, shape: Shape, required: Hrd) -> bool {
        match *self {
            Self::Unknown => true,
            Self::InvalidTier => false,
            Self::Known { level, mode, hrd } => {
                shape.layout <= Some(level)
                    && (mode == ProfileMode::Still || shape.video <= Some(level))
                    && required.rate <= hrd.rate
                    && required.size <= hrd.size
            }
        }
    }
}

// §A.2 gives intermediate capabilities only between two levels
// defined for the same tier. The next finite level is an upper bound
// for the monotone A.4 limits checked here, never a replacement for
// the received code. No interpolation, and no bound from level 15.5.
fn ceiling(code: u8, high: bool) -> Option<VvcLevelIdc> {
    use VvcLevelIdc::{L1, L4, L6_3};
    if let Ok(known) = VvcLevelIdc::try_from(code) {
        // Preserve explicit tier violations for invalid_tier().
        return Some(known);
    }
    let first = if high { L4 } else { L1 };
    if code < u8::from(first) || code >= u8::from(L6_3) {
        return None;
    }
    (code + 1..=u8::from(L6_3)).find_map(|id| VvcLevelIdc::try_from(id).ok())
}

fn invalid_tier(level: VvcLevelIdc, high: bool) -> bool {
    high && level < VvcLevelIdc::L4
}

#[derive(Clone, Copy)]
struct Geometry {
    area: u64,
    axis: u64,
}

impl Geometry {
    fn new(width: u32, height: u32) -> Self {
        let (w, h) = (u64::from(width), u64::from(height));
        Self {
            area: w * h,
            axis: w.max(h),
        }
    }

    fn dimensions(self, limits: Limits) -> Option<Issue> {
        if self.area > u64::from(limits.samples) {
            Some(Issue::Area)
        } else if self.axis * self.axis > 8 * u64::from(limits.samples) {
            Some(Issue::Axis)
        } else {
            None
        }
    }

    fn exceeds_dpb(self, limits: Limits, dpb: Option<&VvcDpbParameters>) -> bool {
        dpb.is_some_and(|d| d.dpb_max_dec_pic_buffering_minus1 >= limits.dpb_size(self.area))
    }

    fn required(self, dpb: Option<&VvcDpbParameters>) -> Shape {
        Shape {
            layout: minimum(|limits| self.dimensions(limits).is_none()),
            video: minimum(|limits| {
                self.dimensions(limits).is_none() && !self.exceeds_dpb(limits, dpb)
            }),
        }
    }

    fn check(
        self,
        level: VvcLevelIdc,
        high: bool,
        mode: ProfileMode,
        dpb: Option<&VvcDpbParameters>,
        partition: &Partition,
    ) -> Option<Issue> {
        let limits = Limits::for_level(level)?;
        if invalid_tier(level, high) {
            return Some(Issue::Tier);
        }
        self.dimensions(limits)
            .or_else(|| partition.check(limits))
            .or_else(|| {
                // §A.4.2 excludes Still Picture profiles. An omitted
                // DPB row inherits the highest one per §7.4.5.
                (mode != ProfileMode::Still && self.exceeds_dpb(limits, dpb)).then_some(Issue::Dpb)
            })
    }
}

/// §§A.4.2 c/i, C.1 and C.2.3. With a non-low-delay schedule,
/// AU 0 is removed at its nominal time, for both AU and DU operation.
/// In a single-layer OLS its maximum sample count is the SPS canvas.
/// Return the first excess slice, or the first VCL for a PPS grid issue.
pub(in crate::access) fn initial_partition_issue(
    config: &VvcConfig,
    htid: u8,
    external_htid: bool,
    slices: usize,
) -> Option<(usize, &'static str)> {
    let sps = config.sequence();
    let p = &sps.prefix;
    let ptl = p.profile_tier_level.as_deref()?;
    if !config.is_independent_layer() || ptl.profile()?.1 == ProfileMode::Still {
        return None;
    }
    let hrd = sps.timing_hrd.as_ref()?;
    let row = VvcHrdSublayer::for_tid(&hrd.sublayers, p.sps_max_sublayers_minus1, htid)?;
    if row.low_delay_hrd_flag == Some(true)
        || (row.nal_schedules.is_empty() && row.vcl_schedules.is_empty())
    {
        return None;
    }
    // This quotient is not monotone across levels. Unlike a fixed upper
    // limit it cannot be tested using a ceiling for a reserved level.
    let code = if config.vps().is_some() || external_htid {
        ptl.level_for_sublayer(htid)
    } else {
        ptl.general_level_idc
    };
    let limits = Limits::for_level(VvcLevelIdc::try_from(code).ok()?)?;
    let max = u64::from(limits.samples);
    let area = Geometry::new(
        p.sps_pic_width_max_in_luma_samples,
        p.sps_pic_height_max_in_luma_samples,
    )
    .area;
    let allowed = |count: u32| (u64::from(count) * area.min(max) / max).max(1) as usize;
    if config.picture().tile_count() as usize > allowed(limits.tiles) {
        return Some((0, "tile count exceeds the initial HRD AU limit"));
    }
    let limit = allowed(limits.slices);
    (slices > limit).then_some((limit, "slice count exceeds the initial HRD AU limit"))
}

// §C.1 steps 4 and 6 select the applicable OLS and test both AU
// and (when signalled) DU operation. No clock or in-band BP is needed
// to check the signalled schedule extrema.
#[derive(Default)]
struct Schedules {
    vcl: [Hrd; 2],
    nal: [Hrd; 2],
}

impl Schedules {
    fn new(general: &VvcGeneralTimingHrd, row: &VvcHrdSublayer) -> Self {
        // §7.4.6.3 already checked increasing rates and non-increasing
        // sizes. §A.4.1 f/g and §A.4.2 e/f each require at least one
        // qualifying index. They need not be the same schedule.
        let extrema = |schedules: &[VvcCpbSchedule], unit| {
            let (Some(first), Some(last)) = (schedules.first(), schedules.last()) else {
                return [Hrd::default(); 2];
            };
            [
                (first.au_limits(general), last.au_limits(general)),
                (first.du_limits(general), last.du_limits(general)),
            ]
            .map(|(low_rate, small_cpb)| Hrd {
                rate: low_rate.map_or(0, |(r, _)| Hrd::units(r, unit)),
                size: small_cpb.map_or(0, |(_, s)| Hrd::units(s, unit)),
            })
        };
        Self {
            vcl: extrema(&row.vcl_schedules, VCL_UNIT),
            nal: extrema(&row.nal_schedules, NAL_UNIT),
        }
    }

    fn required(&self) -> Hrd {
        self.vcl[0]
            .union(self.vcl[1])
            .union(self.nal[0])
            .union(self.nal[1])
    }

    fn issue(&self, ptl: &VvcProfileTierLevel, level: VvcLevelIdc) -> Option<Issue> {
        let limits = Hrd::limits(ptl, level)?;
        for (rows, rate, size) in [
            (self.vcl, Issue::VclRate, Issue::VclCpb),
            (self.nal, Issue::NalRate, Issue::NalCpb),
        ] {
            for row in rows {
                if row.size > limits.size {
                    return Some(size);
                }
                if row.rate > limits.rate {
                    return Some(rate);
                }
            }
        }
        None
    }
}

const TIDS: usize = MAX_TEMPORAL_ID as usize + 1;

#[derive(Default, PartialEq, Eq)]
pub(super) struct SingleLayer {
    by_tid: [Option<Issue>; TIDS],
    shape: [Shape; TIDS],
    hrd: [Hrd; TIDS],
    general: [Option<Issue>; TIDS],
    max_tid: u8,
    has_vps: bool,
}

impl SingleLayer {
    pub(super) fn bound(s: &VvcSequenceHeader, partition: &Partition) -> Self {
        let p = &s.prefix;
        let known = p
            .profile_tier_level
            .as_deref()
            .and_then(|ptl| ptl.profile().map(|(_, mode)| (ptl, mode)));
        let mut result = Self {
            max_tid: p.sps_max_sublayers_minus1,
            has_vps: p.sps_video_parameter_set_id != 0,
            ..Self::default()
        };
        let size = Geometry::new(
            p.sps_pic_width_max_in_luma_samples,
            p.sps_pic_height_max_in_luma_samples,
        );
        for tid in 0..=result.max_tid {
            let dpb = s.dpb_for_tid(tid);
            let schedules = s.timing_hrd.as_ref().and_then(|hrd| {
                let row = VvcHrdSublayer::for_tid(&hrd.sublayers, result.max_tid, tid)?;
                Some(Schedules::new(&hrd.general, row))
            });
            result.shape[usize::from(tid)] = size.required(dpb);
            if let Some(schedules) = &schedules {
                result.hrd[usize::from(tid)] = schedules.required();
            }
            let Some((ptl, mode)) = known else {
                continue;
            };
            let check = |code: u8| {
                let level = ceiling(code, ptl.general_tier_flag)?;
                size.check(level, ptl.general_tier_flag, mode, dpb, partition)
                    .or_else(|| schedules.as_ref()?.issue(ptl, level))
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

    pub(super) fn required(&self, tid: u8) -> Required {
        // A DCI PTL has only a general level. §C.1 tests each OP
        // witnessed by a retained VCL at opTid, including the inferred
        // single-layer VPS of §7.4.3.4.
        let i = usize::from(tid);
        if i >= TIDS {
            return Required::default();
        }
        Required {
            shape: self.shape[i],
            hrd: self.hrd[i],
        }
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

/// One census for the whole CVS. C.6 step 4 always keeps an IRAP or
/// zero-recovery GDR, even for a layer with no ordinary sublayers.
#[derive(Clone, Default)]
pub(in crate::access) struct Witness {
    ordinary: [u64; TIDS],
    refresh: [u64; TIDS],
}

impl Witness {
    pub(super) fn observe(&mut self, header: VvcNaluHeader, immediate: bool) -> bool {
        let layers = if immediate {
            &mut self.refresh
        } else {
            &mut self.ordinary
        };
        let row = &mut layers[usize::from(header.temporal_id())];
        let bit = layers::bit(header.nuh_layer_id);
        let fresh = *row & bit == 0;
        *row |= bit;
        fresh
    }
}

/// One tally per OLS for this AU, plus the strictest witnessed
/// requirements at each retained TID across the CVS.
#[derive(Clone, Default)]
pub(in crate::access) struct Grids {
    by_tid: [Shape; TIDS],
    au: AuGrid,
}

#[derive(Clone, Default)]
struct AuGrid {
    last_layer: Option<crate::VvcLayerId>,
    tiles: u32,
    slices: u32,
}

impl Grids {
    pub(super) fn begin_au(&mut self) {
        self.au = AuGrid::default();
    }

    // The caller only skips a run up to the next level boundary.
    pub(super) fn add_skipped(&mut self, count: u32) {
        self.au.slices += count;
    }

    pub(super) fn observe(
        &mut self,
        h: VvcNaluHeader,
        first_tiles: Option<u32>,
        level: Option<VvcLevelIdc>,
    ) -> (bool, u32) {
        // §7.4.2.2: all VCL in the AU share a TemporalId. Count only
        // slices retained for this OLS. Even if the first slice did
        // not survive C.6, each retained PU needs at least one tile.
        let au = &mut self.au;
        if au.last_layer != Some(h.nuh_layer_id) {
            au.last_layer = Some(h.nuh_layer_id);
            au.tiles += first_tiles.unwrap_or(1);
        }
        au.slices += 1;
        // §A.4.2 c/d and i/j cap the whole AU even when the other
        // term of Min() cannot be evaluated without removal times.
        let video = minimum(|l| au.tiles <= l.tiles && au.slices <= l.slices);
        let room = Limits::for_level(video.unwrap_or(VvcLevelIdc::L1))
            .map_or(u32::MAX, |l| l.slices - au.slices);
        let slot = &mut self.by_tid[usize::from(h.temporal_id())];
        let next = slot.union(Shape {
            layout: level,
            video,
        });
        let changed = *slot != next;
        *slot = next;
        (changed, room)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::access) struct VpsLevels([Row; TIDS]);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Row {
    signalled: Option<Result<(VvcLevelIdc, ProfileMode), Issue>>,
    shape: Shape,
    hrd: Hrd,
}

impl VpsLevels {
    // §A.4.1. Only a multi-layer OLS takes its maximum picture
    // dimensions and DPB rows from the VPS. Cache no picture grids here.
    pub(in crate::access) fn bound(video: &VvcVideoParameters, index: usize) -> Self {
        let ols = &video.output_layer_sets[index];
        let Some(d) = ols.dpb else {
            return Self::default();
        };
        let Some(ptl) = video.profiles.get(usize::from(ols.vps_ols_ptl_idx)) else {
            return Self::default();
        };
        let p = &ptl.profile_tier_level;
        let profile = p.profile();
        let table = video
            .dpb_parameters
            .get(usize::from(d.vps_ols_dpb_params_idx));
        let size = Geometry::new(d.vps_ols_dpb_pic_width, d.vps_ols_dpb_pic_height);
        let hrd = ols
            .vps_ols_timing_hrd_idx
            .and_then(|idx| video.timing_parameters.get(usize::from(idx)));
        Self(std::array::from_fn(|i| {
            if i > usize::from(ptl.vps_ptl_max_tid) {
                return Row::default();
            }
            let dpb =
                table.and_then(|v| v.sublayers.get(if v.sublayers.len() == 1 { 0 } else { i }));
            let schedules = hrd.and_then(|table| {
                let row =
                    VvcHrdSublayer::for_tid(&table.sublayers, table.vps_hrd_max_tid, i as u8)?;
                Some(Schedules::new(video.general_timing_hrd.as_ref()?, row))
            });
            let signalled = profile.and_then(|(_, mode)| {
                let level = ceiling(p.level_for_sublayer(i as u8), p.general_tier_flag)?;
                let problem = size
                    .check(level, p.general_tier_flag, mode, dpb, &Partition::default())
                    .or_else(|| schedules.as_ref()?.issue(p, level));
                Some(problem.map_or(Ok((level, mode)), Err))
            });
            Row {
                signalled,
                shape: size.required(dpb),
                hrd: schedules
                    .as_ref()
                    .map(Schedules::required)
                    .unwrap_or_default(),
            }
        }))
    }

    pub(in crate::access) fn check(
        &self,
        vcl: &Witness,
        layers: u64,
        ordinary: &[u64; TIDS],
        grids: &Grids,
    ) -> VvcCodecResult<Required> {
        let mut required = Required::default();
        let mut seen = 0;
        let mut minimum = Shape::default();
        for (i, keep) in ordinary.iter().enumerate() {
            let retained = (vcl.ordinary[i] & keep) | (vcl.refresh[i] & layers);
            seen |= retained;
            minimum = minimum.union(grids.by_tid[i]);
            // §C.6 requires both an actual picture at tIdTarget and
            // a retained picture from every layer at or below it.
            if retained == 0 || seen != layers {
                continue;
            }
            let row = self.0[i];
            if let Some(result) = row.signalled {
                let (level, mode) =
                    result.map_err(|issue| VvcCodecError::picture(issue.reason()))?;
                if minimum.layout > Some(level) {
                    return Err(VvcCodecError::picture(Issue::Partition.reason()));
                }
                if mode != ProfileMode::Still && minimum.video > Some(level) {
                    return Err(VvcCodecError::picture(Issue::Aggregate.reason()));
                }
            }
            required.shape = required.shape.union(row.shape).union(minimum);
            required.hrd = required.hrd.union(row.hrd);
        }
        Ok(required)
    }
}
