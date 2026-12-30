//! AV1-ISOBMFF v1.3.0 §2.3.3 `AV1CodecConfigurationRecord` (`av1C`) and
//! §5 RFC 6381 / WebCodecs `av01.<profile>.<level><tier>.<bitDepth>[...]` Codec String.

use std::{borrow::Cow, fmt, str::FromStr};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, DelimitedFields, FieldSpec, InspectReport,
    StructSchema, SyntaxValue, TextCursor, TextFieldError, TextInspect, WireDecode, WireEncode,
    WireInspect, WireSchema,
    cicp::{CicpColorPrimaries, CicpMatrixCoefficients, CicpTransferCharacteristics},
};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    obu::{Av1Obu, Av1ObuStream, Av1ObuType, encode_av1_obus},
    seq::{
        Av1BitDepth, Av1ChromaSamplePosition, Av1InitialDisplayDelay, Av1Level, Av1Profile,
        Av1SequenceHeader, Av1Tier,
    },
};

pub const AV1C_VERSION: u8 = 1;

/// AV1 codec configuration record (`av1C`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::AV1_ISOBMFF_V1_3, syntax = "2.3.3", semantics = "2.3.4")]
#[wire(name = "av1_codec_configuration_record")]
#[wire_scope(
    header_version,
    doc = "First fixed-header byte of the av1C record containing the marker bit and version."
)]
#[wire_scope(
    profile_and_level,
    doc = "Second fixed-header byte of the av1C record containing the profile and operating point 0 level index."
)]
#[wire_scope(
    color_flags,
    doc = "Third fixed-header byte of the av1C record containing operating point 0 tier, bit-depth flags, monochrome flag, and chroma sampling."
)]
#[wire_scope(
    delay_flags,
    doc = "Fourth fixed-header byte of the av1C record containing reserved bits and optional initial presentation delay."
)]
#[wire_transient(
    marker,
    domain = Fixed,
    doc = "Fixed one bit marking the start of the AV1 configuration record.",
    constraint = "2.3.4",
    note = "Must be one."
)]
#[wire_transient(version, domain = Fixed, doc = "AV1 configuration record version, fixed at 1.")]
#[wire_transient(
    high_bitdepth,
    domain = Flag,
    doc = "Flag indicating a sample bit depth above 8 bits (10-bit when twelve_bit is 0, or 12-bit when twelve_bit is 1)."
)]
#[wire_transient(
    twelve_bit,
    domain = Flag,
    doc = "Selects 12-bit samples when high_bitdepth is set. This bit must be zero for 8-bit samples."
)]
#[wire_transient(
    reserved_3bits,
    domain = Reserved,
    doc = "Reserved 3-bit padding preceding the initial presentation delay flag in the av1C header."
)]
#[wire_transient(
    initial_presentation_delay_present,
    domain = Flag,
    doc = "Signals a four-bit initial presentation delay code. A clear bit reserves the next four bits as zero."
)]
#[wire_transient(
    reserved_4bits,
    domain = Reserved,
    doc = "Reserved 4-bit padding present when initial_presentation_delay_present is clear."
)]
#[wire_computed(rfc6381_codec, domain = Text, doc = "AV1 codec string derived from the configuration record.", semantics = "5", reference(spec = media_standards::RFC6381, role = informative))]
pub struct Av1CodecConfigurationRecord {
    /// Three-bit AV1 sequence profile (0 Main, 1 High, 2 Professional) matching the sequence header.
    #[wire(values = Av1Profile)]
    pub seq_profile: Av1Profile,
    /// Five-bit AV1 level index for operating point 0 (31 denotes maximum parameters).
    #[wire(values = Av1Level)]
    pub seq_level_idx_0: Av1Level,
    /// Tier of operating point 0. A set bit selects High tier, which requires level 4.0 or above.
    #[wire(values = Av1Tier)]
    pub seq_tier_0: Av1Tier,
    /// Sample bit depth (8, 10, or 12 bits) derived from the av1C high_bitdepth and twelve_bit flags.
    #[wire(derived, values = Av1BitDepth)]
    pub bit_depth: Av1BitDepth,
    /// Flag indicating monochrome video with only a luma plane and no chroma planes.
    #[wire(domain = Flag)]
    pub mono_chrome: bool,
    /// Horizontal chroma subsampling flag (1 halves chroma width relative to luma, and is also set for monochrome).
    #[wire(domain = Flag)]
    pub chroma_subsampling_x: bool,
    /// Vertical chroma subsampling flag (1 halves chroma height relative to luma, and is also set for monochrome).
    #[wire(domain = Flag)]
    pub chroma_subsampling_y: bool,
    /// Two-bit chroma sample position for 4:2:0 subsampling (0 unknown, 1 vertical, 2 colocated, 3 reserved).
    #[wire(values = Av1ChromaSamplePosition)]
    pub chroma_sample_position: Av1ChromaSamplePosition,
    /// Four-bit container initial presentation delay minus one (1 to 16 frames to decode before first presentation) when present.
    #[wire(domain = Numeric)]
    pub initial_presentation_delay_minus_one: Option<Av1InitialDisplayDelay>,
    /// Zero or more configOBUs in low-overhead bitstream format (typically `OBU_SEQUENCE_HEADER`).
    #[wire(domain = Structure)]
    pub config_obus: Bytes,
}

