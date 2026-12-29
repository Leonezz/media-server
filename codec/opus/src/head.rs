//! RFC 7845 §5.1 Opus Identification Header (`OpusHead`), Q7.8 output gain, Vorbis surround
//! speaker layouts (§5.1.1.2), and RFC 8486 Ambisonics channel mapping families (`2` and `3`).
//!
//! ```text
//!  0                   1                   2                   3
//!  0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |      'O'      |      'p'      |      'u'      |      's'      |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |      'H'      |      'e'      |      'a'      |      'd'      |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |  Version = 1  | Channel Count |           Pre-Skip            |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |                     Input Sample Rate (Hz)                    |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! |   Output Gain (Q7.8 in dB)    | Mapping Family|               |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+               :
//! |               Optional Channel Mapping Table...               |
//! +-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
//! ```

use std::{
    borrow::Cow,
    fmt,
    num::{NonZeroU8, NonZeroU32},
};

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::errors::{OpusCodecError, OpusCodecResult};

/// 8-byte magic signature at the start of an RFC 7845 §5.1 Identification Header.
pub const OPUS_HEAD_MAGIC: &[u8; 8] = b"OpusHead";

/// Default algorithmic encoder lookahead pre-skip at 48 kHz (`312` samples = `6.5 ms`).
pub const DEFAULT_OPUS_PRE_SKIP: u16 = 312;

/// RFC 7845 §5.1 Identification Header version byte (`high nibble` = major `0`, `low nibble` = minor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OpusHeadVersion(u8);

impl OpusHeadVersion {
    /// Canonical RFC 7845 §5.1 version (`1`: major `0`, minor `1`).
    pub const V1: Self = Self(1);

    pub const fn try_from_byte(raw: u8) -> OpusCodecResult<Self> {
        if (raw >> 4) != 0 {
            Err(OpusCodecError::UnsupportedVersion(raw))
        } else {
            Ok(Self(raw))
        }
    }

    #[inline]
    pub const fn raw(self) -> u8 {
        self.0
    }

    #[inline]
    pub const fn major(self) -> u8 {
        self.0 >> 4
    }

    #[inline]
    pub const fn minor(self) -> u8 {
        self.0 & 0x0F
    }
}

impl Default for OpusHeadVersion {
    fn default() -> Self {
        Self::V1
    }
}

impl TryFrom<u8> for OpusHeadVersion {
    type Error = OpusCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_byte(value)
    }
}

impl From<OpusHeadVersion> for u8 {
    #[inline]
    fn from(version: OpusHeadVersion) -> Self {
        version.raw()
    }
}

impl InspectLabel for OpusHeadVersion {}

wire_codec::value_table! {
    HeadVersion, "opus.head.version", media_standards::RFC7845, "5.1",
    [
        (Exact(0), Unassigned, "Compatible major", "Version zero has the recognized major nibble. This specification requires writers to use 1."),
        (Exact(OpusHeadVersion::V1.raw() as u64), Assigned, "OpusHead v1", "Major version zero, minor version one."),
        (Range(2, 15), Unassigned, "Compatible minor", "The high nibble is zero. Readers should accept these minor revisions."),
        (Range(16, 255), Unassigned, "Unknown major", "A nonzero high nibble indicates an incompatible major version."),
    ]
}

/// Signed Q7.8 fixed-point decibel gain (`1/256 dB` resolution, RFC 7845 §5.1.1 & §5.2.1).
///
/// Used both for `OpusHead` / `dOps` `output_gain` and for `OpusTags` `R128_TRACK_GAIN` / `R128_ALBUM_GAIN`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Q7_8Db(pub i16);

impl Q7_8Db {
    /// Unity gain (`0.0 dB` = `0`).
    pub const UNITY: Self = Self(0);

    #[inline]
    pub const fn from_raw(raw_q7_8: i16) -> Self {
        Self(raw_q7_8)
    }

    #[inline]
    pub const fn raw(self) -> i16 {
        self.0
    }

