//! Source picture timing information. H.274 V4 §8.32 and H.266 V4 D.12.15.

use super::MAX_SUBLAYERS;
use wire_codec::{BitCursor, WireCodecError, WireCodecResult, WireSchema};

/// Independent timing indications in H.274 V4 Table 29. Unusual combinations
/// are discouraged but do not make the message invalid.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcSourceCharacteristic {
    SlowMotion = 0x01,
    SpedUpMotion = 0x02,
    HighSpeedImaging = 0x04,
    TimeLapseImaging = 0x08,
    TemporalReversal = 0x10,
    StillImage = 0x20,
    Sporadic = 0x40,
    ConstantFrameRate = 0x80,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "source_timing_sublayer", spec = media_standards::H274_V4, syntax = "8.32.1", semantics = "8.32.2")]
pub struct VvcSourceSublayer {
    /// Multiplier for the elemental source picture interval. Zero is allowed.
    #[wire(domain = Numeric)]
    pub spti_sublayer_interval_scale_factor: u32,
    /// A true value identifies synthesized pictures in this temporal sublayer.
    #[wire(domain = Flag)]
    pub spti_sublayer_synthesized_picture_flag: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "source_intervals", spec = media_standards::H274_V4, syntax = "8.32.1", semantics = "8.32.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.15", role = semantics))]
#[wire_transient(
    spti_source_type_present_flag,
    domain = Flag,
    doc = "A source type bit mask is present."
)]
pub struct VvcSourceIntervals {
    /// Original bit mask including any reserved upper byte.
    #[wire(domain = Bitmask, reference(spec = media_standards::H274_V4, clause = "Table 29", role = value_table))]
    pub spti_source_type: Option<u16>,
    /// Time units per second of the source picture clock.
    #[wire(domain = Numeric, unit = "Hz")]
    pub spti_time_scale: u32,
    /// Duration of one elemental source picture interval.
    #[wire(domain = Numeric, unit = "clock ticks")]
    pub spti_num_units_in_elemental_interval: u32,
    /// False selects the preceding eligible output picture, true the following one.
    #[wire(domain = Flag)]
    pub spti_direction_flag: bool,
    /// Largest signalled temporal ID. Absent for a current-picture-only message.
    #[wire(domain = Numeric)]
    pub spti_max_sublayers_minus1: Option<u8>,
    /// Scale factor and synthesis indication in order of increasing TemporalId.
    #[wire(domain = Structure, rename = "sublayer")]
    sublayers: [VvcSourceSublayer; MAX_SUBLAYERS],
}

impl VvcSourceIntervals {
    /// H.274 §8.32.2 retains type zero for application-defined timing. Ignore
    /// a reserved code when the low byte is zero, or just the high byte otherwise.
    pub fn effective_source_type(&self) -> Option<u8> {
        let raw = self.spti_source_type?;
        (raw == 0 || raw as u8 != 0).then_some(raw as u8)
    }

    pub fn indicates(&self, characteristic: VvcSourceCharacteristic) -> bool {
        self.effective_source_type()
            .is_some_and(|mask| mask & characteristic as u8 != 0)
    }

    /// Query using the associated picture's TemporalId. A non-persistent
    /// message describes only its own picture, with no explicit sublayer index.
    pub fn sublayer(&self, temporal_id: u8) -> Option<VvcSourceSublayer> {
        if usize::from(temporal_id) >= MAX_SUBLAYERS {
            return None;
        }
        match self.spti_max_sublayers_minus1 {
            None => Some(self.sublayers[0]),
            Some(max) if temporal_id <= max => Some(self.sublayers[usize::from(temporal_id)]),
            _ => None,
        }
    }

    /// Equation (109), in ticks of `spti_time_scale` Hz. Temporal reversal
    /// supplies the sign independently of the reference direction. The
    /// product of the two 32-bit operands can exceed i64::MAX.
    pub fn signed_ticks(&self, temporal_id: u8) -> Option<i128> {
        let factor = self
            .sublayer(temporal_id)?
            .spti_sublayer_interval_scale_factor;
        let ticks = i128::from(self.spti_num_units_in_elemental_interval) * i128::from(factor);
        Some(
            if self.indicates(VvcSourceCharacteristic::TemporalReversal) {
                -ticks
            } else {
                ticks
            },
        )
    }