impl Default for Av1CodecConfigurationRecord {
    fn default() -> Self {
        Self {
            seq_profile: Av1Profile::Main,
            seq_level_idx_0: Av1Level::LEVEL_4_0,
            seq_tier_0: Av1Tier::Main,
            bit_depth: Av1BitDepth::Bit8,
            mono_chrome: false,
            chroma_subsampling_x: true,
            chroma_subsampling_y: true,
            chroma_sample_position: Av1ChromaSamplePosition::Unknown,
            initial_presentation_delay_minus_one: None,
            config_obus: Bytes::new(),
        }
    }
}

impl Av1CodecConfigurationRecord {
    pub const FIXED_HEADER_LEN: usize = 4;

    /// Whether the fixed header's profile, depth and chroma sampling can
    /// occur together. This can be checked before an in-band sequence header
    /// supplies the remaining color information.
    pub fn has_valid_sampling(&self) -> bool {
        self.validate_sampling().is_ok()
    }

    fn validate_sampling(&self) -> Av1CodecResult<()> {
        self.seq_profile.validate_sampling(
            self.bit_depth,
            self.mono_chrome,
            self.chroma_subsampling_x,
            self.chroma_subsampling_y,
            self.chroma_sample_position,
        )
    }

    /// Construct an `av1C` record from a parsed [`Av1SequenceHeader`] and optional raw `config_obus`.
    pub fn from_sequence_header(seq: &Av1SequenceHeader, config_obus: Bytes) -> Self {
        Self {
            seq_profile: seq.seq_profile,
            seq_level_idx_0: seq.seq_level_idx_0,
            seq_tier_0: seq.seq_tier_0,
            bit_depth: seq.color_config.bit_depth,
            mono_chrome: seq.color_config.mono_chrome,
            chroma_subsampling_x: seq.color_config.subsampling_x,
            chroma_subsampling_y: seq.color_config.subsampling_y,
            chroma_sample_position: seq.color_config.chroma_sample_position,
            initial_presentation_delay_minus_one: seq.initial_display_delay_minus_1_0,
            config_obus,
        }
    }

    /// Extract and parse the embedded `OBU_SEQUENCE_HEADER` from `config_obus` when present.
    /// The raw record can preserve damaged payloads for inspection. A consumer
    /// installing a decoder configuration must check the complete OBU stream.
    pub fn parse_sequence_header(&self) -> Av1CodecResult<Option<Av1SequenceHeader>> {
        self.validate_sampling()?;
        let mut invalid = None;
        let mut index = 0;
        let stream = Av1ObuStream::visit(self.config_obus.clone(), |range, obu| {
            let reason = if !obu.header.has_size_field {
                Some("missing size field")
            } else if obu.header.obu_type == Av1ObuType::SequenceHeader && index != 0 {
                Some("a sequence header must be first and unique")
            } else {
                None
            };
            if let Some(reason) = reason {
                invalid.get_or_insert(Av1CodecError::InvalidConfigObu {
                    index,
                    offset: range.start,
                    reason,
                });
            }
            index += 1;
        })?;
        if let Some(error) = invalid {
            return Err(error);
        }
        if let Some(seq) = &stream.info.sequence_header {
            self.validate_sequence(seq)?;
        }
        Ok(stream.info.sequence_header)
    }

