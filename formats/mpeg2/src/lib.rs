//! ISO/IEC 13818-1 PES syntax common to program streams and transport streams.
//! Outer record boundaries, including the zero-length video exception, belong
//! to the enclosing container.

use wire_codec::{
    BitCursor, ByteCursor, ByteWriter, InspectLabel, ScopeTarget, WireCodecError, WireSchema,
};

pub const PES_START_CODE_PREFIX: [u8; 3] = [0, 0, 1];
pub const TIMESTAMP_33_MAX: u64 = (1u64 << 33) - 1;
pub const TIMESCALE: u64 = 90_000;
pub const MODULO_33: i128 = 1i128 << 33;
pub const HALF_MODULO_33: i128 = MODULO_33 / 2;

/// Signed difference in the half-open interval [-2^32, 2^32).
pub fn signed_mod33_diff(a: u64, b: u64) -> i128 {
    let delta = i128::from(a & TIMESTAMP_33_MAX) - i128::from(b & TIMESTAMP_33_MAX);
    (delta + HALF_MODULO_33).rem_euclid(MODULO_33) - HALF_MODULO_33
}

/// One conversion at the output boundary, rounded to the nearest 90 kHz tick.
pub fn ns_to_ticks_mod33(ns: u64, base_ticks: u64) -> Timestamp33 {
    const NS_PER_SECOND: u128 = 1_000_000_000;
    let ticks = (u128::from(ns) * u128::from(TIMESCALE) + NS_PER_SECOND / 2) / NS_PER_SECOND;
    Timestamp33::new_masked((ticks + u128::from(base_ticks)) as u64)
}

/// Container preroll policy has already been applied by the caller.
pub fn nonnegative_ticks_to_ns(ticks: i128) -> Option<u64> {
    let nanos = u128::try_from(ticks).ok()?.checked_mul(1_000_000_000)? / u128::from(TIMESCALE);
    u64::try_from(nanos).ok()
}

pub mod stream_id {
    pub const PROGRAM_END: u8 = 0xB9;
    pub const PACK_HEADER: u8 = 0xBA;
    pub const SYSTEM_HEADER: u8 = 0xBB;
    pub const PROGRAM_STREAM_MAP: u8 = 0xBC;
    pub const PRIVATE_STREAM_1: u8 = 0xBD;
    pub const PADDING_STREAM: u8 = 0xBE;
    pub const PRIVATE_STREAM_2: u8 = 0xBF;
    pub const AUDIO_MIN: u8 = 0xC0;
    pub const AUDIO_MAX: u8 = 0xDF;
    pub const VIDEO_MIN: u8 = 0xE0;
    pub const VIDEO_MAX: u8 = 0xEF;
    pub const ECM_STREAM: u8 = 0xF0;
    pub const EMM_STREAM: u8 = 0xF1;
    pub const DSMCC_STREAM: u8 = 0xF2;
    pub const H222_TYPE_E: u8 = 0xF8;
    pub const PROGRAM_STREAM_DIRECTORY: u8 = 0xFF;

    pub const fn is_video(id: u8) -> bool {
        id >= VIDEO_MIN && id <= VIDEO_MAX
    }

    /// ISO/IEC 13818-1 Table 2-21.
    #[inline]
    pub const fn has_optional_pes_header(id: u8) -> bool {
        !matches!(
            id,
            PROGRAM_STREAM_MAP
                | PADDING_STREAM
                | PRIVATE_STREAM_2
                | ECM_STREAM
                | EMM_STREAM
                | PROGRAM_STREAM_DIRECTORY
                | DSMCC_STREAM
                | H222_TYPE_E
        )
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[repr(u8)]
pub enum PtsDtsFlags {
    #[default]
    None = 0b00,
    PtsOnly = 0b10,
    PtsAndDts = 0b11,
}

#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("forbidden PES PTS/DTS flags")]
pub struct InvalidPtsDtsFlags;

impl PtsDtsFlags {
    /// ISO/IEC 13818-1, 2.4.3.7. A decoding timestamp cannot occur on its own.
    pub fn for_timestamps(
        pts: Option<Timestamp33>,
        dts: Option<Timestamp33>,
    ) -> Result<Self, InvalidPtsDtsFlags> {
        match (pts, dts) {
            (None, None) => Ok(Self::None),
            (Some(_), None) => Ok(Self::PtsOnly),
            (Some(_), Some(_)) => Ok(Self::PtsAndDts),
            (None, Some(_)) => Err(InvalidPtsDtsFlags),
        }
    }

    pub const fn timestamp_bytes(self) -> usize {
        match self {
            Self::None => 0,
            Self::PtsOnly => Timestamp33::LEN,
            Self::PtsAndDts => Timestamp33::LEN * 2,
        }
    }
}

impl TryFrom<u8> for PtsDtsFlags {
    type Error = InvalidPtsDtsFlags;
    fn try_from(bits: u8) -> Result<Self, Self::Error> {
        match bits {
            0b00 => Ok(Self::None),
            0b10 => Ok(Self::PtsOnly),
            0b11 => Ok(Self::PtsAndDts),
            _ => Err(InvalidPtsDtsFlags),
        }
    }
}

/// The leading nibble of each five-byte PES timestamp field.
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
#[repr(u8)]
pub enum TimestampKind {
    PtsOnly = 0b0010,
    PtsWithDts = 0b0011,
    Dts = 0b0001,
}

#[derive(Debug, thiserror::Error)]
pub enum TimestampError {
    #[error(transparent)]
    Wire(#[from] WireCodecError),
    #[error("invalid timestamp marker in {field} (got {value})")]
    InvalidMarker { field: &'static str, value: u8 },
}

/// 33-bit 90 kHz presentation or decode timestamp.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, WireSchema)]
#[wire(
    name = "timestamp_33",
    spec = media_standards::ISO_13818_1_2022,
    syntax = "2.4.3.6",
    semantics = "2.4.3.7"
)]
#[wire_transient(
    guard,
    doc = "4-bit prefix distinguishing PTS-only (0010), PTS-with-DTS (0011), and DTS (0001)."
)]
#[wire_transient(marker_1, doc = "Single marker bit fixed to 1 after bits 32..30.")]
#[wire_transient(marker_2, doc = "Single marker bit fixed to 1 after bits 29..15.")]
#[wire_transient(marker_3, doc = "Single marker bit fixed to 1 after bits 14..0.")]
pub struct Timestamp33 {
    /// Three high timestamp bits, followed on the wire by a marker.
    ts_32_30: u8,
    /// Middle 15 timestamp bits.
    ts_29_15: u16,
    /// Low 15 timestamp bits.
    ts_14_0: u16,
}

