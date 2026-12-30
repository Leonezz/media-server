//! AV2 Annex A.2 and A.4. Levels 2.0–8.3 have tabulated limits. Code
//! 31 explicitly removes level-based constraints. Reservations supply no
//! decoder capability, even though they remain valid syntax.

use super::{Av2Level, Av2Profile, Av2SequenceHeader, Av2TileGrid, Av2TileInfo};
use crate::{msdo::Av2Msdo, obu::Av2ObuType};
use std::num::NonZeroU8;

/// Are both code points assigned? Configurable and Maximum Parameters
/// are defined, although neither supplies a fixed row of numeric limits.
pub const fn defined_av2_limits(profile: Av2Profile, level: Av2Level) -> bool {
    !matches!(profile, Av2Profile::Reserved(_)) && !matches!(level, Av2Level::Reserved(_))
}

/// Table A.2. The factor in thousandths retains the specified 1.667 value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2ProfileFactors {
    pub profile_scaling_factor: u8,
    pub pic_size_profile_factor: u8,
    pub bitrate_profile_factor_milli: u16,
}

impl Av2Profile {
    /// Configurable needs the particular configuration to derive its factors.
    pub const fn factors(self) -> Option<Av2ProfileFactors> {
        let (profile_scaling_factor, pic_size_profile_factor, bitrate_profile_factor_milli) =
            match self {
                Self::Main420Ip0 | Self::Main420Ip1 | Self::Main420Ip2 => (0, 15, 1_000),
                Self::Main422Ip1 => (1, 20, 1_667),
                Self::Main444Ip1 => (2, 30, 2_500),
                Self::Configurable | Self::Reserved(_) => return None,
            };
        Some(Av2ProfileFactors {
            profile_scaling_factor,
            pic_size_profile_factor,
            bitrate_profile_factor_milli,
        })
    }
}

/// Table A.9 after selecting a tier. MaxBitrate is in bits per second
/// before applying the decoder model's profile factor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2TierLimits {
    pub max_bitrate: u64,
    pub min_comp_basis: u8,
    pub max_frame_headers_per_sec: u16,
    /// Maximum tile width and area in luma samples after §9.2 scaling.
    pub max_tile_width: u32,
    pub max_tile_area: u32,
}

impl Av2TierLimits {
    // §9.2 stores scaling factors in quarters. Each table entry is a
    // power of two after division by four.
    const fn new(
        level: Av2Level,
        high: bool,
        kbps: u64,
        min_comp_basis: u8,
        header_rate: u16,
    ) -> Self {
        const MAX_TILE_WIDTH: u32 = 4096;
        const MAX_TILE_AREA: u32 = 4096 * 2304;
        let at_least_7 = level.as_u8() >= Av2Level::Level70.as_u8();
        let at_least_8 = level.as_u8() >= Av2Level::Level80.as_u8();
        let shift = (high && at_least_7) as u32 + at_least_8 as u32;
        Self {
            max_bitrate: kbps * 1_000,
            min_comp_basis,
            max_frame_headers_per_sec: if high { 3 * header_rate } else { header_rate },
            max_tile_width: MAX_TILE_WIDTH << shift,
            max_tile_area: MAX_TILE_AREA << (shift + at_least_7 as u32),
        }
    }

    /// Static Annex A.4 bounds on one tile, including the right edge exception.
    pub const fn allows_tile(self, width: u32, height: u32, rightmost: bool) -> bool {
        const MIN_INNER_WIDTH: u32 = 64;
        width != 0
            && height != 0
            && (rightmost || width >= MIN_INNER_WIDTH)
            && width <= self.max_tile_width
            && (width as u64) * (height as u64) <= self.max_tile_area as u64
    }

    /// Annex E.3 BitRate in bits per second, for a fixed profile.
    pub fn decoder_bitrate(self, profile: Av2Profile) -> Option<u64> {
        let factor = profile.factors()?.bitrate_profile_factor_milli;
        Some(self.max_bitrate.checked_mul(u64::from(factor))? / 1_000)
    }
}

/// Tables A.8 and A.9. Dimensions and sample rates refer to luma samples,
/// before cropping. The two dimension limits are equal in every row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2LevelLimits {
    pub max_pic_size: u32,
    pub max_dimension: u32,
    pub max_display_rate: u64,
    pub max_decode_rate: u64,
    pub max_header_rate: u16,
    pub max_tiles: u16,
    pub max_tile_cols: u16,
    pub main: Av2TierLimits,
    pub high: Option<Av2TierLimits>,
}

impl Av2LevelLimits {
    /// Static picture bounds apply to the actual FrameWidth and FrameHeight.
    pub const fn allows_picture(self, width: u32, height: u32) -> bool {
        const MIN_DIMENSION: u32 = 16;
        width >= MIN_DIMENSION
            && height >= MIN_DIMENSION
            && width <= self.max_dimension
            && height <= self.max_dimension
            && (width as u64) * (height as u64) <= self.max_pic_size as u64
    }