    /// Initial presentation delay is container metadata, independent of
    /// initial_display_delay_minus_1 in the sequence's operating point.
    pub fn validate_sequence(&self, seq: &Av1SequenceHeader) -> Av1CodecResult<()> {
        let expected = Self::from_sequence_header(seq, Bytes::new());
        for (field, matches) in [
            ("seq_profile", self.seq_profile == expected.seq_profile),
            (
                "seq_level_idx_0",
                self.seq_level_idx_0 == expected.seq_level_idx_0,
            ),
            ("seq_tier_0", self.seq_tier_0 == expected.seq_tier_0),
            ("bit_depth", self.bit_depth == expected.bit_depth),
            ("mono_chrome", self.mono_chrome == expected.mono_chrome),
            (
                "chroma_subsampling_x",
                self.chroma_subsampling_x == expected.chroma_subsampling_x,
            ),
            (
                "chroma_subsampling_y",
                self.chroma_subsampling_y == expected.chroma_subsampling_y,
            ),
            (
                "chroma_sample_position",
                self.chroma_sample_position == expected.chroma_sample_position,
            ),
        ] {
            if !matches {
                return Err(Av1CodecError::ConfigurationMismatch { field });
            }
        }
        Ok(())
    }

    pub fn decode_checked(bytes: Bytes) -> Av1CodecResult<Self> {
        Self::decode_exact(bytes)?.checked()
    }

    /// Apply admission checks independently of the inspection tree budget.
    pub fn inspect_checked(bytes: Bytes) -> InspectReport<Self, Av1CodecError> {
        let InspectReport { parsed, tree } = Self::inspect_bytes(bytes);
        InspectReport {
            parsed: parsed.and_then(Self::checked),
            tree,
        }
    }

    fn checked(self) -> Av1CodecResult<Self> {
        self.parse_sequence_header()?;
        Ok(self)
    }

    /// Build a record with an embedded `OBU_SEQUENCE_HEADER` synthesized from `seq` if `config_obus` is empty.
    pub fn from_parsed_sequence_header(seq: &Av1SequenceHeader) -> Av1CodecResult<Self> {
        let obu = Av1Obu::try_from(seq)?;
        Ok(Self::from_sequence_header(seq, encode_av1_obus(&[obu])))
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::FIXED_HEADER_LEN + self.config_obus.len()
    }

    /// Format the AV1-ISOBMFF §5 RFC 6381 suffix (`<profile>.<level><tier>.<bitDepth>...`, without leading `"av01."`).
    pub fn rfc6381_codec_suffix(&self) -> Av1CodecResult<String> {
        Ok(Av01CodecStringParams::try_from(self)?.to_string())
    }
}

impl TryFrom<&Av1SequenceHeader> for Av1CodecConfigurationRecord {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(seq: &Av1SequenceHeader) -> Result<Self, Self::Error> {
        Self::from_parsed_sequence_header(seq)
    }
}

impl TryFrom<Av1SequenceHeader> for Av1CodecConfigurationRecord {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(seq: Av1SequenceHeader) -> Result<Self, Self::Error> {
        Self::from_parsed_sequence_header(&seq)
    }
}

// Use the default trace for the record fields so the OBU tree can then be
// mounted directly on the byte range already recorded for config_obus.
struct ConfigFields(Av1CodecConfigurationRecord);

impl WireInspect for ConfigFields {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Av1CodecConfigurationRecord::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Av1CodecResult<Self> {
        Av1CodecConfigurationRecord::decode_wire(c).map(Self)
    }
}