    #[inline]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
    }

    /// Convert a floating-point dB gain (`[-128.0, 127.996]`) into Q7.8 fixed-point.
    pub fn try_from_db(db: f64) -> OpusCodecResult<Self> {
        if !db.is_finite() {
            return Err(OpusCodecError::OutputGainOutOfRange(db));
        }
        let scaled = (db * 256.0).round();
        if scaled < f64::from(i16::MIN) || scaled > f64::from(i16::MAX) {
            return Err(OpusCodecError::OutputGainOutOfRange(db));
        }
        Ok(Self(scaled as i16))
    }

    /// Convert Q7.8 fixed-point gain to decibels (`raw / 256.0`).
    #[inline]
    pub fn to_db(self) -> f64 {
        f64::from(self.0) / 256.0
    }

    /// Linear PCM amplitude multiplier per RFC 7845 §5.1.1: `10^(gain / (20 * 256))`.
    #[inline]
    pub fn linear_amplitude_scale(self) -> f64 {
        10.0_f64.powf(f64::from(self.0) / (20.0 * 256.0))
    }
}

impl fmt::Display for Q7_8Db {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:+.2} dB", self.to_db())
    }
}

impl InspectLabel for Q7_8Db {
    fn inspect_label(&self) -> Option<Cow<'static, str>> {
        Some(Cow::Owned(format!("{:.2} dB", self.to_db())))
    }
}

/// Entry in an RFC 7845 §5.1.1 multistream `Channel Mapping Table`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "opus.mapping_entry", spec = media_standards::RFC7845, clause = "5.1.1")]
pub enum ChannelMapEntry {
    /// Route one decoded channel with an index below N + M.
    /// `0..2*M` covers stereo streams and `2*M..(N+M)` covers mono streams.
    #[inspect(range = 0..=254, label = "Decoded channel")]
    DecodedChannel(u8),
    /// Output digital silence for this channel.
    #[inspect(value = 255)]
    Silence,
}

impl ChannelMapEntry {
    #[inline]
    pub const fn from_byte(raw: u8) -> Self {
        if raw == 255 {
            Self::Silence
        } else {
            Self::DecodedChannel(raw)
        }
    }

    #[inline]
    pub const fn to_byte(self) -> u8 {
        match self {
            Self::DecodedChannel(idx) => idx,
            Self::Silence => 255,
        }
    }
}

impl From<u8> for ChannelMapEntry {
    #[inline]
    fn from(raw: u8) -> Self {
        Self::from_byte(raw)
    }
}

impl From<ChannelMapEntry> for u8 {
    #[inline]
    fn from(entry: ChannelMapEntry) -> Self {
        entry.to_byte()
    }
}

/// Normative Vorbis speaker positions for RFC 7845 §5.1.1.2 Channel Mapping Family `1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VorbisSpeaker {
    Mono,
    FrontLeft,
    FrontCenter,
    FrontRight,
    SideLeft,
    SideRight,
    RearLeft,
    RearCenter,
    RearRight,
    Lfe,
}

/// Normative 1..=8 channel Vorbis surround speaker configurations (RFC 7845 §5.1.1.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VorbisSurroundLayout {
    /// `1` channel: monophonic (`M`).
    Mono,
    /// `2` channels: stereo (`FL, FR`).
    Stereo,
    /// `3` channels: linear surround (`FL, FC, FR`).
    LinearSurround3_0,
    /// `4` channels: quadraphonic (`FL, FR, RL, RR`).
    Quadraphonic,
    /// `5` channels: 5.0 surround (`FL, FC, FR, RL, RR`).
    Surround5_0,
    /// `6` channels: 5.1 surround (`FL, FC, FR, RL, RR, LFE`).
    Surround5_1,
    /// `7` channels: 6.1 surround (`FL, FC, FR, SL, SR, RC, LFE`).
    Surround6_1,
    /// `8` channels: 7.1 surround (`FL, FC, FR, SL, SR, RL, RR, LFE`).
    Surround7_1,
}

impl VorbisSurroundLayout {
    pub const fn from_channel_count(channels: u8) -> Option<Self> {
        match channels {
            1 => Some(Self::Mono),
            2 => Some(Self::Stereo),
            3 => Some(Self::LinearSurround3_0),
            4 => Some(Self::Quadraphonic),
            5 => Some(Self::Surround5_0),
            6 => Some(Self::Surround5_1),
            7 => Some(Self::Surround6_1),
            8 => Some(Self::Surround7_1),
            _ => None,
        }
    }

    #[inline]
    pub const fn channel_count(self) -> NonZeroU8 {
        let n = match self {
            Self::Mono => 1,
            Self::Stereo => 2,
            Self::LinearSurround3_0 => 3,
            Self::Quadraphonic => 4,
            Self::Surround5_0 => 5,
            Self::Surround5_1 => 6,
            Self::Surround6_1 => 7,
            Self::Surround7_1 => 8,
        };
        NonZeroU8::new(n).unwrap()
    }

