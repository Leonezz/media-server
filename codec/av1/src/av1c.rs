//! AV1-ISOBMFF v1.2.0 §2.3.3 `AV1CodecConfigurationRecord` (`av1C`) and
//! §2.4 RFC 6381 / WebCodecs `av01.<profile>.<level><tier>.<bitDepth>[...]` Codec String.

use std::{borrow::Cow, fmt, str::FromStr};

use tokio_util::bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, DelimitedFields, InspectReport, StructSchema,
    SyntaxValue, TextCursor, TextFieldError, TextInspect, WireDecode, WireEncode, WireInspect,
    WireSchema,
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

/// Normative AV1-ISOBMFF v1.2.0 §2.3.3 `AV1CodecConfigurationRecord` (`av1C`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av1_codec_configuration_record")]
#[wire_scope(header_version)]
#[wire_scope(profile_and_level)]
#[wire_scope(color_flags)]
#[wire_scope(delay_flags)]
#[wire_transient(marker, doc = "MUST be 1 per AV1-ISOBMFF §2.3.3")]
#[wire_transient(version, doc = "MUST be 1")]
#[wire_transient(high_bitdepth)]
#[wire_transient(twelve_bit)]
#[wire_transient(reserved_3bits)]
#[wire_transient(initial_presentation_delay_present)]
#[wire_transient(reserved_4bits)]
#[wire_computed(rfc6381_codec, doc = "AV1-ISOBMFF §2.4 RFC 6381 codec string")]
pub struct Av1CodecConfigurationRecord {
    pub seq_profile: Av1Profile,
    pub seq_level_idx_0: Av1Level,
    pub seq_tier_0: Av1Tier,
    pub bit_depth: Av1BitDepth,
    pub mono_chrome: bool,
    pub chroma_subsampling_x: bool,
    pub chroma_subsampling_y: bool,
    pub chroma_sample_position: Av1ChromaSamplePosition,
    pub initial_presentation_delay_minus_one: Option<Av1InitialDisplayDelay>,
    /// Zero or more configOBUs in low-overhead bitstream format (typically `OBU_SEQUENCE_HEADER`).
    pub config_obus: Bytes,
}

/// An in-band sequence or the effective sequence from a complete av1C.
/// Only codec parsers construct this snapshot. Some legal configOBUs
/// carry additional state that a sequence-only decoder cannot reproduce.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Av1SequenceConfig {
    sequence: Av1SequenceHeader,
    requires_replay: bool,
}

impl Av1SequenceConfig {
    pub fn from_obu(obu: &Av1Obu) -> Av1CodecResult<Self> {
        Ok(Self {
            sequence: Av1SequenceHeader::from_obu(obu)?,
            requires_replay: false,
        })
    }

    pub fn from_payload(payload: &[u8]) -> Av1CodecResult<Self> {
        Ok(Self {
            sequence: Av1SequenceHeader::parse_payload(payload)?,
            requires_replay: false,
        })
    }

    pub fn sequence(&self) -> &Av1SequenceHeader {
        &self.sequence
    }