impl WireInspect for Av1CodecConfigurationRecord {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn inspect_bytes(bytes: Bytes) -> InspectReport<Self, Self::Error> {
        let InspectReport { parsed, mut tree } = ConfigFields::inspect_bytes(bytes);
        let parsed = parsed.map(|ConfigFields(record)| {
            if !record.config_obus.is_empty()
                && let Some(field) = tree
                    .nodes
                    .iter()
                    .find(|n| n.desc == Self::F.config_obus.descriptor())
            {
                let obus = Av1ObuStream::inspect_bytes(record.config_obus.clone());
                tree.mount_subtree(field.id, field.span.start.byte, obus.tree);
                // Raw records retain opaque configOBUs even if their own grammar fails.
            }
            record
        });
        InspectReport { parsed, tree }
    }

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        c.msb_fields::<1, _, _, Av1CodecError, _>(f.header_version, |b| {
            let _marker = b.try_map_bit(f.marker, |m| {
                if !m {
                    return Err(Av1CodecError::InvalidAv1cMarker(0));
                }
                Ok(m)
            })?;
            let _version = b.try_map_bits(f.version, 7, |v| {
                let v = v as u8;
                if v != AV1C_VERSION {
                    return Err(Av1CodecError::UnsupportedAv1cVersion(v));
                }
                Ok(v)
            })?;
            Ok(())
        })?;

        let (seq_profile, seq_level_idx_0) =
            c.msb_fields::<1, _, _, Av1CodecError, _>(f.profile_and_level, |b| {
                let seq_profile =
                    b.try_map_bits(f.seq_profile, 3, |v| Av1Profile::try_from_u8(v as u8))?;
                let seq_level_idx_0 = b.try_map_bits(f.seq_level_idx_0, 5, |v| {
                    Ok::<_, Av1CodecError>(Av1Level::from_5bits(v as u8))
                })?;
                Ok((seq_profile, seq_level_idx_0))
            })?;

        let (
            seq_tier_0,
            bit_depth,
            mono_chrome,
            chroma_subsampling_x,
            chroma_subsampling_y,
            chroma_sample_position,
        ) = c.msb_fields::<1, _, _, Av1CodecError, _>(f.color_flags, |b| {
            let seq_tier_0 = b.try_map_bit(f.seq_tier_0, |high| {
                let tier = Av1Tier::from_bool(high);
                seq_level_idx_0.validate_tier(tier)?;
                Ok::<_, Av1CodecError>(tier)
            })?;
            let high_bitdepth = b.bit(f.high_bitdepth)?;
            let twelve_bit = b.try_map_bit(f.twelve_bit, |tb| {
                if !high_bitdepth && tb {
                    return Err(Av1CodecError::InvalidSequenceHeader {
                        context: "av1C bit_depth",
                        reason: "twelve_bit=1 with high_bitdepth=0 is invalid".to_owned(),
                    });
                }
                if tb {
                    seq_profile.validate_depth(Av1BitDepth::Bit12)?;
                }
                Ok(tb)
            })?;
            let bit_depth = match (high_bitdepth, twelve_bit) {
                (false, false) => Av1BitDepth::Bit8,
                (true, false) => Av1BitDepth::Bit10,
                (true, true) => Av1BitDepth::Bit12,
                (false, true) => unreachable!("validated above"),
            };
            b.computed(f.bit_depth, || {
                (SyntaxValue::UInt(bit_depth.as_u8().into()), None)
            });
            let mono_chrome = b.try_map_bit(f.mono_chrome, |m| seq_profile.validate_mono(m))?;
            let chroma_subsampling_x = b.try_map_bit(f.chroma_subsampling_x, |x| {
                seq_profile.validate_x(bit_depth, mono_chrome, x)
            })?;
            let chroma_subsampling_y = b.try_map_bit(f.chroma_subsampling_y, |y| {
                seq_profile.validate_y(bit_depth, mono_chrome, chroma_subsampling_x, y)
            })?;
            let chroma_sample_position = b.try_map_bits(f.chroma_sample_position, 2, |v| {
                Av1ChromaSamplePosition::from_2bits(v as u8).validate(
                    mono_chrome,
                    chroma_subsampling_x,
                    chroma_subsampling_y,
                )
            })?;
            Ok((
                seq_tier_0,
                bit_depth,
                mono_chrome,
                chroma_subsampling_x,
                chroma_subsampling_y,
                chroma_sample_position,
            ))
        })?;