    pub const fn speakers(self) -> &'static [VorbisSpeaker] {
        use VorbisSpeaker::{
            FrontCenter, FrontLeft, FrontRight, Lfe, Mono, RearCenter, RearLeft, RearRight,
            SideLeft, SideRight,
        };
        match self {
            Self::Mono => &[Mono],
            Self::Stereo => &[FrontLeft, FrontRight],
            Self::LinearSurround3_0 => &[FrontLeft, FrontCenter, FrontRight],
            Self::Quadraphonic => &[FrontLeft, FrontRight, RearLeft, RearRight],
            Self::Surround5_0 => &[FrontLeft, FrontCenter, FrontRight, RearLeft, RearRight],
            Self::Surround5_1 => &[FrontLeft, FrontCenter, FrontRight, RearLeft, RearRight, Lfe],
            Self::Surround6_1 => &[
                FrontLeft,
                FrontCenter,
                FrontRight,
                SideLeft,
                SideRight,
                RearCenter,
                Lfe,
            ],
            Self::Surround7_1 => &[
                FrontLeft,
                FrontCenter,
                FrontRight,
                SideLeft,
                SideRight,
                RearLeft,
                RearRight,
                Lfe,
            ],
        }
    }
}

/// RFC 8486 §3.1 & §3.2 ACN/SN3D Ambisonics order and optional non-diegetic stereo pair.
///
/// Channel count `C` is either `(order + 1)^2` (`non_diegetic_stereo = false`) or
/// `(order + 1)^2 + 2` (`non_diegetic_stereo = true`), which are mathematically disjoint
/// for all integer orders (`n^2 mod 4 in {0, 1}` vs `n^2 + 2 mod 4 in {2, 3}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AmbisonicsLayout {
    /// Ambisonic spherical harmonic order `K` (`0..=14`).
    pub order: u8,
    /// Whether 2 additional non-diegetic head-locked stereo channels follow the `(K + 1)^2` ACN channels.
    pub non_diegetic_stereo: bool,
}

impl AmbisonicsLayout {
    pub fn from_channel_count(channels: NonZeroU8) -> Option<Self> {
        let c = u16::from(channels.get());
        for order in 0u8..=14 {
            let acn = u16::from(order + 1) * u16::from(order + 1);
            if c == acn {
                return Some(Self {
                    order,
                    non_diegetic_stereo: false,
                });
            }
            if c == acn + 2 {
                return Some(Self {
                    order,
                    non_diegetic_stereo: true,
                });
            }
        }
        None
    }

    pub const fn channel_count(self) -> Option<NonZeroU8> {
        let k1 = (self.order as u16) + 1;
        let total = k1 * k1 + if self.non_diegetic_stereo { 2 } else { 0 };
        if total == 0 || total > 255 {
            None
        } else {
            NonZeroU8::new(total as u8)
        }
    }
}

/// Opus channel mapping family and multistream routing table.
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::RFC7845, syntax = "5.1.1", reference(spec = media_standards::RFC8486, role = semantics))]
#[wire(name = "channel_mapping_table")]
#[wire_transient(
    stream_count,
    domain = Numeric,
    doc = "Total number of coded Opus streams (N, 1..=255) in each multistream packet when mapping family is nonzero."
)]
#[wire_transient(
    coupled_count,
    domain = Numeric,
    doc = "Number M of stereo pairs among the N coded streams. M cannot exceed N, and N + M cannot exceed 255."
)]
#[wire_transient(
    mapping_entry,
    values = ChannelMapEntry,
    doc = "Output routing for mapping families 1, 2 and 255. Each byte selects a decoded channel below N + M or uses 255 for silence."
)]
#[wire_scope(
    column,
    doc = "Demixing coefficients for one decoded channel in mapping family 3, indexed from zero through N + M minus one."
)]
#[wire_scope(
    row,
    doc = "Output channel index within a column of the family 3 demixing matrix, starting at zero."
)]
#[wire_transient(
    demixing_matrix_q15,
    domain = Numeric,
    doc = "Signed 16-bit little-endian Q15 demixing matrix coefficient for family 3 projection Ambisonics."
)]
#[wire_transient(
    raw_mapping,
    domain = Opaque,
    doc = "Remaining unparsed mapping table bytes preserved verbatim for unrecognized mapping families (4..=254)."
)]
pub enum OpusChannelMapping {
    /// Family `0` (RFC 7845 §5.1.1.1): Single-stream RTP mono (`1`ch) or stereo (`2`ch), no mapping table.
    Family0,
    /// Family `1` (RFC 7845 §5.1.1.2): `1..=8` channel Vorbis surround layout.
    Family1Vorbis {
        layout: VorbisSurroundLayout,
        stream_count: NonZeroU8,
        coupled_count: u8,
        mapping: Vec<ChannelMapEntry>,
    },
    /// Family `2` (RFC 8486 §3.1): ACN/SN3D Ambisonics with explicit per-channel stream mapping.
    Family2Ambisonics {
        layout: AmbisonicsLayout,
        stream_count: NonZeroU8,
        coupled_count: u8,
        mapping: Vec<ChannelMapEntry>,
    },
    /// Family `3` (RFC 8486 §3.2): Projection Ambisonics carrying a `C x (N + M)` column-major
    /// signed 16-bit little-endian Q15 demixing matrix (`2 * C * (N + M)` octets).
    Family3ProjectionAmbisonics {
        layout: AmbisonicsLayout,
        stream_count: NonZeroU8,
        coupled_count: u8,
        demixing_matrix_q15: Vec<i16>,
    },
    /// Family `255` (RFC 7845 §5.1.1.3): Discrete / application-defined unmapped channels.
    Family255Discrete {
        stream_count: NonZeroU8,
        coupled_count: u8,
        mapping: Vec<ChannelMapEntry>,
    },
    /// Unrecognized mapping family, including experimental values (RFC 8486 §§5–6).
    Unknown {
        family: u8,
        stream_count: NonZeroU8,
        coupled_count: u8,
        raw_mapping: Vec<u8>,
    },
}