impl Timestamp33 {
    pub const LEN: usize = 5;
    pub const fn new_masked(value: u64) -> Self {
        Self {
            ts_32_30: ((value >> 30) & 7) as u8,
            ts_29_15: ((value >> 15) & 0x7fff) as u16,
            ts_14_0: (value & 0x7fff) as u16,
        }
    }
    pub const fn get(self) -> u64 {
        ((self.ts_32_30 as u64) << 30) | ((self.ts_29_15 as u64) << 15) | self.ts_14_0 as u64
    }

    pub fn decode_field<C: ByteCursor>(
        c: &mut C,
        scope: impl ScopeTarget,
        kind: TimestampKind,
    ) -> Result<Self, TimestampError> {
        let f = &Self::F;
        c.msb_fields::<5, _, _, TimestampError, _>(scope, |b| {
            b.try_map_bits(f.guard, 4, |v| {
                (v as u8 == kind as u8)
                    .then_some(())
                    .ok_or(TimestampError::InvalidMarker {
                        field: "ts.guard",
                        value: v as u8,
                    })
            })?;
            let hi = b.bits(f.ts_32_30, 3)?;
            b.try_map_bits(f.marker_1, 1, |v| {
                (v == 1).then_some(()).ok_or(TimestampError::InvalidMarker {
                    field: "ts.marker_1",
                    value: v as u8,
                })
            })?;
            let mid = b.bits(f.ts_29_15, 15)?;
            b.try_map_bits(f.marker_2, 1, |v| {
                (v == 1).then_some(()).ok_or(TimestampError::InvalidMarker {
                    field: "ts.marker_2",
                    value: v as u8,
                })
            })?;
            let lo = b.bits(f.ts_14_0, 15)?;
            b.try_map_bits(f.marker_3, 1, |v| {
                (v == 1).then_some(()).ok_or(TimestampError::InvalidMarker {
                    field: "ts.marker_3",
                    value: v as u8,
                })
            })?;
            Ok(Self {
                ts_32_30: hi as u8,
                ts_29_15: mid as u16,
                ts_14_0: lo as u16,
            })
        })
    }

    pub fn write_field(self, writer: &mut ByteWriter<'_>, kind: TimestampKind) {
        writer.write_u8(((kind as u8) << 4) | (self.ts_32_30 << 1) | 1);
        writer.write_u16_be((self.ts_29_15 << 1) | 1);
        writer.write_u16_be((self.ts_14_0 << 1) | 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_clocks_have_the_same_wrap_and_do_not_lose_a_tick_on_round_trip() {
        assert_eq!(signed_mod33_diff(1, TIMESTAMP_33_MAX), 2);
        assert_eq!(signed_mod33_diff(TIMESTAMP_33_MAX, 1), -2);
        assert_eq!(signed_mod33_diff(1 << 32, 0), -HALF_MODULO_33);
        for ticks in [0, 1, 2, 3, 3_003, 90_000, (1 << 32) + 1, TIMESTAMP_33_MAX] {
            let nanos = nonnegative_ticks_to_ns(i128::from(ticks)).unwrap();
            assert_eq!(ns_to_ticks_mod33(nanos, 0).get(), ticks);
            assert_eq!(Timestamp33::new_masked(ticks + (1 << 33)).get(), ticks);
        }
        assert_eq!(nonnegative_ticks_to_ns(-1), None);
        assert_eq!(nonnegative_ticks_to_ns(i128::MAX), None);
        assert_eq!(ns_to_ticks_mod33(11_111, TIMESTAMP_33_MAX).get(), 0);
    }

    #[test]
    fn pes_flags_reject_the_forbidden_combination() {
        assert_eq!(PtsDtsFlags::try_from(0).unwrap(), PtsDtsFlags::None);
        assert!(PtsDtsFlags::try_from(1).is_err());
        assert_eq!(PtsDtsFlags::try_from(2).unwrap(), PtsDtsFlags::PtsOnly);
        assert_eq!(PtsDtsFlags::try_from(3).unwrap(), PtsDtsFlags::PtsAndDts);
    }
}