        let initial_presentation_delay_minus_one =
            c.msb_fields::<1, _, _, Av1CodecError, _>(f.delay_flags, |b| {
                let _reserved = b.u8_bits(f.reserved_3bits, 3)?;
                let delay_present = b.bit(f.initial_presentation_delay_present)?;
                if delay_present {
                    Ok(Some(b.try_map_bits(
                        f.initial_presentation_delay_minus_one,
                        4,
                        |v| {
                            Ok::<_, Av1CodecError>(Av1InitialDisplayDelay::from_4bits_minus_1(
                                v as u8,
                            ))
                        },
                    )?))
                } else {
                    let _reserved4 = b.u8_bits(f.reserved_4bits, 4)?;
                    Ok(None)
                }
            })?;

        let config_obus = c.remaining_bytes(f.config_obus);

        let rec = Self {
            seq_profile,
            seq_level_idx_0,
            seq_tier_0,
            bit_depth,
            mono_chrome,
            chroma_subsampling_x,
            chroma_subsampling_y,
            chroma_sample_position,
            initial_presentation_delay_minus_one,
            config_obus,
        };
        c.computed(f.rfc6381_codec, || {
            // The nested OBU report carries the precise failure and raw range.
            let value = match rec.rfc6381_codec_suffix() {
                Ok(suffix) => SyntaxValue::Text(Cow::Owned(format!("av01.{suffix}"))),
                Err(_) => SyntaxValue::Incomplete,
            };
            (value, None)
        });
        Ok(rec)
    }
}

