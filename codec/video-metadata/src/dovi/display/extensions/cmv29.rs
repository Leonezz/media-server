//! CM v2.9 extension block payloads. The shared framing owns lengths,
//! multiplicity, level selection and zero fill.
use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL1_3_5)]
pub struct Level1 {
    #[wire(doc = "Minimum PQ code.")]
    pub min_pq: u16,
    #[wire(doc = "Maximum PQ code.")]
    pub max_pq: u16,
    #[wire(doc = "Average PQ code.")]
    pub avg_pq: u16,
}

impl Level1 {
    pub(super) const BYTES: u32 = 5;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            min_pq: c.u16_bits(f.min_pq, 12)?,
            max_pq: c.u16_bits(f.max_pq, 12)?,
            avg_pq: c.u16_bits(f.avg_pq, 12)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL2_3_5,reference(spec = media_standards::DOVI_LEVEL8_3_5,role = syntax))]
pub struct Trim {
    #[wire(doc = "Trim slope.")]
    pub trim_slope: u16,
    #[wire(doc = "Trim offset.")]
    pub trim_offset: u16,
    #[wire(doc = "Trim power.")]
    pub trim_power: u16,
    #[wire(doc = "Chroma weight.")]
    pub trim_chroma_weight: u16,
    #[wire(doc = "Saturation gain.")]
    pub trim_saturation_gain: u16,
}

impl Trim {
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            trim_slope: c.u16_bits(f.trim_slope, 12)?,
            trim_offset: c.u16_bits(f.trim_offset, 12)?,
            trim_power: c.u16_bits(f.trim_power, 12)?,
            trim_chroma_weight: c.u16_bits(f.trim_chroma_weight, 12)?,
            trim_saturation_gain: c.u16_bits(f.trim_saturation_gain, 12)?,
        })
    }
}

fn weight(c: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<i16> {
    let value = c.signed_bits(field, 13)?;
    if value < -1 {
        return Err(c.field_error(
            field,
            WireCodecError::InvalidData("invalid Dolby Vision level 2 weight"),
        ));
    }
    Ok(value as i16)
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL2_3_5)]
pub struct Level2 {
    #[wire(doc = "Peak PQ code for this trim target.")]
    pub target_max_pq: u16,
    #[wire(doc = "Creative adjustment shared with level 8.")]
    pub trim: Trim,
    #[wire(doc = "Signed weight, including the -1 sentinel.")]
    pub ms_weight: i16,
}

impl Level2 {
    pub(super) const BYTES: u32 = 11;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            target_max_pq: c.u16_bits(f.target_max_pq, 12)?,
            trim: c.scope(f.trim, Trim::read)?,
            ms_weight: weight(c, f.ms_weight)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL4_3_5)]
pub struct Level4 {
    #[wire(doc = "PQ anchor code.")]
    pub anchor_pq: u16,
    #[wire(doc = "Anchor power.")]
    pub anchor_power: u16,
}

impl Level4 {
    pub(super) const BYTES: u32 = 3;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            anchor_pq: c.u16_bits(f.anchor_pq, 12)?,
            anchor_power: c.u16_bits(f.anchor_power, 12)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL5_3_5)]
pub struct Level5 {
    #[wire(doc = "Offset of the left active image edge.")]
    pub active_area_left_offset: u16,
    #[wire(doc = "Offset of the right active image edge.")]
    pub active_area_right_offset: u16,
    #[wire(doc = "Offset of the top active image edge.")]
    pub active_area_top_offset: u16,
    #[wire(doc = "Offset of the bottom active image edge.")]
    pub active_area_bottom_offset: u16,
}

impl Level5 {
    pub(super) const BYTES: u32 = 7;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            active_area_left_offset: c.u16_bits(f.active_area_left_offset, 13)?,
            active_area_right_offset: c.u16_bits(f.active_area_right_offset, 13)?,
            active_area_top_offset: c.u16_bits(f.active_area_top_offset, 13)?,
            active_area_bottom_offset: c.u16_bits(f.active_area_bottom_offset, 13)?,
        })
    }
}

const MAX_LUMINANCE: u64 = 10_000;

fn luminance(c: &mut impl BitCursor, field: FieldSpec) -> WireCodecResult<u16> {
    c.try_map_bits(field, u16::BITS, |v| {
        super::bounded(v, MAX_LUMINANCE).map(|n| n as u16)
    })
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL6_3_5)]
pub struct Level6 {
    #[wire(doc = "Maximum display mastering luminance.")]
    pub max_display_mastering_luminance: u16,
    #[wire(doc = "Minimum display mastering luminance.")]
    pub min_display_mastering_luminance: u16,
    #[wire(doc = "Maximum content light level.")]
    pub max_content_light_level: u16,
    #[wire(doc = "Maximum frame-average light level.")]
    pub max_frame_average_light_level: u16,
}

impl Level6 {
    pub(super) const BYTES: u32 = 8;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            max_display_mastering_luminance: luminance(c, f.max_display_mastering_luminance)?,
            min_display_mastering_luminance: luminance(c, f.min_display_mastering_luminance)?,
            max_content_light_level: luminance(c, f.max_content_light_level)?,
            max_frame_average_light_level: luminance(c, f.max_frame_average_light_level)?,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::DOVI_LEVEL255_3_5)]
pub struct Level255 {
    #[wire(doc = "Display management run mode.")]
    pub dm_run_mode: u8,
    #[wire(doc = "Display management version.")]
    pub dm_run_version: u8,
    #[wire(doc = "Debug byte 0.")]
    pub dm_debug0: u8,
    #[wire(doc = "Debug byte 1.")]
    pub dm_debug1: u8,
    #[wire(doc = "Debug byte 2.")]
    pub dm_debug2: u8,
    #[wire(doc = "Debug byte 3.")]
    pub dm_debug3: u8,
}

impl Level255 {
    pub(super) const BYTES: u32 = 6;
    pub(super) fn read(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            dm_run_mode: c.u8_bits(f.dm_run_mode, 8)?,
            dm_run_version: c.u8_bits(f.dm_run_version, 8)?,
            dm_debug0: c.u8_bits(f.dm_debug0, 8)?,
            dm_debug1: c.u8_bits(f.dm_debug1, 8)?,
            dm_debug2: c.u8_bits(f.dm_debug2, 8)?,
            dm_debug3: c.u8_bits(f.dm_debug3, 8)?,
        })
    }
}