wire_codec::value_table! {
    pub(crate) MappingFamily, "opus.mapping_family", media_standards::RFC8486, "8",
    [
        (Exact(OpusChannelMapping::MONO_STEREO as u64), Assigned, "Mono or stereo", "One stream with no channel mapping table."),
        (Exact(OpusChannelMapping::VORBIS as u64), Assigned, "Vorbis surround", "One to eight output channels in Vorbis speaker order."),
        (Exact(OpusChannelMapping::AMBISONICS as u64), Assigned, "Ambisonics", "Map ACN-ordered SN3D channels using explicit channel indices."),
        (Exact(OpusChannelMapping::PROJECTION as u64), Assigned, "Projection Ambisonics", "Reconstruct the output channels with a column-major Q15 demixing matrix."),
        (Range(4, 239), Reserved, "Reserved", "These RFCs define no channel layout or table format for this family."),
        (Range(240, 254), Reserved, "Experimental", "Reserved for experiments. The number does not imply a standardized layout."),
        (Exact(OpusChannelMapping::DISCRETE as u64), Assigned, "Discrete", "Explicit routing with no predefined speaker assignments."),
    ]
}

impl OpusChannelMapping {
    const MONO_STEREO: u8 = 0;
    const VORBIS: u8 = 1;
    const AMBISONICS: u8 = 2;
    const PROJECTION: u8 = 3;
    const DISCRETE: u8 = 255;

    #[inline]
    pub const fn family(&self) -> u8 {
        match self {
            Self::Family0 => Self::MONO_STEREO,
            Self::Family1Vorbis { .. } => Self::VORBIS,
            Self::Family2Ambisonics { .. } => Self::AMBISONICS,
            Self::Family3ProjectionAmbisonics { .. } => Self::PROJECTION,
            Self::Family255Discrete { .. } => Self::DISCRETE,
            Self::Unknown { family, .. } => *family,
        }
    }

