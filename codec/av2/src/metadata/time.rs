//! AV2 §§5.17.7, 5.17.10–11 and 6.16.7, 6.16.10–11.
//! Inference follows decoding order. Clock comparison follows output order.

use wire_codec::{BitCursor, ByteCursor, FieldSpec, InspectLabel, WireSchema};

use crate::{
    codes::byte_codes,
    content::{Av2ContentInterpretation, Av2ScanType as ScanMode, Av2TimingInfo},
    errors::{Av2CodecError, Av2CodecResult},
};

byte_codes! {
    Av2CountingType, "counting_type", "av2.timecode.counting_type", "6.16.7", {
        0 => NoDropNoOffset, "No dropping, no time offset";
        1 => NoDrop, "No dropping";
        2 => DropZero, "Drop the zero count";
        3 => DropLast, "Drop the maximum count";
        4 => DropFirstTwo, "Drop counts 0 and 1 except every tenth minute";
        5 => DropIndividual, "Drop unspecified individual values";
        6 => DropMultiple, "Drop unspecified numbers of values";
    }
    reserved ReservedCountingType, 7..=31;
}

/// The signalled clock fields before inference. Partial timestamps are
/// syntactically valid even when no previous timestamp is available yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_timecode", spec = media_standards::AV2, syntax = "5.17.7", semantics = "6.16.7")]
#[wire_transient(
    seconds_flag,
    domain = Flag,
    doc = "Presence of seconds and the minutes flag in a partial timestamp."
)]
#[wire_transient(
    minutes_flag,
    domain = Flag,
    doc = "Presence of minutes and the hours flag in a partial timestamp."
)]
#[wire_transient(hours_flag, domain = Flag, doc = "Presence of hours in a partial timestamp.")]
pub struct Av2Timecode {
    /// Method of dropping frame count values.
    #[wire(values = Av2CountingType)]
    pub counting_type: Av2CountingType,
    /// A full timestamp carries all three values without their presence flags.
    #[wire(domain = Flag)]
    pub full_timestamp_flag: bool,
    /// Start a new interval for clock comparisons in output order.
    #[wire(domain = Flag)]
    pub discontinuity_flag: bool,
    /// Frame counts were skipped using the indicated counting method.
    #[wire(domain = Flag)]
    pub cnt_dropped_flag: bool,
    /// Frame count within the indicated second.
    #[wire(domain = Numeric)]
    pub n_frames: u16,
    /// Second of the minute, absent when inherited.
    #[wire(domain = Numeric)]
    pub seconds_value: Option<u8>,
    /// Minute of the hour, absent when inherited.
    #[wire(domain = Numeric)]
    pub minutes_value: Option<u8>,
    /// Hour of the day, absent when inherited.
    #[wire(domain = Numeric)]
    pub hours_value: Option<u8>,
    /// Width of the unsigned f(n) offset, including leading zero bits.
    #[wire(unit = "bits", domain = Numeric)]
    pub time_offset_length: u8,
    /// Clock offset, inferred to be zero when absent.
    #[wire(unit = "clock ticks", domain = Numeric)]
    pub time_offset_value: Option<u32>,
}

/// Previous clock values for inference and the derived timestamp, if timed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Av2ResolvedTimecode {
    pub seconds_value: u8,
    pub minutes_value: u8,
    pub hours_value: u8,
    pub clock_timestamp: Option<u64>,
    pub discontinuity_flag: bool,
}

impl Av2ResolvedTimecode {
    /// Validate a pair of timestamps in output order, separately from the
    /// decoding-order inference performed by Av2Timecode::resolve.
    pub fn validate_output(&self, previous: Option<Self>) -> Av2CodecResult<()> {
        if !self.discontinuity_flag
            && let (Some(current), Some(before)) = (
                self.clock_timestamp,
                previous.and_then(|p| p.clock_timestamp),
            )
            && current < before
        {
            return Err(Av2CodecError::invalid("clockTimestamp", current));
        }
        Ok(())
    }
}

impl Av2Timecode {
    // 17 fixed bits, three flags, 17 clock bits, width and offset.
    pub(super) const MAX_BYTES: usize = (17usize + 3 + 17 + 5 + 31).div_ceil(8);