    pub fn requires_replay(&self) -> bool {
        self.requires_replay
    }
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
        Ok(self.sequence_config()?.map(|config| config.sequence))
    }

    /// Read the configuration once, keeping the same admission rules for
    /// indexing and decoding. Other OBUs remain available on the record.
    pub fn sequence_config(&self) -> Av1CodecResult<Option<Av1SequenceConfig>> {
        let mut invalid = None;
        let mut requires_replay = false;
        let mut index = 0;
        let stream = Av1ObuStream::visit(self.config_obus.clone(), |range, obu| {
            requires_replay |= !matches!(
                obu.header.obu_type,
                Av1ObuType::SequenceHeader | Av1ObuType::Metadata | Av1ObuType::Padding
            );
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
        Ok(stream
            .info
            .sequence_header
            .map(|sequence| Av1SequenceConfig {
                sequence,
                requires_replay,
            }))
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

    /// Format the AV1-ISOBMFF §2.4 RFC 6381 suffix (`<profile>.<level><tier>.<bitDepth>...`, without leading `"av01."`).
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
                Ok(tb)
            })?;
            let bit_depth = match (high_bitdepth, twelve_bit) {
                (false, false) => Av1BitDepth::Bit8,
                (true, false) => Av1BitDepth::Bit10,
                (true, true) => Av1BitDepth::Bit12,
                (false, true) => unreachable!("validated above"),
            };
            let mono_chrome = b.bit(f.mono_chrome)?;
            let chroma_subsampling_x = b.bit(f.chroma_subsampling_x)?;
            let chroma_subsampling_y = b.bit(f.chroma_subsampling_y)?;
            let chroma_sample_position = b.try_map_bits(f.chroma_sample_position, 2, |v| {
                Ok::<_, Av1CodecError>(Av1ChromaSamplePosition::from_2bits(v as u8))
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

/// Strongly-typed AV1-ISOBMFF §2.4 RFC 6381 / WebCodecs `av01.<suffix>` parameter set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "av01_codec_string")]
#[wire_transient(prefix)]
#[wire_transient(separator)]
#[wire_transient(extra)]
#[wire_transient(padding)]
#[wire_transient(level_tier)]
#[wire_transient(chroma)]
pub struct Av01CodecStringParams {
    pub profile: Av1Profile,
    pub level: Av1Level,
    pub tier: Av1Tier,
    pub bit_depth: Av1BitDepth,
    pub mono_chrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub chroma_sample_position: Av1ChromaSamplePosition,
    pub color_primaries: CicpColorPrimaries,
    pub transfer_characteristics: CicpTransferCharacteristics,
    pub matrix_coefficients: CicpMatrixCoefficients,
    pub full_range: bool,
}

impl TryFrom<&Av1CodecConfigurationRecord> for Av01CodecStringParams {
    type Error = Av1CodecError;

    fn try_from(rec: &Av1CodecConfigurationRecord) -> Av1CodecResult<Self> {
        let (cp, tc, mc, fr) = rec.parse_sequence_header()?.map_or(
            (
                CicpColorPrimaries::Unspecified,
                CicpTransferCharacteristics::Unspecified,
                CicpMatrixCoefficients::Unspecified,
                false,
            ),
            |s| {
                (
                    s.color_config.color_primaries,
                    s.color_config.transfer_characteristics,
                    s.color_config.matrix_coefficients,
                    s.color_config.color_range,
                )
            },
        );
        Ok(Self {
            profile: rec.seq_profile,
            level: rec.seq_level_idx_0,
            tier: rec.seq_tier_0,
            bit_depth: rec.bit_depth,
            mono_chrome: rec.mono_chrome,
            subsampling_x: rec.chroma_subsampling_x,
            subsampling_y: rec.chroma_subsampling_y,
            chroma_sample_position: rec.chroma_sample_position,
            color_primaries: cp,
            transfer_characteristics: tc,
            matrix_coefficients: mc,
            full_range: fr,
        })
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
    /// Formats the suffix after `"av01."`, e.g. `"0.08M.08.0.110.01.01.01.0"` or short `"0.08M.08"` when default 4:2:0 CICP unspecified.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let is_default_tail = !self.mono_chrome
            && self.subsampling_x
            && self.subsampling_y
            && self.chroma_sample_position == Av1ChromaSamplePosition::Unknown
            && self.color_primaries == CicpColorPrimaries::Unspecified
            && self.transfer_characteristics == CicpTransferCharacteristics::Unspecified
            && self.matrix_coefficients == CicpMatrixCoefficients::Unspecified
            && !self.full_range;
        if is_default_tail {
            write!(
                f,
                "{}.{:02}{}.{:02}",
                self.profile.as_u8(),
                self.level.get(),
                self.tier.as_char(),
                self.bit_depth.as_u8()
            )
        } else {
            write!(
                f,
                "{}.{:02}{}.{:02}.{}.{}{}{}.{:02}.{:02}.{:02}.{}",
                self.profile.as_u8(),
                self.level.get(),
                self.tier.as_char(),
                self.bit_depth.as_u8(),
                u8::from(self.mono_chrome),
                u8::from(self.subsampling_x),
                u8::from(self.subsampling_y),
                self.chroma_sample_position.as_u8(),
                self.color_primaries.as_u8(),
                self.transfer_characteristics.as_u8(),
                self.matrix_coefficients.as_u8(),
                u8::from(self.full_range),
            )
        }
    }
}

impl FromStr for Av01CodecStringParams {
    type Err = Av1CodecError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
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
            let flag = |c: &mut C, field, token: &'a str| {
                c.try_map_uint_str(field, token, |s| match s {
                    "0" => Ok((0, false)),
                    "1" => Ok((1, true)),
                    _ => Err(TextFieldError::invalid(field, root, s)),
                })
            };
            let profile = parts.required(c);
            let profile = c.map_decimal_byte(f.profile, profile, Av1Profile::try_from_u8)?;
            let lt = parts.required(c);
            triple(c, f.level_tier, lt)?;
            let level = c.map_decimal_byte(f.level, &lt[..2], Av1Level::try_new)?;
            let tier = c.try_map_str(f.tier, &lt[2..], |s| {
                let tier = match s {
                    "M" | "m" => Av1Tier::Main,
                    "H" | "h" => Av1Tier::High,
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
            let bit_depth = c.map_decimal_byte(f.bit_depth, depth, Av1BitDepth::try_from_u8)?;
            let mut out = Self {
                profile,
                level,
                tier,
                bit_depth,
                mono_chrome: false,
                subsampling_x: profile == Av1Profile::Main,
                subsampling_y: profile == Av1Profile::Main,
                chroma_sample_position: Av1ChromaSamplePosition::Unknown,
                color_primaries: CicpColorPrimaries::Unspecified,
                transfer_characteristics: CicpTransferCharacteristics::Unspecified,
                matrix_coefficients: CicpMatrixCoefficients::Unspecified,
                full_range: false,
            };
            if let Some(token) = parts.next(c) {
                out.mono_chrome = flag(c, f.mono_chrome, token)?;
            }
            if let Some(cs) = parts.next(c) {
                triple(c, f.chroma, cs)?;
                out.subsampling_x = flag(c, f.subsampling_x, &cs[..1])?;
                out.subsampling_y = flag(c, f.subsampling_y, &cs[1..2])?;
                out.chroma_sample_position = c.map_decimal_byte(
                    f.chroma_sample_position,
                    &cs[2..],
                    Av1ChromaSamplePosition::try_from_u8,
                )?;
            }
            if let Some(token) = parts.next(c) {
                out.color_primaries = c.decimal_byte::<_, Self::Error>(f.color_primaries, token)?;
            }
            if let Some(token) = parts.next(c) {
                out.transfer_characteristics =
                    c.decimal_byte::<_, Self::Error>(f.transfer_characteristics, token)?;
            }
            if let Some(token) = parts.next(c) {
                out.matrix_coefficients =
                    c.decimal_byte::<_, Self::Error>(f.matrix_coefficients, token)?;
            }
            if let Some(token) = parts.next(c) {
                out.full_range = flag(c, f.full_range, token)?;
            }
            parts.finish(c, f.extra)?;
            Ok(out)
        })
    }
}
