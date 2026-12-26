//! AV1 §§5.8.7 and 6.7.7. A single OBU cannot supply fields inherited
//! from a previous timestamp or validate a sequence-dependent maxFps.
use wire_codec::{BitCursor, FieldSpec, InspectLabel, WireSchema};

use crate::errors::{Av1CodecError, Av1CodecResult};

/// The sequence may signal any of the five-bit reserved codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReservedCountingType(u8);

impl From<ReservedCountingType> for u64 {
    fn from(code: ReservedCountingType) -> Self {
        code.0.into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, InspectLabel)]
#[inspect(table = "av1.counting_type", spec = media_standards::AV1, clause = "6.7.7")]
pub enum CountingType {
    /// No dropped counts and no time offset.
    #[inspect(value = 0)]
    ContinuousNoOffset,
    /// No dropped counts.
    #[inspect(value = 1)]
    Continuous,
    /// Drop individual zero counts.
    #[inspect(value = 2)]
    DropZero,
    /// Drop individual counts equal to maxFps minus one.
    #[inspect(value = 3)]
    DropLast,
    /// Omit the first two counts of each minute except every tenth minute.
    #[inspect(value = 4)]
    DropFrame,
    /// Skip unspecified single counts.
    #[inspect(value = 5)]
    DropIndividual,
    /// Skip an unspecified number of counts.
    #[inspect(value = 6)]
    DropMultiple,
    #[inspect(range = 7..=31, status = reserved)]
    Reserved(ReservedCountingType),
}

impl TryFrom<u8> for CountingType {
    type Error = Av1CodecError;

    fn try_from(code: u8) -> Av1CodecResult<Self> {
        Ok(match code {
            0 => Self::ContinuousNoOffset,
            1 => Self::Continuous,
            2 => Self::DropZero,
            3 => Self::DropLast,
            4 => Self::DropFrame,
            5 => Self::DropIndividual,
            6 => Self::DropMultiple,
            7..=31 => Self::Reserved(ReservedCountingType(code)),
            _ => {
                return Err(Av1CodecError::InvalidMetadataField {
                    field: "counting_type",
                    value: code.into(),
                });
            }
        })
    }
}

impl From<CountingType> for u8 {
    fn from(kind: CountingType) -> Self {
        match kind {
            CountingType::ContinuousNoOffset => 0,
            CountingType::Continuous => 1,
            CountingType::DropZero => 2,
            CountingType::DropLast => 3,
            CountingType::DropFrame => 4,
            CountingType::DropIndividual => 5,
            CountingType::DropMultiple => 6,
            CountingType::Reserved(code) => code.0,
        }
    }
}

/// The exact wire timestamp. Missing components retain their absence so a
/// timeline consumer can resolve them in decoding order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "metadata_timecode", spec = media_standards::AV1, syntax = "5.8.7", semantics = "6.7.7")]
#[wire_transient(seconds_flag, doc = "Carries seconds and the minutes presence flag.")]
#[wire_transient(minutes_flag, doc = "Carries minutes and the hours presence flag.")]
#[wire_transient(hours_flag, doc = "Carries hours in a partial timestamp.")]
pub struct Timecode {
    /// Method used to omit frame numbers.
    #[wire(values = CountingType)]
    pub counting_type: CountingType,
    /// A short timestamp can also explicitly carry all three components.
    full_timestamp_flag: bool,
    /// Discontinuity with respect to the preceding clock timestamp.
    pub discontinuity_flag: bool,
    /// One or more frame number values were skipped.
    pub cnt_dropped_flag: bool,
    /// Frame number within the current second.
    n_frames: u16,
    /// Seconds explicitly present in this OBU.
    seconds_value: Option<u8>,
    /// Minutes explicitly present in this OBU.
    minutes_value: Option<u8>,
    /// Hours explicitly present in this OBU.
    hours_value: Option<u8>,
    /// Coded width of the offset, including any leading zeros.
    #[wire(unit = "bits")]
    time_offset_length: u8,
    /// AV1 codes this as unsigned f(n), with no sign extension.
    #[wire(unit = "ticks")]
    time_offset_value: Option<u32>,
}

impl Timecode {
    /// Distinguishes the full syntax from a short timestamp carrying all fields.
    pub fn full_timestamp(&self) -> bool {
        self.full_timestamp_flag
    }

    pub fn frame_number(&self) -> u16 {
        self.n_frames
    }

    pub fn hours(&self) -> Option<u8> {
        self.hours_value
    }

    pub fn minutes(&self) -> Option<u8> {
        self.minutes_value
    }

    pub fn seconds(&self) -> Option<u8> {
        self.seconds_value
    }

    /// The signalled bit length and value, distinguishing absence from zero.
    pub fn offset(&self) -> Option<(u8, u32)> {
        self.time_offset_value
            .map(|value| (self.time_offset_length, value))
    }

    pub(super) fn read(b: &mut impl BitCursor) -> Av1CodecResult<Self> {
        let f = Self::F;
        let counting_type =
            b.try_map_bits(f.counting_type, 5, |v| CountingType::try_from(v as u8))?;
        let full_timestamp_flag = b.bit(f.full_timestamp_flag)?;
        let discontinuity_flag = b.bit(f.discontinuity_flag)?;
        let cnt_dropped_flag = b.bit(f.cnt_dropped_flag)?;
        let n_frames = b.u16_bits(f.n_frames, 9)?;
        let seconds_value = if full_timestamp_flag || b.bit(f.seconds_flag)? {
            Some(component(b, f.seconds_value, 6, 60)?)
        } else {
            None
        };
        let minutes_value =
            if full_timestamp_flag || (seconds_value.is_some() && b.bit(f.minutes_flag)?) {
                Some(component(b, f.minutes_value, 6, 60)?)
            } else {
                None
            };
        let hours_value =
            if full_timestamp_flag || (minutes_value.is_some() && b.bit(f.hours_flag)?) {
                Some(component(b, f.hours_value, 5, 24)?)
            } else {
                None
            };
        let time_offset_length = b.u8_bits(f.time_offset_length, 5)?;
        let time_offset_value = (time_offset_length != 0)
            .then(|| b.u32_bits(f.time_offset_value, time_offset_length.into()))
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
}

fn component(
    b: &mut impl BitCursor,
    field: FieldSpec,
    bits: u32,
    limit: u64,
) -> Av1CodecResult<u8> {
    b.try_map_bits(field, bits, |value| {
        (value < limit)
            .then_some(value as u8)
            .ok_or(Av1CodecError::InvalidMetadataField {
                field: field.descriptor().name,
                value,
            })
    })
}