    /// Static grid bounds. Per-tile dimensions are separate constraints.
    pub const fn allows_tile_grid(self, columns: u16, rows: u16) -> bool {
        columns != 0
            && rows != 0
            && columns <= self.max_tile_cols
            && (columns as u32) * (rows as u32) <= self.max_tiles as u32
    }

    /// Select the signalled tier. High tier is absent below level 4.0.
    pub const fn tier(self, high: bool) -> Option<Av2TierLimits> {
        if high { self.high } else { Some(self.main) }
    }

    /// Annex A.4 MaxLevelRefFrames. In contrast to the picture bounds,
    /// this calculation uses the sequence's maximum dimensions. Reserve a
    /// slot for an intermediate reconstruction only when A.4 requires it.
    pub fn max_reference_frames(
        self,
        sequence: &Av2SequenceHeader,
        reserve_intermediate: bool,
    ) -> u8 {
        reference_limit(self.max_pic_size, sequence, reserve_intermediate)
    }

    pub(crate) fn allows_frame(
        self,
        high: bool,
        sequence: &Av2SequenceHeader,
        reserve_intermediate: bool,
        coded: Option<(u32, u32)>,
        tiles: Option<Av2TileGeometry>,
    ) -> bool {
        let Some(tier) = self.tier(high) else {
            return false;
        };
        (sequence.prefix.still_picture
            || sequence.reference_slots()
                <= self.max_reference_frames(sequence, reserve_intermediate))
            && coded.is_none_or(|(w, h)| self.allows_picture(w, h))
            && tiles.is_none_or(|t| {
                self.allows_tile_grid(t.grid.columns(), t.grid.rows())
                // Every column meets every row, so the two largest spans
                // intersect in the tile with the largest area.
                && tier.allows_tile(t.max_width, t.max_height, true)
                && t.min_inner_width.is_none_or(|w| tier.allows_tile(w, t.max_height, false))
            })
    }
}

fn reference_limit(
    max_pic_size: u32,
    sequence: &Av2SequenceHeader,
    reserve_intermediate: bool,
) -> u8 {
    const BASE_SLOTS: u64 = 8;
    let explicit = sequence
        .sequence_inter_config
        .num_ref_frames_minus_1
        .is_some();
    let area = u64::from(sequence.prefix.max_frame_width())
        * u64::from(sequence.prefix.max_frame_height());
    let capacity = BASE_SLOTS * u64::from(max_pic_size) / area;
    capacity
        .saturating_sub(u64::from(reserve_intermediate))
        .min(BASE_SLOTS << u32::from(explicit)) as u8
}

/// Actual luma-sample extents of a tile grid, resolved once per coded frame.
/// Internal boundaries exclude the outer picture edges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2TileGeometry {
    pub grid: Av2TileGrid,
    pub max_width: u32,
    pub max_height: u32,
    /// Smallest non-rightmost column, absent for a single column.
    pub min_inner_width: Option<u32>,
}

impl Av2TileGeometry {
    pub(crate) fn from_info(
        tiles: &Av2TileInfo,
        seq: &Av2SequenceHeader,
        size: (u32, u32),
        kind: Av2ObuType,
        intra: bool,
    ) -> Option<Self> {
        // §5.18.4: 4 * MiCols and 4 * MiRows round up to a multiple of 8.
        fn spans(starts: impl Iterator<Item = u32>, pixels: u32) -> Option<(u32, Option<u32>)> {
            let mut start = 0;
            let mut max = 0;
            let mut min = None;
            for end in starts {
                let extent = end.checked_sub(start).filter(|&n| n != 0)?;
                min = Some(min.map_or(extent, |m: u32| m.min(extent)));
                max = max.max(extent);
                start = end;
            }
            let last = pixels
                .next_multiple_of(8)
                .checked_sub(start)
                .filter(|&n| n != 0)?;
            Some((max.max(last), min))
        }
        let (columns, rows) = tiles.tile_starts(seq, size, kind, intra);
        let (max_width, min_inner_width) = spans(columns, size.0)?;
        let (max_height, _) = spans(rows, size.1)?;
        Some(Self {
            grid: tiles.grid(),
            max_width,
            max_height,
            min_inner_width,
        })
    }
}