    pub(super) fn parse(b: &mut impl BitCursor) -> Av2CodecResult<Self> {
        let f = Self::F;
        let counting_type =
            b.try_map_bits(f.counting_type, 5, |v| Av2CountingType::try_from(v as u8))?;
        let full_timestamp_flag = b.bit(f.full_timestamp_flag)?;
        let discontinuity_flag = b.bit(f.discontinuity_flag)?;
        let cnt_dropped_flag = b.try_map_bit(f.cnt_dropped_flag, |v| {
            if v && matches!(
                counting_type,
                Av2CountingType::NoDropNoOffset | Av2CountingType::NoDrop
            ) {
                return Err(Av2CodecError::invalid("cnt_dropped_flag", v));
            }
            Ok(v)
        })?;
        let n_frames = b.u16_bits(f.n_frames, 9)?;
        let mut part = |enabled: bool, flag: FieldSpec, field: FieldSpec, width, limit: u64| {
            if !enabled || (!full_timestamp_flag && !b.bit(flag)?) {
                return Ok(None);
            }
            b.try_map_bits(field, width, |v| {
                (v < limit)
                    .then_some(v as u8)
                    .ok_or_else(|| Av2CodecError::invalid(field.descriptor().name, v))
            })
            .map(Some)
        };
        let seconds_value = part(true, f.seconds_flag, f.seconds_value, 6, 60)?;
        let minutes_value = part(
            seconds_value.is_some(),
            f.minutes_flag,
            f.minutes_value,
            6,
            60,
        )?;
        let hours_value = part(minutes_value.is_some(), f.hours_flag, f.hours_value, 5, 24)?;
        let time_offset_length = b.u8_bits(f.time_offset_length, 5)?;
        let time_offset_value = (time_offset_length != 0)
            .then(|| {
                b.try_map_bits(f.time_offset_value, u32::from(time_offset_length), |v| {
                    if counting_type == Av2CountingType::NoDropNoOffset && v != 0 {
                        return Err(Av2CodecError::invalid("time_offset_value", v));
                    }
                    Ok(v as u32)
                })
            })
            .transpose()?;
        Ok(Self {
            counting_type,
            full_timestamp_flag,
            discontinuity_flag,
            cnt_dropped_flag,
            n_frames,
            seconds_value,
            minutes_value,
            hours_value,
            time_offset_length,
            time_offset_value,
        })
    }

    /// Resolve omitted clock fields against the previous timestamp in
    /// decoding order. No display clock is invented for untimed content.
    pub fn resolve(
        &self,
        previous: Option<Av2ResolvedTimecode>,
        timing: Option<Av2TimingInfo>,
    ) -> Av2CodecResult<Av2ResolvedTimecode> {
        let seconds_value = self
            .seconds_value
            .or_else(|| previous.map(|p| p.seconds_value))
            .ok_or_else(|| Av2CodecError::invalid("seconds_flag", false))?;
        let minutes_value = self
            .minutes_value
            .or_else(|| previous.map(|p| p.minutes_value))
            .ok_or_else(|| Av2CodecError::invalid("minutes_flag", false))?;
        let hours_value = self
            .hours_value
            .or_else(|| previous.map(|p| p.hours_value))
            .ok_or_else(|| Av2CodecError::invalid("hours_flag", false))?;
        let clock_timestamp = if let Some(timing) = timing {
            let scale = u64::from(timing.time_scale.get());
            let ticks = (u64::from(timing.num_ticks_per_picture_minus_1.unwrap_or(0)) + 1)
                * u64::from(timing.num_units_in_display_tick.get());
            let frames = u64::from(self.n_frames);
            if frames >= scale.div_ceil(ticks) {
                return Err(Av2CodecError::invalid("n_frames", frames));
            }
            // The preceding bound implies frames * ticks < scale.
            let seconds = (u64::from(hours_value) * 60 + u64::from(minutes_value)) * 60
                + u64::from(seconds_value);
            Some(seconds * scale + frames * ticks + u64::from(self.time_offset_value.unwrap_or(0)))
        } else {
            None
        };
        Ok(Av2ResolvedTimecode {
            seconds_value,
            minutes_value,
            hours_value,
            clock_timestamp,
            discontinuity_flag: self.discontinuity_flag,
        })
    }
}