    pub fn validate(&self, output_channel_count: NonZeroU8) -> OpusCodecResult<()> {
        let c = output_channel_count.get();
        match self {
            Self::Family0 => {
                if c > 2 {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: Self::MONO_STEREO,
                        reason: format!(
                            "channel mapping family 0 allows only 1 or 2 channels, got {c}"
                        ),
                    });
                }
                Ok(())
            }
            Self::Family1Vorbis {
                layout,
                stream_count,
                coupled_count,
                mapping,
            } => {
                if layout.channel_count() != output_channel_count {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: Self::VORBIS,
                        reason: format!(
                            "Vorbis layout {layout:?} expects {} channels, header has {c}",
                            layout.channel_count()
                        ),
                    });
                }
                validate_mapping_entries(
                    Self::VORBIS,
                    output_channel_count,
                    *stream_count,
                    *coupled_count,
                    mapping,
                )
            }
            Self::Family2Ambisonics {
                layout,
                stream_count,
                coupled_count,
                mapping,
            } => {
                if layout.channel_count() != Some(output_channel_count) {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: Self::AMBISONICS,
                        reason: format!(
                            "Ambisonics layout {layout:?} does not match output_channel_count {c}"
                        ),
                    });
                }
                validate_mapping_entries(
                    Self::AMBISONICS,
                    output_channel_count,
                    *stream_count,
                    *coupled_count,
                    mapping,
                )
            }
            Self::Family3ProjectionAmbisonics {
                layout,
                stream_count,
                coupled_count,
                demixing_matrix_q15,
            } => {
                if layout.channel_count() != Some(output_channel_count) {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: Self::PROJECTION,
                        reason: format!(
                            "Ambisonics layout {layout:?} does not match output_channel_count {c}"
                        ),
                    });
                }
                let total_decoded =
                    validate_stream_counts(Self::PROJECTION, *stream_count, *coupled_count)?
                        as usize;
                let expected_coeffs = (c as usize) * total_decoded;
                if demixing_matrix_q15.len() != expected_coeffs {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: Self::PROJECTION,
                        reason: format!(
                            "Family 3 demixing matrix has {} Q15 entries, expected C*(N+M) = {expected_coeffs}",
                            demixing_matrix_q15.len()
                        ),
                    });
                }
                Ok(())
            }
            Self::Family255Discrete {
                stream_count,
                coupled_count,
                mapping,
            } => validate_mapping_entries(
                Self::DISCRETE,
                output_channel_count,
                *stream_count,
                *coupled_count,
                mapping,
            ),
            Self::Unknown {
                family,
                stream_count,
                coupled_count,
                ..
            } => {
                if matches!(
                    *family,
                    Self::MONO_STEREO
                        | Self::VORBIS
                        | Self::AMBISONICS
                        | Self::PROJECTION
                        | Self::DISCRETE
                ) {
                    return Err(OpusCodecError::InvalidChannelMapping {
                        family: *family,
                        reason:
                            "known mapping family must use its dedicated OpusChannelMapping variant"
                                .to_owned(),
                    });
                }
                validate_stream_counts(*family, *stream_count, *coupled_count)?;
                Ok(())
            }
        }
    }
}

impl OpusChannelMapping {
    pub(crate) fn decode_table_wire<C: ByteCursor>(
        c: &mut C,
        family: u8,
        output_channel_count: NonZeroU8,
    ) -> OpusCodecResult<Self> {
        let mf = &Self::F;
        let ch = output_channel_count.get();
        if family == Self::MONO_STEREO {
            let m = Self::Family0;
            m.validate(output_channel_count)?;
            return Ok(m);
        }

        let stream_count = c.try_map_u8(mf.stream_count, |raw_n| {
            NonZeroU8::new(raw_n).ok_or_else(|| OpusCodecError::InvalidChannelMapping {
                family,
                reason: "stream_count must be >= 1".to_owned(),
            })
        })?;
        let coupled_count = c.u8(mf.coupled_count)?;
        let total_decoded = validate_stream_counts(family, stream_count, coupled_count)? as usize;

        let parsed = match family {
            Self::VORBIS => {
                let layout = VorbisSurroundLayout::from_channel_count(ch).ok_or_else(|| {
                    OpusCodecError::InvalidChannelMapping {
                        family: Self::VORBIS,
                        reason: format!(
                            "Vorbis channel mapping family 1 requires 1..=8 channels, got {ch}"
                        ),
                    }
                })?;
                let mapping = read_mapping_entries_wire(c, ch as usize)?;
                Self::Family1Vorbis {
                    layout,
                    stream_count,
                    coupled_count,
                    mapping,
                }
            }
            Self::AMBISONICS => {
                let layout = AmbisonicsLayout::from_channel_count(output_channel_count)
                    .ok_or_else(|| OpusCodecError::InvalidChannelMapping {
                        family: Self::AMBISONICS,
                        reason: format!(
                            "RFC 8486 Family 2 requires (K+1)^2 or (K+1)^2+2 channels, got {ch}"
                        ),
                    })?;
                let mapping = read_mapping_entries_wire(c, ch as usize)?;
                Self::Family2Ambisonics {
                    layout,
                    stream_count,
                    coupled_count,
                    mapping,
                }
            }
            Self::PROJECTION => {
                let layout = AmbisonicsLayout::from_channel_count(output_channel_count)
                    .ok_or_else(|| OpusCodecError::InvalidChannelMapping {
                        family: Self::PROJECTION,
                        reason: format!(
                            "RFC 8486 Family 3 requires (K+1)^2 or (K+1)^2+2 channels, got {ch}"
                        ),
                    })?;
                let coeff_count = (ch as usize) * total_decoded;
                let mut demixing_matrix_q15 = Vec::with_capacity(coeff_count);
                for column in 0..total_decoded {
                    c.scope_indexed(mf.column, column as u32, |c| {
                        for row in 0..ch {
                            demixing_matrix_q15.push(c.scope_indexed(mf.row, row.into(), |c| {
                                c.i16_le(mf.demixing_matrix_q15)
                            })?);
                        }
                        Ok::<_, OpusCodecError>(())
                    })?;
                }
                Self::Family3ProjectionAmbisonics {
                    layout,
                    stream_count,
                    coupled_count,
                    demixing_matrix_q15,
                }
            }
            Self::DISCRETE => {
                let mapping = read_mapping_entries_wire(c, ch as usize)?;
                Self::Family255Discrete {
                    stream_count,
                    coupled_count,
                    mapping,
                }
            }
            other => Self::Unknown {
                family: other,
                stream_count,
                coupled_count,
                raw_mapping: c.remaining_bytes(mf.raw_mapping).to_vec(),
            },
        };
        parsed.validate(output_channel_count)?;
        Ok(parsed)
    }