impl WireDecode for Av1CodecConfigurationRecord {
    type Error = Av1CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Av1CodecConfigurationRecord {
    type Error = Av1CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.seq_level_idx_0.validate_tier(self.seq_tier_0)?;
        self.validate_sampling()?;
        writer.write_u8(0x80 | AV1C_VERSION);
        let b1 = ((self.seq_profile.as_u8() & 0x07) << 5) | (self.seq_level_idx_0.get() & 0x1F);
        writer.write_u8(b1);
        let b2 = ((self.seq_tier_0.is_high() as u8) << 7)
            | ((self.bit_depth.high_bitdepth() as u8) << 6)
            | ((self.bit_depth.twelve_bit() as u8) << 5)
            | ((self.mono_chrome as u8) << 4)
            | ((self.chroma_subsampling_x as u8) << 3)
            | ((self.chroma_subsampling_y as u8) << 2)
            | (self.chroma_sample_position.as_u8() & 0x03);
        writer.write_u8(b2);
        let b3 = match self.initial_presentation_delay_minus_one {
            Some(d) => 0x10 | (d.minus_1() & 0x0F),
            None => 0x00,
        };
        writer.write_u8(b3);
        writer.write_slice(&self.config_obus);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

wire_codec::value_table! {
    Av01Tier, "av01.tier", media_standards::AV1_ISOBMFF_V1_3, "5",
    [
        (Text("H"), Assigned, "High", "High tier for an eligible level."),
        (Text("M"), Assigned, "Main", "Main tier for the selected level."),
    ]
}

/// AV1 codec parameter string (`av01.<suffix>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::AV1_ISOBMFF_V1_3, syntax = "5", reference(spec = media_standards::RFC6381, role = informative))]
#[wire(name = "av01_codec_string")]
#[wire_transient(
    prefix,
    domain = Fixed,
    doc = "Optional leading av01 codec identifier prefix before the dot-separated parameter fields."
)]
#[wire_transient(
    separator,
    domain = Fixed,
    doc = "Dot delimiter separating consecutive components of the av01 codec string."
)]
#[wire_transient(
    extra,
    domain = Text,
    doc = "Unexpected trailing component beyond the defined av01 codec string fields."
)]
#[wire_transient(
    padding,
    domain = Reserved,
    doc = "Leading or trailing whitespace trimmed around the av01 codec string."
)]
#[wire_transient(
    level_tier,
    domain = Text,
    doc = "Malformed level and tier token recorded when it cannot be split into three ASCII characters for level and tier."
)]
#[wire_transient(
    chroma,
    domain = Text,
    doc = "Malformed chroma token recorded when it cannot be split into three ASCII characters for subsampling and sample position."
)]
pub struct Av01CodecStringParams {
    /// Single-digit decimal AV1 profile code (0 Main, 1 High, 2 Professional) in the av01 codec string.
    #[wire(values = Av1Profile)]
    pub profile: Av1Profile,
    /// Two-digit decimal AV1 level index for operating point 0 (31 denotes maximum parameters).
    #[wire(values = Av1Level)]
    pub level: Av1Level,
    /// Tier of operating point 0, written as M for Main or H for High. High tier requires level 4.0 or above.
    #[wire(values = Av01Tier)]
    pub tier: Av1Tier,
    /// Two-digit decimal sample bit depth (08, 10, or 12 bits) in the av01 codec string.
    #[wire(values = Av1BitDepth)]
    pub bit_depth: Av1BitDepth,
    /// Optional single-digit monochrome flag (0 for color with chroma planes, 1 for luma-only monochrome).
    #[wire(domain = Flag)]
    pub mono_chrome: bool,
    /// Optional horizontal chroma subsampling digit (1 halves chroma width relative to luma).
    #[wire(domain = Flag)]
    pub subsampling_x: bool,
    /// Optional vertical chroma subsampling digit (1 halves chroma height relative to luma).
    #[wire(domain = Flag)]
    pub subsampling_y: bool,
    /// Optional chroma sample position digit for 4:2:0 subsampling (0 unknown, 1 vertical, 2 colocated, 3 reserved).
    #[wire(values = Av1ChromaSamplePosition)]
    pub chroma_sample_position: Av1ChromaSamplePosition,
    /// Optional two-digit decimal CICP color primaries code identifying the chromaticity coordinates of the source.
    #[wire(values = CicpColorPrimaries)]
    pub color_primaries: CicpColorPrimaries,
    /// Optional two-digit decimal CICP transfer characteristics code identifying the opto-electronic transfer function.
    #[wire(values = CicpTransferCharacteristics)]
    pub transfer_characteristics: CicpTransferCharacteristics,
    /// Optional two-digit decimal CICP matrix coefficients code used to derive luma and chroma from RGB.
    #[wire(values = CicpMatrixCoefficients)]
    pub matrix_coefficients: CicpMatrixCoefficients,
    /// Optional single-digit video range flag (0 for studio swing, 1 for full swing).
    #[wire(domain = Flag)]
    pub full_range: bool,
}

impl Av01CodecStringParams {
    /// §5 defines the omitted suffix as 0.110.01.01.01.0. These defaults
    /// belong to the codec string, independently of AV1 bitstream inference.
    fn short(profile: Av1Profile, level: Av1Level, tier: Av1Tier, bit_depth: Av1BitDepth) -> Self {
        Self {
            profile,
            level,
            tier,
            bit_depth,
            mono_chrome: false,
            subsampling_x: true,
            subsampling_y: true,
            chroma_sample_position: Av1ChromaSamplePosition::Unknown,
            color_primaries: CicpColorPrimaries::Bt709,
            transfer_characteristics: CicpTransferCharacteristics::Bt709,
            matrix_coefficients: CicpMatrixCoefficients::Bt709,
            full_range: false,
        }
    }

