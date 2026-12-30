//! Shared clock fields of AVC pic_timing and HEVC time_code messages.
//! Each codec owns the enclosing flags and the signed offset width.

use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

wire_codec::value_table! {
    CountingType, "h26x.counting_type", media_standards::H264_V15, "Table D-3",
    [
        (Exact(0), Assigned, "ContinuousZeroOffset", "Count every frame without a time offset."),
        (Exact(1), Assigned, "Continuous", "Count every frame, allowing a time offset."),
        (Exact(2), Assigned, "DropZero", "Individual zero counts may be skipped."),
        (Exact(3), Assigned, "DropLast", "Individual counts equal to MaxFPS minus one may be skipped."),
        (Exact(4), Assigned, "DropFrame", "Skip counts 0 and 1 at the start of each minute except multiples of ten."),
        (Exact(5), Assigned, "DropSingle", "Skip individual counts at unspecified positions."),
        (Exact(6), Assigned, "DropMultiple", "Skip an unspecified number of counts at unspecified positions."),
        (Range(7, 31), Reserved, "Reserved", "Reserved counting methods."),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    spec = media_standards::H264_V15,
    syntax = "Annex D.1",
    semantics = "Annex D.2",
    reference(spec = media_standards::H265_V10, clause = "Annex D.2", role = syntax),
    reference(spec = media_standards::H265_V10, clause = "Annex D.3", role = semantics)
)]
#[wire_transient(
    seconds_flag,
    domain = Flag,
    doc = "Signals a seconds value and the minutes presence flag in a partial timestamp."
)]
#[wire_transient(
    minutes_flag,
    domain = Flag,
    doc = "Signals a minutes value and the hours presence flag in a partial timestamp with seconds."
)]
#[wire_transient(
    hours_flag,
    domain = Flag,
    doc = "Signals an hours value in a partial timestamp that already includes minutes."
)]
pub struct ClockTime {
    #[wire(
        values = CountingType,
        reference(spec = media_standards::H265_V10, clause = "Table D.11", role = value_table),
        doc = "Method for counting and optionally dropping n_frames values (0 to 6)."
    )]
    pub counting_type: u8,
    #[wire(
        domain = Flag,
        doc = "When true, codes seconds, minutes, and hours unconditionally. When false, gates them with nested presence flags."
    )]
    pub full_timestamp_flag: bool,
    #[wire(domain = Flag, doc = "Indicates a discontinuity between the current and previous clock timestamps.")]
    pub discontinuity_flag: bool,
    #[wire(
        domain = Flag,
        doc = "Indicates that one or more n_frames counts were skipped according to counting_type."
    )]
    pub cnt_dropped_flag: bool,
    #[wire(
        domain = Numeric,
        doc = "Frame or field count within the current second, eight bits in AVC and nine bits in HEVC."
    )]
    pub n_frames: u16,
    #[wire(domain = Numeric, doc = "Seconds component of the clock timestamp (0 to 59).")]
    pub seconds_value: Option<u8>,
    #[wire(domain = Numeric, doc = "Minutes component of the clock timestamp (0 to 59).")]
    pub minutes_value: Option<u8>,
    #[wire(domain = Numeric, doc = "Hours component of the clock timestamp (0 to 23).")]
    pub hours_value: Option<u8>,
}

impl ClockTime {
    pub fn read_avc(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        Self::read(c, 8)
    }

    pub fn read_hevc(c: &mut impl BitCursor) -> WireCodecResult<Self> {
        Self::read(c, 9)
    }

    fn read(c: &mut impl BitCursor, frame_bits: u32) -> WireCodecResult<Self> {
        let f = Self::F;
        let counting_type = bounded(c, f.counting_type, 5, 6)?;
        // A partial timestamp may explicitly include all three components.
        // Retain the coding choice even in that case.
        let full_timestamp_flag = c.bit(f.full_timestamp_flag)?;
        let discontinuity_flag = c.bit(f.discontinuity_flag)?;
        let cnt_dropped_flag = c.bit(f.cnt_dropped_flag)?;
        let n_frames = c.u16_bits(f.n_frames, frame_bits)?;
        let mut seconds_value = None;
        let mut minutes_value = None;
        let mut hours_value = None;
        if full_timestamp_flag || c.bit(f.seconds_flag)? {
            seconds_value = Some(bounded(c, f.seconds_value, 6, 59)?);
            if full_timestamp_flag || c.bit(f.minutes_flag)? {
                minutes_value = Some(bounded(c, f.minutes_value, 6, 59)?);
                if full_timestamp_flag || c.bit(f.hours_flag)? {
                    hours_value = Some(bounded(c, f.hours_value, 5, 23)?);
                }
            }
        }
        Ok(Self {
            counting_type,
            full_timestamp_flag,
            discontinuity_flag,
            cnt_dropped_flag,
            n_frames,
            seconds_value,
            minutes_value,
            hours_value,
        })
    }
}

fn bounded(c: &mut impl BitCursor, field: FieldSpec, width: u32, max: u64) -> WireCodecResult<u8> {
    c.try_map_bits(field, width, |value| {
        if value > max {
            Err(WireCodecError::InvalidData(
                "SEI clock component out of range",
            ))
        } else {
            Ok(value as u8)
        }
    })
}