    pub(crate) fn encode_table(&self, writer: &mut ByteWriter<'_>) {
        match self {
            Self::Family0 => {}
            Self::Family1Vorbis {
                stream_count,
                coupled_count,
                mapping,
                ..
            }
            | Self::Family2Ambisonics {
                stream_count,
                coupled_count,
                mapping,
                ..
            }
            | Self::Family255Discrete {
                stream_count,
                coupled_count,
                mapping,
            } => {
                writer.write_u8(stream_count.get());
                writer.write_u8(*coupled_count);
                for entry in mapping {
                    writer.write_u8(entry.to_byte());
                }
            }
            Self::Family3ProjectionAmbisonics {
                stream_count,
                coupled_count,
                demixing_matrix_q15,
                ..
            } => {
                writer.write_u8(stream_count.get());
                writer.write_u8(*coupled_count);
                for &coeff in demixing_matrix_q15 {
                    writer.write_i16_le(coeff);
                }
            }
            Self::Unknown {
                stream_count,
                coupled_count,
                raw_mapping,
                ..
            } => {
                writer.write_u8(stream_count.get());
                writer.write_u8(*coupled_count);
                writer.write_slice(raw_mapping);
            }
        }
    }

    #[inline]
    pub(crate) fn table_encoded_len(&self) -> usize {
        match self {
            Self::Family0 => 0,
            Self::Family1Vorbis { mapping, .. }
            | Self::Family2Ambisonics { mapping, .. }
            | Self::Family255Discrete { mapping, .. } => 2 + mapping.len(),
            Self::Family3ProjectionAmbisonics {
                demixing_matrix_q15,
                ..
            } => 2 + demixing_matrix_q15.len() * 2,
            Self::Unknown { raw_mapping, .. } => 2 + raw_mapping.len(),
        }
    }
}

fn read_mapping_entries_wire<C: ByteCursor>(
    c: &mut C,
    count: usize,
) -> OpusCodecResult<Vec<ChannelMapEntry>> {
    let mf = &OpusChannelMapping::F;
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        out.push(ChannelMapEntry::from_byte(
            c.u8_indexed(mf.mapping_entry, i as u32)?,
        ));
    }
    Ok(out)
}

fn validate_stream_counts(
    family: u8,
    stream_count: NonZeroU8,
    coupled_count: u8,
) -> OpusCodecResult<u16> {
    let n = stream_count.get();
    if coupled_count > n {
        return Err(OpusCodecError::InvalidChannelMapping {
            family,
            reason: format!("coupled_count ({coupled_count}) > stream_count ({n})"),
        });
    }
    let total_decoded = u16::from(n) + u16::from(coupled_count);
    if total_decoded > 255 {
        return Err(OpusCodecError::InvalidChannelMapping {
            family,
            reason: format!("stream_count + coupled_count ({total_decoded}) > 255"),
        });
    }
    Ok(total_decoded)
}