    fn decode(b: &mut impl BitCursor, persistent: bool, tid: Option<u8>) -> WireCodecResult<Self> {
        let f = Self::F;
        let spti_source_type = b
            .bit(f.spti_source_type_present_flag)?
            .then(|| b.u16_bits(f.spti_source_type, 16))
            .transpose()?;
        let nonzero = |v| {
            (v != 0)
                .then_some(v as u32)
                .ok_or(WireCodecError::InvalidData(
                    "zero source timing scale or interval",
                ))
        };
        let spti_time_scale = b.try_map_bits(f.spti_time_scale, 32, nonzero)?;
        let spti_num_units_in_elemental_interval =
            b.try_map_bits(f.spti_num_units_in_elemental_interval, 32, nonzero)?;
        let spti_direction_flag = b.bit(f.spti_direction_flag)?;
        let spti_max_sublayers_minus1 = if persistent {
            Some(b.try_map_bits(f.spti_max_sublayers_minus1, 3, |v| {
                (v < MAX_SUBLAYERS as u64 && tid.is_none_or(|id| u64::from(id) <= v))
                    .then_some(v as u8)
                    .ok_or(WireCodecError::InvalidData(
                        "invalid source timing sublayer range",
                    ))
            })?)
        } else {
            None
        };
        let mut sublayers = [VvcSourceSublayer::default(); MAX_SUBLAYERS];
        let last = usize::from(spti_max_sublayers_minus1.unwrap_or(0));
        for (i, layer) in sublayers[..=last].iter_mut().enumerate() {
            // A stand-alone, non-persistent payload has exactly one pair of
            // fields, but no carrier TID with which to label that pair.
            let index = if persistent { Some(i as u8) } else { tid };
            *layer = if let Some(index) = index {
                b.scope_indexed(f.sublayers, u32::from(index), VvcSourceSublayer::decode)?
            } else {
                b.scope(f.sublayers, VvcSourceSublayer::decode)?
            };
        }
        Ok(Self {
            spti_source_type,
            spti_time_scale,
            spti_num_units_in_elemental_interval,
            spti_direction_flag,
            spti_max_sublayers_minus1,
            sublayers,
        })
    }
}

impl VvcSourceSublayer {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let spti_sublayer_interval_scale_factor =
            b.try_map_ue(f.spti_sublayer_interval_scale_factor, |v| {
                (v < u64::from(u32::MAX))
                    .then_some(v as u32)
                    .ok_or(WireCodecError::InvalidData(
                        "source timing scale factor out of range",
                    ))
            })?;
        Ok(Self {
            spti_sublayer_interval_scale_factor,
            spti_sublayer_synthesized_picture_flag: b
                .bit(f.spti_sublayer_synthesized_picture_flag)?,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "source_picture_timing_info", spec = media_standards::H274_V4, syntax = "8.32.1", semantics = "8.32.2",
    reference(spec = media_standards::H266_V4, clause = "Annex D.12.15", role = semantics))]
#[wire_transient(
    spti_cancel_flag,
    domain = Flag,
    doc = "Cancels previous source picture timing information."
)]
#[wire_transient(
    spti_source_timing_equals_output_timing_flag,
    domain = Flag,
    doc = "Source timing matches decoded output timing."
)]
pub struct VvcSourcePictureTiming {
    /// The message persists beyond the current picture in output order.
    #[wire(domain = Flag)]
    pub spti_persistence_flag: bool,
    /// None indicates that the source and output timing are equal.
    #[wire(domain = Structure)]
    pub intervals: Option<VvcSourceIntervals>,
}

impl VvcSourcePictureTiming {
    pub(super) fn decode(b: &mut impl BitCursor, tid: Option<u8>) -> WireCodecResult<Option<Self>> {
        let f = Self::F;
        if b.bit(f.spti_cancel_flag)? {
            return Ok(None);
        }
        let spti_persistence_flag = b.bit(f.spti_persistence_flag)?;
        let intervals = if b.bit(f.spti_source_timing_equals_output_timing_flag)? {
            None
        } else {
            Some(b.scope(f.intervals, |b| {
                VvcSourceIntervals::decode(b, spti_persistence_flag, tid)
            })?)
        };
        Ok(Some(Self {
            spti_persistence_flag,
            intervals,
        }))
    }
}