    fn record_fields(rec: &Av1CodecConfigurationRecord) -> Av1CodecResult<Self> {
        let mut params = Self {
            mono_chrome: rec.mono_chrome,
            subsampling_x: rec.chroma_subsampling_x,
            subsampling_y: rec.chroma_subsampling_y,
            chroma_sample_position: rec.chroma_sample_position,
            ..Self::short(
                rec.seq_profile,
                rec.seq_level_idx_0,
                rec.seq_tier_0,
                rec.bit_depth,
            )
        };
        if let Some(seq) = rec.parse_sequence_header()? {
            let color = seq.color_config;
            params.full_range = color.color_range;
            if color.color_description_present {
                params.color_primaries = color.color_primaries;
                params.transfer_characteristics = color.transfer_characteristics;
                params.matrix_coefficients = color.matrix_coefficients;
            }
        }
        Ok(params)
    }

    /// An explicit nclx description takes precedence over sequence color.
    /// The initialization data must still agree with the fixed record.
    pub fn from_record_with_color(
        rec: &Av1CodecConfigurationRecord,
        color_primaries: CicpColorPrimaries,
        transfer_characteristics: CicpTransferCharacteristics,
        matrix_coefficients: CicpMatrixCoefficients,
        full_range: bool,
    ) -> Av1CodecResult<Self> {
        Self {
            color_primaries,
            transfer_characteristics,
            matrix_coefficients,
            full_range,
            ..Self::record_fields(rec)?
        }
        .checked()
    }

    fn checked(self) -> Av1CodecResult<Self> {
        self.level.validate_tier(self.tier)?;
        // Binary registries can retain future values outside the two-digit
        // codec string grammar. Never truncate them or emit an invalid token.
        for (field, code) in [
            ("colorPrimaries", self.color_primaries.as_u8()),
            (
                "transferCharacteristics",
                self.transfer_characteristics.as_u8(),
            ),
            ("matrixCoefficients", self.matrix_coefficients.as_u8()),
        ] {
            if code > 99 {
                return Err(Av1CodecError::InvalidCodecParameter { field });
            }
        }
        Ok(self)
    }
}

impl TryFrom<&Av1CodecConfigurationRecord> for Av01CodecStringParams {
    type Error = Av1CodecError;

    fn try_from(rec: &Av1CodecConfigurationRecord) -> Av1CodecResult<Self> {
        Self::record_fields(rec)?.checked()
    }
}

impl From<Av01CodecStringParams> for Av1CodecConfigurationRecord {
    fn from(p: Av01CodecStringParams) -> Self {
        Self {
            seq_profile: p.profile,
            seq_level_idx_0: p.level,
            seq_tier_0: p.tier,
            bit_depth: p.bit_depth,
            mono_chrome: p.mono_chrome,
            chroma_subsampling_x: p.subsampling_x,
            chroma_subsampling_y: p.subsampling_y,
            chroma_sample_position: p.chroma_sample_position,
            initial_presentation_delay_minus_one: None,
            config_obus: Bytes::new(),
        }
    }
}

impl From<&Av01CodecStringParams> for Av1CodecConfigurationRecord {
    #[inline]
    fn from(p: &Av01CodecStringParams) -> Self {
        Self::from(*p)
    }
}

impl fmt::Display for Av01CodecStringParams {
    /// Format the suffix after `av01.`, omitting only the complete default tail.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}.{:02}{}.{:02}",
            self.profile.as_u8(),
            self.level.get(),
            self.tier.as_char(),
            self.bit_depth.as_u8()
        )?;
        if *self == Self::short(self.profile, self.level, self.tier, self.bit_depth) {
            return Ok(());
        }
        write!(
            f,
            ".{}.{}{}{}.{:02}.{:02}.{:02}.{}",
            u8::from(self.mono_chrome),
            u8::from(self.subsampling_x),
            u8::from(self.subsampling_y),
            self.chroma_sample_position.as_u8(),
            self.color_primaries.as_u8(),
            self.transfer_characteristics.as_u8(),
            self.matrix_coefficients.as_u8(),
            u8::from(self.full_range)
        )
    }
}

impl FromStr for Av01CodecStringParams {
    type Err = Av1CodecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

fn flag<'a>(
    c: &mut impl TextCursor<'a>,
    field: FieldSpec,
    token: &'a str,
    validate: impl FnOnce(bool) -> Av1CodecResult<bool>,
) -> Av1CodecResult<bool> {
    let root = c.root_str();
    c.try_map_checked_uint_str(
        field,
        token,
        |s| match s {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => Err(TextFieldError::invalid(field, root, s).into()),
        },
        validate,
    )
}