fn validate_mapping_entries(
    family: u8,
    output_channel_count: NonZeroU8,
    stream_count: NonZeroU8,
    coupled_count: u8,
    mapping: &[ChannelMapEntry],
) -> OpusCodecResult<()> {
    let c = output_channel_count.get();
    let total_decoded = validate_stream_counts(family, stream_count, coupled_count)? as u8;
    if mapping.len() != c as usize {
        return Err(OpusCodecError::InvalidChannelMapping {
            family,
            reason: format!(
                "channel_mapping length ({}) != output_channel_count ({c})",
                mapping.len()
            ),
        });
    }
    for &entry in mapping {
        if let ChannelMapEntry::DecodedChannel(idx) = entry
            && idx >= total_decoded
        {
            return Err(OpusCodecError::InvalidChannelMapping {
                family,
                reason: format!(
                    "channel mapping index {idx} >= decoded stream channels {total_decoded}"
                ),
            });
        }
    }
    Ok(())
}

/// Opus Identification Header (`OpusHead`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "opus_head", spec = media_standards::RFC7845, syntax = "5.1")]
#[wire_transient(
    magic_signature,
    domain = Fixed,
    doc = "Identification header signature.",
    note = "Must be OpusHead.",
    constraint = "5.1"
)]
#[wire_transient(
    mapping_family,
    values = MappingFamily,
    doc = "Selects the speaker layout and the syntax of the optional channel mapping table.",
    semantics = "5.1.1",
    reference(spec = media_standards::RFC8486, clause = "3", role = semantics),
    reference(spec = media_standards::RFC8486, clause = "6", role = semantics)
)]
pub struct OpusHead {
    /// Identification header version split into a major and minor nibble. Version 1 has major 0 and minor 1.
    #[wire(values = HeadVersion)]
    pub version: OpusHeadVersion,
    /// Number of output audio channels (1..=255), constraining valid mapping families and mapping table size.
    #[wire(domain = Numeric)]
    pub output_channel_count: NonZeroU8,
    /// Number of samples (at 48 kHz) to discard from decoder output at startup.
    #[wire(domain = Numeric, unit = "samples")]
    pub pre_skip: u16,
    /// Original input sample rate. Zero denotes an unspecified rate.
    #[wire(domain = Numeric, unit = "Hz", semantics = "5.1")]
    pub input_sample_rate: Option<NonZeroU32>,
    /// Output gain in Q7.8 dB ([`Q7_8Db::UNITY`] for `0 dB`).
    #[wire(domain = Numeric)]
    pub output_gain: Q7_8Db,
    /// Channel mapping family and optional multistream mapping table.
    #[wire(domain = Structure)]
    pub channel_mapping: OpusChannelMapping,
}

impl Default for OpusHead {
    fn default() -> Self {
        Self::stereo_48k(DEFAULT_OPUS_PRE_SKIP)
    }
}

impl OpusHead {
    pub const MIN_LEN: usize = 19;
    pub const SAMPLE_RATE_48K: NonZeroU32 = NonZeroU32::new(48_000).unwrap();

    pub const fn mono_48k(pre_skip: u16) -> Self {
        Self {
            version: OpusHeadVersion::V1,
            output_channel_count: NonZeroU8::new(1).unwrap(),
            pre_skip,
            input_sample_rate: Some(Self::SAMPLE_RATE_48K),
            output_gain: Q7_8Db::UNITY,
            channel_mapping: OpusChannelMapping::Family0,
        }
    }

    pub const fn stereo_48k(pre_skip: u16) -> Self {
        Self {
            version: OpusHeadVersion::V1,
            output_channel_count: NonZeroU8::new(2).unwrap(),
            pre_skip,
            input_sample_rate: Some(Self::SAMPLE_RATE_48K),
            output_gain: Q7_8Db::UNITY,
            channel_mapping: OpusChannelMapping::Family0,
        }
    }