const fn row(
    level: Av2Level,
    (max_pic_size, max_dimension): (u32, u32),
    (max_display_rate, max_decode_rate, max_header_rate): (u64, u64, u16),
    (main_kbps, min_comp_basis): (u64, u8),
    high_kbps: Option<u64>,
    (max_tiles, max_tile_cols): (u16, u16),
) -> Av2LevelLimits {
    // All defined high tiers use HighCR = 4 and three times MaxHeaderRate.
    const HIGH_CR: u8 = 4;
    Av2LevelLimits {
        max_pic_size,
        max_dimension,
        max_display_rate,
        max_decode_rate,
        max_header_rate,
        max_tiles,
        max_tile_cols,
        main: Av2TierLimits::new(level, false, main_kbps, min_comp_basis, max_header_rate),
        high: match high_kbps {
            Some(rate) => Some(Av2TierLimits::new(
                level,
                true,
                rate,
                HIGH_CR,
                max_header_rate,
            )),
            None => None,
        },
    }
}

impl Av2Level {
    /// §5.4.1 and Table A.9. Reserved indices still carry the tier bit.
    pub const fn allows_high_tier(self) -> bool {
        self.as_u8() >= Self::Level40.as_u8()
    }

    /// Numeric limits for a defined, restricted level. Use
    /// [`defined_av2_limits`] to distinguish reservations from level 31.
    pub const fn limits(self) -> Option<Av2LevelLimits> {
        use Av2Level::*;
        // (samples, side), (display/s, decode/s, headers/s), (main kbit/s, CR), high kbit/s, (tiles, columns)
        #[rustfmt::skip]
        let limits = match self {
            Level20 => row(self, (    147_456,    640), (     4_423_680,      5_529_600, 150), (  1_500, 2),            None, (  8,  4)),
            Level21 => row(self, (    278_784,    880), (     8_363_520,     10_454_400, 150), (  3_000, 2),            None, (  8,  4)),
            Level30 => row(self, (    665_856,  1_360), (    19_975_680,     24_969_600, 150), (  6_000, 2),            None, ( 16,  6)),
            Level31 => row(self, (  1_065_024,  1_720), (    31_950_720,     39_938_400, 150), ( 10_000, 2),            None, ( 16,  6)),
            Level40 => row(self, (  2_359_296,  2_560), (    70_778_880,     77_856_768, 300), ( 12_000, 4),    Some(30_000), ( 32,  8)),
            Level41 => row(self, (  2_359_296,  2_560), (   141_557_760,    155_713_536, 300), ( 20_000, 4),    Some(50_000), ( 32,  8)),
            Level50 => row(self, (  8_912_896,  4_975), (   267_386_880,    273_715_200, 300), ( 30_000, 6),   Some(100_000), ( 64,  8)),
            Level51 => row(self, (  8_912_896,  4_975), (   534_773_760,    547_430_400, 300), ( 40_000, 8),   Some(160_000), ( 64,  8)),
            Level52 => row(self, (  8_912_896,  4_975), ( 1_069_547_520,  1_094_860_800, 300), ( 60_000, 8),   Some(240_000), ( 64,  8)),
            Level53 => row(self, (  8_912_896,  4_975), ( 1_069_547_520,  1_176_502_272, 300), ( 60_000, 8),   Some(240_000), ( 64,  8)),
            Level60 => row(self, ( 35_651_584,  9_951), ( 1_069_547_520,  1_176_502_272, 300), ( 60_000, 8),   Some(240_000), (128, 16)),
            Level61 => row(self, ( 35_651_584,  9_951), ( 2_139_095_040,  2_189_721_600, 300), (100_000, 8),   Some(480_000), (128, 16)),
            Level62 => row(self, ( 35_651_584,  9_951), ( 4_278_190_080,  4_379_443_200, 300), (160_000, 8),   Some(800_000), (128, 16)),
            Level63 => row(self, ( 35_651_584,  9_951), ( 4_278_190_080,  4_706_009_088, 300), (160_000, 8),   Some(800_000), (128, 16)),
            Level70 => row(self, (142_606_336, 19_902), ( 4_278_190_080,  4_706_009_088, 960), (160_000, 8),   Some(800_000), (256, 32)),
            Level71 => row(self, (142_606_336, 19_902), ( 8_556_380_160,  8_758_886_400, 960), (200_000, 8),   Some(960_000), (256, 32)),
            Level72 => row(self, (142_606_336, 19_902), (17_112_760_320, 17_517_772_800, 960), (320_000, 8), Some(1_600_000), (256, 32)),
            Level73 => row(self, (142_606_336, 19_902), (17_112_760_320, 18_824_036_352, 960), (320_000, 8), Some(1_600_000), (256, 32)),
            Level80 => row(self, (530_841_600, 38_400), (17_112_760_320, 18_824_036_352, 960), (320_000, 8), Some(1_600_000), (512, 64)),
            Level81 => row(self, (530_841_600, 38_400), (34_225_520_640, 34_910_031_052, 960), (400_000, 8), Some(1_920_000), (512, 64)),
            Level82 => row(self, (530_841_600, 38_400), (68_451_041_280, 69_820_062_105, 960), (640_000, 8), Some(3_200_000), (512, 64)),
            Level83 => row(self, (530_841_600, 38_400), (68_451_041_280, 75_296_145_408, 960), (640_000, 8), Some(3_200_000), (512, 64)),
            Reserved(_) | MaximumParameters => return None,
        };
        Some(limits)
    }
}

