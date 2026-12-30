//! H.266 V4 Annex A.1 and A.4. Apply level limits to a referenced
//! parameter set, not to a spare SPS/PPS or a borrowed SPS's PTL.
use super::{MAX_TEMPORAL_ID, ProfileFormat, ProfileMode, VvcPictureParameters, VvcSequenceHeader};
use crate::{
    VvcCodecError, VvcCodecResult, VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcProfileTierLevel,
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
    samples_per_second: u64,
    slices: u32,
    tiles: u32,
    columns: u32,
}

impl Limits {
    // Tables A.2 and A.3. Level 6.3 exceeds u32 samples per second.
    // Level 15.5 has no finite maximum.
    fn for_level(level: VvcLevelIdc) -> Option<Self> {
        use VvcLevelIdc::*;
        let (samples, slices, tiles, columns, samples_per_second) = match level {
            L1 => (36_864, 16, 1, 1, 552_960),
            L2 => (122_880, 16, 1, 1, 3_686_400),
            L2_1 => (245_760, 20, 1, 1, 7_372_800),
            L3 => (552_960, 30, 4, 2, 16_588_800),
            L3_1 => (983_040, 40, 9, 3, 33_177_600),
            L4 => (LEVEL_4_SAMPLES, 75, 25, 5, 66_846_720),
            L4_1 => (LEVEL_4_SAMPLES, 75, 25, 5, 133_693_440),
            L5 => (8_912_896, 200, 110, 10, 267_386_880),
            L5_1 => (8_912_896, 200, 110, 10, 534_773_760),
            L5_2 => (8_912_896, 200, 110, 10, 1_069_547_520),
            L6 => (35_651_584, 600, 440, 20, 1_069_547_520),
            L6_1 => (35_651_584, 600, 440, 20, 2_139_095_040),
            L6_2 => (35_651_584, 600, 440, 20, 4_278_190_080),
            L6_3 => (
                80_216_064,
                MAX_SLICES,
                MAX_TILES,
                MAX_TILE_COLS,
                4_812_963_840,
            ),
            L15_5 => return None,
        };
        Some(Self {
            samples,
            slices,
            tiles,
            columns,
            samples_per_second,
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

// §C.1 step 4. The Type II test covers the Type I NAL set as well
// when both apply: §A.4.2 g/h use the same limit and, outside low delay,
// actual and nominal removal coincide for either schedule.
pub(in crate::access) struct AuByteLimit {
    bytes: u128,
    nal_hrd: bool,
}

// §C.1. Both the HSS and MinCr use the same Type I selection.
// Type II framing belongs to the HSS only, never to MinCr.
pub(in crate::access) fn nal_bytes(nal: &VvcNalUnit, nal_hrd: bool) -> usize {
    let kind = nal.header().nal_unit_type;
    if !nal.must_discard()
        && (nal_hrd || kind.is_vcl() || matches!(kind, VvcNaluType::PhNut | VvcNaluType::FdNut))
    {
        nal.encoded_len()
    } else {
        0
    }
}

impl AuByteLimit {
    pub(in crate::access) fn type_i(bytes: u64) -> Self {
        Self {
            bytes: bytes.into(),
            nal_hrd: false,
        }
    }

    /// First retained NAL crossing the limit, in physical AU order. Include
    /// the header and emulation prevention, never Annex B or transport framing.
    pub(in crate::access) fn excess<T>(self, units: &[(VvcNalUnit, T)]) -> Option<usize> {
        first_excess(
            self.bytes,
            units.iter().map(|(nal, _)| nal_bytes(nal, self.nal_hrd)),
        )
    }
}

pub(in crate::access) fn first_excess(
    mut remaining: u128,
    mut lengths: impl Iterator<Item = usize>,
) -> Option<usize> {
    lengths.position(|len| {
        let Some(left) = remaining.checked_sub(len as u128) else {
            return true;
        };
        remaining = left;
        false
    })
}

// Min(Max(1, count * n / d), count). Clamp before multiplying. All
// denominators are at most MaxLumaPs * time_scale, so u128 suffices.
fn partition_limit(count: u32, n: u128, d: u128) -> usize {
    (u128::from(count) * n.min(d) / d).max(1) as usize
}

// Only scalar constraints survive in the clock, never a previous SPS or AU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::access) struct RemovalRate {
    level: VvcLevelIdc,
    high: bool,
    area: u32,
    format: ProfileFormat,
    nal_hrd: bool,
}

// Extra time between nominal and actual removal of AU 0, in seconds.
#[derive(Clone, Copy)]
pub(in crate::access) struct InitialDelay {
    n: u128,
    d: u128,
}
impl InitialDelay {
    pub(in crate::access) const ZERO: Self = Self { n: 0, d: 1 };
    pub(in crate::access) fn new(late: u64, units: u32, scale: u32) -> Self {
        Self {
            n: u128::from(late) * u128::from(units),
            d: u128::from(scale),
        }
    }
}

enum Spacing {
    Samples,
    Frequency,
}

impl RemovalRate {
    // §A.4.2 a and b. The earlier AU sets the area and sample rate
    // in removal and output order respectively. FrVal has no AU
    // index. At a tier change require a violation under both tiers.
    fn spacing(self, next: Self, n: u128, d: u128) -> Option<Spacing> {
        if n * u128::from(self.limits().samples_per_second) < d * u128::from(self.area) {
            Some(Spacing::Samples)
        } else if n * self.max_hz().max(next.max_hz()) < d {
            Some(Spacing::Frequency)
        } else {
            None
        }
    }

    pub(in crate::access) fn output_issue(
        self,
        next: Self,
        ticks: u64,
        units: u32,
        scale: u32,
    ) -> Option<&'static str> {
        let d = u128::from(scale);
        let n = (u128::from(ticks) * u128::from(units)).min(d);
        Some(match self.spacing(next, n, d)? {
            Spacing::Samples => "VVC output interval violates MaxLumaSr",
            Spacing::Frequency => "VVC output interval violates FrVal",
        })
    }
    // §A.4.2 quotients are not monotone across levels. Unlike a fixed
    // upper limit they cannot use a reserved level's ceiling.
    pub(in crate::access) fn bind(
        config: &VvcConfig,
        htid: u8,
        external_htid: bool,
    ) -> Option<Self> {
        let sps = config.sequence();
        let p = &sps.prefix;
        let ptl = p.profile_tier_level.as_deref()?;
        let (format, mode) = ptl.profile()?;
        if !config.is_independent_layer() || mode == ProfileMode::Still {
            return None;
        }
        let hrd = sps.timing_hrd.as_ref()?;
        let row = VvcHrdSublayer::for_tid(&hrd.sublayers, p.sps_max_sublayers_minus1, htid)?;
        if row.schedule_count() == 0 {
            return None;
        }
        let code = if config.vps().is_some() || external_htid {
            ptl.level_for_sublayer(htid)
        } else {
            ptl.general_level_idc
        };
        let level = VvcLevelIdc::try_from(code).ok()?;
        Limits::for_level(level)?;
        let area = Geometry::new(
            p.sps_pic_width_max_in_luma_samples,
            p.sps_pic_height_max_in_luma_samples,
        )
        .area;
        Some(Self {
            level,
            high: ptl.general_tier_flag,
            area: area.try_into().ok()?,
            format,
            nal_hrd: !row.nal_schedules.is_empty(),
        })
    }

    fn max_hz(self) -> u128 {
        if self.high { 960 } else { 300 }
    }

    // Tables A.3 and A.4. Combine FormatCapabilityFactor / MinCrScaleFactor
    // exactly and take the floor only once, at the byte boundary.
    fn byte_limit(self, samples: u128, divisor: u128) -> AuByteLimit {
        use VvcLevelIdc::*;
        let base = match self.level {
            L1 | L2 | L2_1 | L3 | L3_1 => 2,
            L4 | L4_1 => 4,
            _ if self.high => 4,
            L5 => 6,
            L5_1 | L5_2 | L6 | L6_1 | L6_2 | L6_3 => 8,
            L15_5 => unreachable!("finite level"),
        };
        let (num, den) = match self.format {
            ProfileFormat::Main10 | ProfileFormat::Main12 => (15, 8),
            ProfileFormat::Main10_444 | ProfileFormat::Main12_444 => (5, 1),
            ProfileFormat::Main16_444 => (8, 1),
        };
        let factor = num * u128::from(self.format.hbr_factor(self.high));
        // Even the largest divisor * den * base is below 2^38. A
        // saturated numerator still admits every representable AU.
        AuByteLimit {
            bytes: samples.saturating_mul(factor) / (divisor * den * base),
            nal_hrd: self.nal_hrd,
        }
    }

    // §A.4.2 g. Keep the arrival correction as a fraction through MinCr.
    // On saturation the limit already exceeds any representable AU.
    pub(in crate::access) fn initial_bytes(self, delay: InitialDelay) -> AuByteLimit {
        let hz = self.max_hz();
        let sr = u128::from(self.limits().samples_per_second);
        let base = (u128::from(self.area) * hz).max(sr) * delay.d;
        self.byte_limit(
            base.saturating_add(delay.n.saturating_mul(sr * hz)),
            hz * delay.d,
        )
    }

    // §A.4.2 h. Unlike the slice and tile bounds this one keeps growing
    // after a second. The tick product fits u96, before multiplying by R.
    pub(in crate::access) fn interval_bytes(
        self,
        ticks: u64,
        num_units_in_tick: u32,
        time_scale: u32,
    ) -> AuByteLimit {
        let elapsed = u128::from(ticks) * u128::from(num_units_in_tick);
        self.byte_limit(
            elapsed.saturating_mul(u128::from(self.limits().samples_per_second)),
            u128::from(time_scale),
        )
    }

    fn limits(self) -> Limits {
        Limits::for_level(self.level).expect("finite level")
    }

    /// §§A.4.2 c/i, C.1 and C.2.3. Both partition limits saturate
    /// within one second. The first term is common to slices and tiles.
    pub(in crate::access) fn initial_partition_issue(
        self,
        delay: InitialDelay,
        tiles: u32,
        slices: usize,
    ) -> Option<(usize, &'static str)> {
        let limits = self.limits();
        let samples = u128::from(limits.samples);
        let allowed = |count, rate| {
            partition_limit(
                count,
                u128::from(self.area) * delay.d + delay.n.min(delay.d) * rate,
                samples * delay.d,
            )
        };
        if tiles as usize > allowed(limits.tiles, 120 * samples) {
            return Some((0, "tile count exceeds the initial HRD AU limit"));
        }
        let limit = allowed(limits.slices, u128::from(limits.samples_per_second));
        (slices > limit).then_some((limit, "slice count exceeds the initial HRD AU limit"))
    }

    /// §A.4.2 a uses nominal removal minus the previous actual removal.
    /// For d/j both endpoints are actual removals.
    pub(in crate::access) fn check_interval(
        self,
        previous: Self,
        (nominal, actual): (u64, u64),
        num_units_in_tick: u32,
        time_scale: u32,
        tiles: u32,
        slices: usize,
    ) -> VvcCodecResult<()> {
        let d = u128::from(time_scale);
        // At a second or more all rates saturate, even at level 1.
        let elapsed = |ticks: u64| (u128::from(ticks) * u128::from(num_units_in_tick)).min(d);
        if let Some(issue) = previous.spacing(self, elapsed(nominal), d) {
            return Err(VvcCodecError::picture(match issue {
                Spacing::Samples => "VVC removal interval violates MaxLumaSr",
                Spacing::Frequency => "VVC removal interval violates FrVal",
            }));
        }
        let n = elapsed(actual);
        let limits = self.limits();
        let max_slices = partition_limit(
            limits.slices,
            n * u128::from(limits.samples_per_second),
            d * u128::from(limits.samples),
        );
        if slices > max_slices {
            return Err(VvcCodecError::picture(
                "slice count exceeds the HRD removal interval limit",
            ));
        }
        if tiles as usize > partition_limit(limits.tiles, n * 120, d) {
            return Err(VvcCodecError::picture(
                "tile count exceeds the HRD removal interval limit",
            ));
        }
        Ok(())
    }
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
fn removal_bounds_keep_table_a3_precision_through_full_width_delays() {
    let full = RemovalRate {
        level: VvcLevelIdc::L6_3,
        high: true,
        area: 80_216_064,
        format: ProfileFormat::Main10,
        nal_hrd: true,
    };
    assert_eq!(full.limits().samples_per_second, 4_812_963_840);
    for ticks in [1_u64 << 8, 1 << 16, 1 << 32, u64::MAX] {
        if let Ok(scale) = u32::try_from(u128::from(ticks) * 60) {
            full.check_interval(full, (ticks, ticks), 1, scale, 990, 1000)
                .unwrap();
            assert!(
                full.check_interval(full, (ticks, ticks), 1, scale + 1, 1, 1)
                    .is_err()
            );
        }
        full.check_interval(full, (ticks, ticks), u32::MAX, u32::MAX, 990, 1000)
            .unwrap();
    }
    // 960 Hz at High tier. Floor(1000×60/960) slices and
    // floor(990×120/960) tiles, with no rounding up at either limit.
    let small = RemovalRate { area: 4096, ..full };
    let late = InitialDelay::new(1, 1, 960);
    assert_eq!(small.initial_partition_issue(late, 123, 62), None);
    assert_eq!(small.initial_partition_issue(late, 123, 63).unwrap().0, 62);
    assert_eq!(small.initial_partition_issue(late, 124, 62).unwrap().0, 0);
    small
        .check_interval(small, (1, 2), 1, 960, 247, 125)
        .unwrap();
    assert!(
        small
            .check_interval(small, (0, 2), 1, 960, 247, 125)
            .is_err()
    );
    small
        .check_interval(small, (1, 1), 1, 960, 123, 62)
        .unwrap();
    for (scale, tiles, slices) in [(961, 1, 1), (960, 123, 63), (960, 124, 62)] {
        assert!(
            small
                .check_interval(small, (1, 1), 1, scale, tiles, slices)
                .is_err()
        );
    }
    let main = RemovalRate {
        high: false,
        ..small
    };
    small.check_interval(main, (1, 1), 1, 960, 1, 1).unwrap();
    assert!(main.check_interval(small, (1, 1), 1, 961, 1, 1).is_err());
}

#[test]
fn min_cr_combines_profile_tier_level_and_the_exact_removal_interval() {
    let small = RemovalRate {
        level: VvcLevelIdc::L1,
        high: false,
        area: 32 * 32,
        format: ProfileFormat::Main10,
        nal_hrd: false,
    };
    // MaxLumaSr / 300 dominates 32x32 but not 64x64 at level 1.
    assert_eq!(small.initial_bytes(InitialDelay::ZERO).bytes, 1728);
    assert_eq!(
        small.initial_bytes(InitialDelay::new(1, 1, 600)).bytes,
        2592
    );
    let full = RemovalRate {
        area: 64 * 64,
        ..small
    };
    assert_eq!(full.initial_bytes(InitialDelay::ZERO).bytes, 3840);
    assert_eq!(
        RemovalRate {
            level: VvcLevelIdc::L2,
            ..full
        }
        .initial_bytes(InitialDelay::ZERO)
        .bytes,
        11520
    );
    assert_eq!(small.interval_bytes(1, 225_052, 27_000_000).bytes, 4320);
    assert_eq!(small.interval_bytes(1, 225_053, 27_000_000).bytes, 4321);
    assert_eq!(small.interval_bytes(2, 1, 1).bytes, 1_036_800);
    // At level 4 High, HbrFactor is 2 for Main 12 4:4:4 but 1 for Main 10 4:4:4.
    let high = RemovalRate {
        level: VvcLevelIdc::L4,
        high: true,
        format: ProfileFormat::Main12_444,
        ..full
    };
    assert_eq!(high.initial_bytes(InitialDelay::ZERO).bytes, 174_080);
    assert_eq!(
        RemovalRate {
            format: ProfileFormat::Main10_444,
            ..high
        }
        .initial_bytes(InitialDelay::ZERO)
        .bytes,
        87_040
    );
    let widest = RemovalRate {
        level: VvcLevelIdc::L6_3,
        format: ProfileFormat::Main16_444,
        ..high
    };
    assert!(widest.interval_bytes(u64::MAX, u32::MAX, u32::MAX).bytes > u128::from(u64::MAX));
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