    /// Construct a standard Family 0 (`1..=2`ch), Family 1 Vorbis surround (`3..=8`ch), or
    /// Family 255 discrete (`9..=255`ch) `OpusHead`.
    ///
    /// Passing `input_sample_rate_hz == 0` encodes `None` (unspecified input rate per RFC 7845 §5.1.1).
    pub fn with_channels_and_sample_rate(
        channels: u8,
        input_sample_rate_hz: u32,
        pre_skip: u16,
    ) -> OpusCodecResult<Self> {
        let nz_channels = NonZeroU8::new(channels).ok_or(OpusCodecError::InvalidChannelCount(0))?;
        let entries = |idxs: &[u8]| -> Vec<ChannelMapEntry> {
            idxs.iter()
                .copied()
                .map(ChannelMapEntry::from_byte)
                .collect()
        };
        let channel_mapping = match channels {
            1 | 2 => OpusChannelMapping::Family0,
            3 => OpusChannelMapping::Family1Vorbis {
                layout: VorbisSurroundLayout::LinearSurround3_0,
                stream_count: NonZeroU8::new(2).unwrap(),
                coupled_count: 1,
                mapping: entries(&[0, 2, 1]),
            },
            4 => OpusChannelMapping::Family1Vorbis {
                layout: VorbisSurroundLayout::Quadraphonic,
                stream_count: NonZeroU8::new(2).unwrap(),
                coupled_count: 2,
                mapping: entries(&[0, 1, 2, 3]),
            },
            5 => OpusChannelMapping::Family1Vorbis {
                layout: VorbisSurroundLayout::Surround5_0,
                stream_count: NonZeroU8::new(3).unwrap(),
                coupled_count: 2,
                mapping: entries(&[0, 4, 1, 2, 3]),
            },
            6 => OpusChannelMapping::Family1Vorbis {
                layout: VorbisSurroundLayout::Surround5_1,
                stream_count: NonZeroU8::new(4).unwrap(),
                coupled_count: 2,
                mapping: entries(&[0, 4, 1, 2, 3, 5]),
            },
            7 => OpusChannelMapping::Family1Vorbis {
                layout: VorbisSurroundLayout::Surround6_1,
                stream_count: NonZeroU8::new(5).unwrap(),
                coupled_count: 2,
                mapping: entries(&[0, 4, 1, 2, 3, 5, 6]),
            },
            8 => OpusChannelMapping::Family1Vorbis {
                layout: VorbisSurroundLayout::Surround7_1,
                stream_count: NonZeroU8::new(5).unwrap(),
                coupled_count: 3,
                mapping: entries(&[0, 6, 1, 2, 3, 4, 5, 7]),
            },
            n => OpusChannelMapping::Family255Discrete {
                stream_count: nz_channels,
                coupled_count: 0,
                mapping: (0..n).map(ChannelMapEntry::DecodedChannel).collect(),
            },
        };
        let head = Self {
            version: OpusHeadVersion::V1,
            output_channel_count: nz_channels,
            pre_skip,
            input_sample_rate: NonZeroU32::new(input_sample_rate_hz),
            output_gain: Q7_8Db::UNITY,
            channel_mapping,
        };
        head.validate()?;
        Ok(head)
    }

    pub fn validate(&self) -> OpusCodecResult<()> {
        self.channel_mapping.validate(self.output_channel_count)
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::MIN_LEN + self.channel_mapping.table_encoded_len()
    }
}

impl WireInspect for OpusHead {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let _magic =
            c.try_map_array::<8, [u8; 8], OpusCodecError, _>(f.magic_signature, |arr| {
                if &arr != OPUS_HEAD_MAGIC {
                    return Err(OpusCodecError::InvalidMagicSignature {
                        expected: "OpusHead",
                    });
                }
                Ok(arr)
            })?;
        let version = c.try_map_u8(f.version, OpusHeadVersion::try_from_byte)?;
        let output_channel_count = c.try_map_u8(f.output_channel_count, |ch| {
            NonZeroU8::new(ch).ok_or(OpusCodecError::InvalidChannelCount(0))
        })?;
        let pre_skip = c.u16_le(f.pre_skip)?;
        let input_sample_rate = NonZeroU32::new(c.u32_le(f.input_sample_rate)?);
        let output_gain = c.try_map_i16_le(f.output_gain, |raw| {
            Ok::<_, OpusCodecError>(Q7_8Db::from_raw(raw))
        })?;
        let mapping_family = c.u8(f.mapping_family)?;
        let channel_mapping = c.scope(f.channel_mapping, |mc| {
            OpusChannelMapping::decode_table_wire(mc, mapping_family, output_channel_count)
        })?;

        let head = Self {
            version,
            output_channel_count,
            pre_skip,
            input_sample_rate,
            output_gain,
            channel_mapping,
        };
        head.validate()?;
        Ok(head)
    }
}

impl WireDecode for OpusHead {
    type Error = OpusCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for OpusHead {
    type Error = OpusCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        writer.write_slice(OPUS_HEAD_MAGIC);
        writer.write_u8(self.version.raw());
        writer.write_u8(self.output_channel_count.get());
        writer.write_u16_le(self.pre_skip);
        writer.write_u32_le(self.input_sample_rate.map_or(0, NonZeroU32::get));
        writer.write_i16_le(self.output_gain.raw());
        writer.write_u8(self.channel_mapping.family());
        self.channel_mapping.encode_table(writer);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