impl TextInspect for Av01CodecStringParams {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let root = c.root_str();
        c.with_trimmed_str(f.padding, |c, input| {
            let mut parts = DelimitedFields::new(input, '.', f.separator);
            if input.starts_with("av01.") {
                let prefix = parts.required(c);
                c.record_str(f.prefix, prefix);
            }
            let triple = |c: &mut C, field, token: &'a str| {
                if token.len() == 3 && token.is_ascii() {
                    return Ok(());
                }
                c.try_map_str(field, token, |s| {
                    Err(TextFieldError::invalid(field, root, s))
                })
            };
            let profile = parts.required(c);
            let profile = c.map_decimal_byte_with_width(
                f.profile,
                profile,
                Some(1),
                Av1Profile::try_from_u8,
            )?;
            let lt = parts.required(c);
            triple(c, f.level_tier, lt)?;
            let level = c.map_decimal_byte(f.level, &lt[..2], Av1Level::try_new)?;
            let tier = c.try_map_str(f.tier, &lt[2..], |s| {
                let tier = match s {
                    "M" => Av1Tier::Main,
                    "H" => Av1Tier::High,
                    _ => {
                        return Err(Av1CodecError::from(TextFieldError::invalid(
                            f.tier, root, s,
                        )));
                    }
                };
                level.validate_tier(tier)?;
                Ok(tier)
            })?;
            let depth = parts.required(c);
            let bit_depth = c.map_decimal_byte_with_width(f.bit_depth, depth, Some(2), |raw| {
                profile.validate_depth(Av1BitDepth::try_from_u8(raw)?)
            })?;
            let mut out = Self::short(profile, level, tier, bit_depth);
            // The six optional components form one indivisible group.
            if let Some(token) = parts.next(c) {
                out.mono_chrome = flag(c, f.mono_chrome, token, |m| profile.validate_mono(m))?;
                let cs = parts.required(c);
                triple(c, f.chroma, cs)?;
                out.subsampling_x = flag(c, f.subsampling_x, &cs[..1], |x| {
                    profile.validate_x(bit_depth, out.mono_chrome, x)
                })?;
                out.subsampling_y = flag(c, f.subsampling_y, &cs[1..2], |y| {
                    profile.validate_y(bit_depth, out.mono_chrome, out.subsampling_x, y)
                })?;
                out.chroma_sample_position =
                    c.map_decimal_byte(f.chroma_sample_position, &cs[2..], |raw| {
                        Av1ChromaSamplePosition::try_from_u8(raw)?.validate(
                            out.mono_chrome,
                            out.subsampling_x,
                            out.subsampling_y,
                        )
                    })?;
                let cp = parts.required(c);
                out.color_primaries =
                    c.map_decimal_byte_with_width(f.color_primaries, cp, Some(2), |code| {
                        Ok::<_, Av1CodecError>(CicpColorPrimaries::try_from_u8(code)?)
                    })?;
                let tc = parts.required(c);
                out.transfer_characteristics = c.map_decimal_byte_with_width(
                    f.transfer_characteristics,
                    tc,
                    Some(2),
                    |code| Ok::<_, Av1CodecError>(CicpTransferCharacteristics::try_from_u8(code)?),
                )?;
                let mc = parts.required(c);
                out.matrix_coefficients =
                    c.map_decimal_byte_with_width(f.matrix_coefficients, mc, Some(2), |code| {
                        Ok::<_, Av1CodecError>(CicpMatrixCoefficients::try_from_u8(code)?)
                    })?;
                let fr = parts.required(c);
                out.full_range = flag(c, f.full_range, fr, Ok)?;
            } else {
                profile.validate_sampling(
                    bit_depth,
                    out.mono_chrome,
                    out.subsampling_x,
                    out.subsampling_y,
                    out.chroma_sample_position,
                )?;
            }
            parts.finish(c, f.extra)?;
            Ok(out)
        })
    }
}