byte_codes! {
    Av2PictureStructure, "mps_pic_struct_type", "av2.mps_pic_struct_type", "Table 6.18", {
        0 => Frame, "Frame";
        1 => Top, "Top field";
        2 => Bottom, "Bottom field";
        3 => TopBottom, "Top field then bottom field";
        4 => BottomTop, "Bottom field then top field";
        5 => TopBottomTop, "Top, bottom, repeated top field";
        6 => BottomTopBottom, "Bottom, top, repeated bottom field";
        7 => FrameDoubling, "Frame doubling";
        8 => FrameTripling, "Frame tripling";
        9 => TopPreviousBottom, "Top field paired with previous bottom field";
        10 => BottomPreviousTop, "Bottom field paired with previous top field";
        11 => TopNextBottom, "Top field paired with next bottom field";
        12 => BottomNextTop, "Bottom field paired with next top field";
    }
}

impl Av2PictureStructure {
    /// Only one of these scan classes can occur within a CVS.
    pub const fn required_scan_type(self) -> ScanMode {
        use Av2PictureStructure::*;
        match self {
            Frame | FrameDoubling | FrameTripling => ScanMode::Progressive,
            Top | Bottom | TopPreviousBottom | BottomPreviousTop | TopNextBottom
            | BottomNextTop => ScanMode::InterlacedField,
            TopBottom | BottomTop | TopBottomTop | BottomTopBottom => ScanMode::ComplementaryFields,
        }
    }

    pub const fn elemental_units(self) -> u8 {
        use Av2PictureStructure::*;
        match self {
            TopBottom | BottomTop | FrameDoubling => 2,
            TopBottomTop | BottomTopBottom | FrameTripling => 3,
            _ => 1,
        }
    }
}

/// Interpretation for one picture. The source mode is independent of the
/// scan class required of the active content interpretation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_scan_type", spec = media_standards::AV2, syntax = "5.17.10", semantics = "6.16.10")]
pub struct Av2ScanType {
    /// Picture output structure from Table 6.18.
    #[wire(values = Av2PictureStructure)]
    pub mps_pic_struct_type: Av2PictureStructure,
    /// Scan mode of the source material.
    #[wire(values = ScanMode)]
    pub mps_source_scan_type_idc: ScanMode,
    /// This picture duplicates the preceding picture in output order.
    #[wire(domain = Flag)]
    pub mps_duplicate_flag: bool,
}

impl Av2ScanType {
    pub(super) fn parse(b: &mut impl BitCursor) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            mps_pic_struct_type: b.try_map_bits(f.mps_pic_struct_type, 5, |v| {
                Av2PictureStructure::try_from(v as u8)
            })?,
            mps_source_scan_type_idc: b.try_map_bits(f.mps_source_scan_type_idc, 2, |v| {
                ScanMode::try_from(v as u8)
            })?,
            mps_duplicate_flag: b.bit(f.mps_duplicate_flag)?,
        })
    }

    /// Apply Table 6.18 only when the effective interpretation is known.
    pub fn validate(&self, content: &Av2ContentInterpretation) -> Av2CodecResult<()> {
        let pic = self.mps_pic_struct_type;
        if pic.required_scan_type() != content.ci_scan_type_idc
            || (matches!(
                pic,
                Av2PictureStructure::FrameDoubling | Av2PictureStructure::FrameTripling
            ) && content
                .timing_info
                .and_then(|t| t.num_ticks_per_picture_minus_1)
                .is_none())
        {
            return Err(Av2CodecError::invalid("mps_pic_struct_type", pic.as_u8()));
        }
        Ok(())
    }
}

/// A display-clock delta. The reference point depends on frame order and
/// the random access point selected by the decoder (§6.16.11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_temporal_point_info", spec = media_standards::AV2, syntax = "5.17.11", semantics = "6.16.11")]
pub struct Av2TemporalPointInfo {
    /// Presentation time in display clock ticks.
    #[wire(unit = "DispCT", domain = Numeric)]
    pub frame_presentation_time: u32,
}

impl Av2TemporalPointInfo {
    pub(super) fn parse(c: &mut impl ByteCursor) -> Av2CodecResult<Self> {
        Ok(Self {
            frame_presentation_time: super::leb(
                c,
                Self::F.frame_presentation_time,
                "frame_presentation_time",
            )?,
        })
    }
}