/// Exact substream rate after the Annex A.4 allocation. Division by
/// ScaleFactorX may yield a fraction even for integer aggregate rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2ScaledRate {
    pub numerator: u64,
    pub denominator: NonZeroU8,
}

/// Annex A.4 substream allocation before intersection with the sequence's
/// own limits. Rates are luma samples/s or bits/s, as in Tables A.8–A.9.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2SubstreamLimits {
    pub max_width: u32,
    pub max_height: u32,
    pub max_display_rate: Av2ScaledRate,
    pub max_decode_rate: Av2ScaledRate,
    pub max_header_rate: u16,
    pub max_bitrate: Av2ScaledRate,
    pub min_comp_basis: u8,
    pub max_tiles: u16,
    pub max_tile_cols: u16,
}

impl Av2Msdo {
    /// Look up the signalled xlayer ID, not its position in sub_streams.
    /// No allocation is tabulated for levels below 4.0, reserved indices
    /// or Maximum Parameters.
    pub fn substream_limits(&self, xlayer_id: u8) -> Option<Av2SubstreamLimits> {
        use Av2Level::*;
        let index = self
            .sub_streams
            .iter()
            .position(|s| s.sub_xlayer_id == xlayer_id)?;
        let level = self.multistream_level_idx;
        // Table order is MaxVSizeX, MaxHSizeX, MaxTileColsX, with one
        // column group per ScaleFactorX (1.5, 4, 9). MaxHeaderRateX is 132.
        #[rustfmt::skip]
        let allocations = match level {
            Level40 | Level41 => [(1_600, 896, 7), (960, 576, 4), (640, 384, 3)],
            Level50 | Level51 | Level52 | Level53 => [(2_560, 1_472, 7), (1_920, 1_088, 4), (1_280, 768, 3)],
            Level60 | Level61 | Level62 | Level63 => [(5_120, 2_280, 13), (3_840, 2_176, 8), (2_560, 1_472, 5)],
            Level70 | Level71 | Level72 | Level73 => [(10_240, 5_760, 26), (7_680, 4_320, 16), (5_120, 2_880, 11)],
            Level80 | Level81 | Level82 | Level83 => [(20_480, 11_520, 52), (15_360, 8_640, 32), (10_240, 5_760, 21)],
            Level20 | Level21 | Level30 | Level31 | Reserved(_) | MaximumParameters => return None,
        };
        let large = self.multistream_large_picture_idc.map(usize::from);
        if large.is_some_and(|i| i >= self.sub_streams.len()) {
            return None;
        }
        let ((max_height, max_width, max_tile_cols), numerator, denominator) = match large {
            Some(i) if index == i => (allocations[0], 2u16, 3u8),
            None => (allocations[1], 1, 4),
            Some(_) => (allocations[2], 1, 9),
        };
        let limits = level.limits()?;
        let tier = limits.tier(self.multistream_tier)?;
        let scale = |value| Av2ScaledRate {
            numerator: value * u64::from(numerator),
            denominator: NonZeroU8::new(denominator).expect("nonzero allocation divisor"),
        };
        Some(Av2SubstreamLimits {
            max_width,
            max_height,
            max_tile_cols,
            max_header_rate: 132,
            max_display_rate: scale(limits.max_display_rate),
            max_decode_rate: scale(limits.max_decode_rate),
            max_bitrate: scale(tier.max_bitrate),
            min_comp_basis: tier.min_comp_basis,
            // NumTiles is integral, so comparison with the floor is exact.
            max_tiles: limits.max_tiles * numerator / u16::from(denominator),
        })
    }
}

impl Av2SubstreamLimits {
    pub(crate) fn allows_frame(
        self,
        sequence: &Av2SequenceHeader,
        reserve_intermediate: bool,
        coded: Option<(u32, u32)>,
        grid: Option<Av2TileGrid>,
    ) -> bool {
        // Each static upper bound must pass both its native level check
        // and this resource allocation, equivalent to taking their minimum.
        let area = self.max_width * self.max_height;
        (sequence.prefix.still_picture
            || sequence.reference_slots() <= reference_limit(area, sequence, reserve_intermediate))
            && coded.is_none_or(|(w, h)| w <= self.max_width && h <= self.max_height)
            && grid.is_none_or(|g| {
                g.tile_count() <= self.max_tiles && g.columns() <= self.max_tile_cols
            })
    }
}
