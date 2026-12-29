//! ISO/IEC 13818-7 §6.2, tables 2–7. ADTS frames carry one to four
//! raw_data_block()s. Only protected multi-block frames signal their boundaries.

mod output;
pub use output::AdtsConfig;

use wire_codec::{
    BitCursor, BitEncode, BitWrite, ByteCursor, ByteReader, ByteWriter, FieldSpec, MsbBitReader,
    MsbBitWriter, StructSchema, SyntaxNode, WireEncode, WireInspect, WireSchema,
};

use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::AacVersion,
    mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, indexed_channels,
        sampling_frequency_index::{KnownFrequencyIndex, SamplingFrequencyIndex},
    },
    mpeg4_configuration::program_config_element::{ObjectType, ProgramConfigElement},
    raw_data_block::{ElementKind, RawDataBlockPrefix},
};

/// ADTS fixed and variable frame header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_13818_7_2004, syntax = "6.2", semantics = "6.2")]
#[wire_scope(
    adts_fixed_header,
    clause = "6.2.1",
    doc = "Fixed 28-bit ADTS header fields constant across frames of a stream."
)]
#[wire_scope(
    adts_variable_header,
    clause = "6.2.2",
    doc = "Variable 28-bit ADTS header fields that may change per frame."
)]
#[wire_transient(
    syncword,
    hex,
    clause = "6.2.1",
    constraint = "6.2.1",
    note = "Must be 0xFFF (12 one bits).",
    doc = "12-bit frame synchronization word."
)]
#[wire_transient(
    layer,
    clause = "6.2.1",
    constraint = "6.2.1",
    note = "Must be 0 for AAC.",
    doc = "2-bit MPEG layer indicator."
)]
pub struct AdtsHeader {
    /// MPEG identifier: 1 for MPEG-2 AAC, 0 for MPEG-4 AAC.
    #[wire(
        clause = "6.2.1",
        reference(spec = media_standards::ISO_14496_3_2019, role = semantics)
    )]
    pub id: bool,
    /// 1 when no 16-bit CRC error-check words follow the header or blocks, 0 when CRC protection is present.
    #[wire(clause = "6.2.1")]
    pub protection_absent: bool,
    /// MPEG-2 AAC profile (0=Main, 1=LC, 2=SSR) or MPEG-4 audioObjectType minus 1.
    #[wire(
        clause = "6.2.1",
        reference(spec = media_standards::ISO_14496_3_2019, role = semantics)
    )]
    pub profile: u8,
    /// 4-bit index into the AAC sampling frequency table; escape (15) and reserved (13..=14) are invalid in ADTS.
    #[wire(clause = "6.2.1", values = SamplingFrequencyIndex)]
    pub sampling_frequency_index: KnownFrequencyIndex,
    /// 1-bit private flag reserved for application use and ignored by decoders.
    #[wire(clause = "6.2.1")]
    pub private_bit: bool,
    /// 3-bit channel layout index (1..=7), or 0 when channels are defined by an in-band PCE.
    #[wire(
        clause = "6.2.1",
        reference(spec = media_standards::ISO_14496_3_2019, clause = "1.6.3.5", role = semantics)
    )]
    pub channel_configuration: u8,
    /// 1-bit flag indicating original (0) or copy (1), carrying no decoding semantics.
    #[wire(clause = "6.2.1")]
    pub original_copy: bool,
    /// 1-bit home-use flag carrying no decoding semantics.
    #[wire(clause = "6.2.1")]
    pub home: bool,
    /// Next serial bit of the 72-bit copyright identification message.
    #[wire(clause = "6.2.2")]
    pub copyright_identification_bit: bool,
    /// 1 when copyright_identification_bit is the first bit of a new copyright identification message.
    #[wire(clause = "6.2.2")]
    pub copyright_identification_start: bool,
    /// 13-bit total ADTS frame length in bytes.
    #[wire(
        unit = "bytes",
        clause = "6.2.2",
        constraint = "6.2.2",
        note = "Includes fixed/variable headers, optional CRCs and position table, and all raw data blocks."
    )]
    pub aac_frame_length: usize,
    /// 11-bit decoder bit-reservoir fullness in units of 32 bits per channel.
    #[wire(clause = "6.2.2", note = "0x7FF indicates a variable-bitrate stream.")]
    pub adts_buffer_fullness: u16,
    /// 2-bit count of raw_data_block() payloads in this frame minus 1.
    #[wire(
        clause = "6.2.2",
        note = "Actual block count is value + 1 (1 to 4 blocks)."
    )]
    pub number_of_raw_data_blocks_in_frame: u8,
}

impl AacVersion {
    fn from_adts_id(id: bool) -> Self {
        if id { Self::Mpeg2 } else { Self::Mpeg4 }
    }
}

fn check_program(
    profile: ObjectType,
    frequency: KnownFrequencyIndex,
    pce: &ProgramConfigElement,
) -> AACCodecResult<()> {
    if pce.object_type != profile || pce.sampling_frequency_index != frequency.index() {
        return Err(AACCodecError::InvalidSyntax(
            "ADTS and program configuration disagree",
        ));
    }
    Ok(())
}

// A byte-aligned PCE must still leave space for every ID_END and its padding.
fn check_program_tail(remaining: usize, blocks: usize) -> AACCodecResult<()> {
    if remaining < blocks {
        return Err(AACCodecError::InvalidSyntax(
            "ADTS program leaves no room for raw data blocks",
        ));
    }
    Ok(())
}

impl AdtsHeader {
    pub const LEN: usize = 7;
    const MAX_FRAME_LEN: usize = (1 << 13) - 1;
    const VBR_FULLNESS: u16 = (1 << 11) - 1;

    /// Recognize the syncword and zero layer bits before checking the rest of a header.
    pub fn has_syncword(bytes: &[u8]) -> bool {
        matches!(bytes, [0xff, next, ..] if next & 0xf6 == 0xf0)
    }

    pub(crate) fn version(self) -> AacVersion {
        AacVersion::from_adts_id(self.id)
    }

    fn checked_profile(self) -> AACCodecResult<ObjectType> {
        ObjectType::from_profile(self.profile, self.version())
    }

    /// Decoder configuration with default GA flags. A program config element
    /// would require more than the two bytes derivable from the ADTS header.
    pub fn audio_specific_config(self) -> Option<[u8; 2]> {
        self.indexed_config(self.checked_profile().ok()?)
    }

    fn indexed_config(self, profile: ObjectType) -> Option<[u8; 2]> {
        let rate = u8::from(self.sampling_frequency_index);
        let channels = self.channel_configuration;
        if !(1..=7).contains(&channels) {
            return None;
        }
        Some([
            ((u8::from(profile) + 1) << 3) | (rate >> 1),
            (rate << 7) | (channels << 3),
        ])
    }

    /// Resolve a configuration from one complete headerless raw data block.
    /// A zero channel index requires a leading program configuration. Its
    /// byte alignment in ASC differs from its alignment after ID_PCE.
    /// When no new PCE is present the caller retains the prior configuration.
    pub fn audio_specific_config_with_pce(
        self,
        raw_data_block: &[u8],
    ) -> AACCodecResult<Option<Vec<u8>>> {
        self.config_from_payload(raw_data_block, 1)
    }

    fn config_from_payload(
        self,
        raw_data_block: &[u8],
        blocks: usize,
    ) -> AACCodecResult<Option<Vec<u8>>> {
        let profile = self.checked_profile()?;
        if self.channel_configuration != 0 {
            return Ok(self.indexed_config(profile).map(Vec::from));
        }
        let mut b = MsbBitReader::new(raw_data_block);
        if RawDataBlockPrefix::read_kind(&mut b)? != ElementKind::ProgramConfig {
            return Ok(None);
        }
        let pce = ProgramConfigElement::decode_for(&mut b, self.version())?;
        check_program(profile, self.sampling_frequency_index, &pce)?;
        check_program_tail(b.remaining_bits() / 8, blocks)?;
        let mut writer = MsbBitWriter::with_capacity(16);
        writer.write_bits(5, u64::from(u8::from(profile)) + 1)?;
        writer.write_bits(4, u64::from(u8::from(self.sampling_frequency_index)))?;
        // channelConfiguration 0 followed by three default GA flags.
        writer.write_bits(7, 0)?;
        pce.encode_bits(&mut writer)?;
        Ok(Some(writer.into_bytes().to_vec()))
    }

    /// Read the fixed and variable headers only, even when the frame is incomplete.
    pub fn parse(bytes: &[u8]) -> AACCodecResult<Self> {
        Self::read(&mut ByteReader::new(bytes), false)
    }

    fn read<C: ByteCursor>(c: &mut C, check_length: bool) -> AACCodecResult<Self> {
        let field = AdtsFrame::F.header;
        if c.remaining() < Self::LEN {
            // Keep all complete prefix fields and mark the first short one.
            return c.msb_bits(field, c.remaining(), |b| Self::read_bits(b, check_length));
        }
        c.msb_fields::<7, _, _, _, _>(field, |b| Self::read_bits(b, check_length))
    }

    fn read_bits<B: BitCursor>(b: &mut B, check_length: bool) -> AACCodecResult<Self> {
        let f = &Self::F;
        let (
            id,
            protection_absent,
            profile,
            sampling_frequency_index,
            private_bit,
            channel_configuration,
            original_copy,
            home,
        ) = b.scope(f.adts_fixed_header, |b| -> AACCodecResult<_> {
            b.try_map_bits(f.syncword, 12, |word| match word {
                0xfff => Ok(()),
                _ => Err(AACCodecError::InvalidSyntax("missing ADTS syncword")),
            })?;
            let id = b.bit(f.id)?;
            b.try_map_bits(f.layer, 2, |layer| match layer {
                0 => Ok(()),
                _ => Err(AACCodecError::InvalidSyntax("ADTS layer must be zero")),
            })?;
            Ok((
                id,
                b.bit(f.protection_absent)?,
                u8::from(b.try_map_bits(f.profile, 2, |v| {
                    ObjectType::from_profile(v as u8, AacVersion::from_adts_id(id))
                })?),
                b.try_map_bits(f.sampling_frequency_index, 4, |index| {
                    KnownFrequencyIndex::try_from(index as u8)
                })?,
                b.bit(f.private_bit)?,
                b.u8_bits(f.channel_configuration, 3)?,
                b.bit(f.original_copy)?,
                b.bit(f.home)?,
            ))
        })?;
        b.scope(f.adts_variable_header, |b| {
            let h = Self {
                id,
                protection_absent,
                profile,
                sampling_frequency_index,
                private_bit,
                channel_configuration,
                original_copy,
                home,
                copyright_identification_bit: b.bit(f.copyright_identification_bit)?,
                copyright_identification_start: b.bit(f.copyright_identification_start)?,
                aac_frame_length: b.u16_bits(f.aac_frame_length, 13)? as usize,
                adts_buffer_fullness: b.u16_bits(f.adts_buffer_fullness, 11)?,
                number_of_raw_data_blocks_in_frame: b
                    .u8_bits(f.number_of_raw_data_blocks_in_frame, 2)?,
            };
            // A header-only parse keeps the declared boundary available for
            // recovery. A complete frame must accommodate every block and CRC.
            if check_length
                && h.aac_frame_length
                    < h.payload_offset() + h.block_count() * h.minimum_block_size()
            {
                return Err(b.field_error(
                    f.aac_frame_length,
                    AACCodecError::InvalidSyntax(
                        "ADTS frame too short for its block count and CRCs",
                    ),
                ));
            }
            Ok(h)
        })
    }

    /// Whether two headers describe the same AAC program context. Transport
    /// properties like protection, fullness and frame length can change.
    pub fn same_audio_config(self, other: Self) -> bool {
        self.id == other.id
            && self.profile == other.profile
            && self.sampling_frequency_index == other.sampling_frequency_index
            && self.channel_configuration == other.channel_configuration
    }

    /// Core samples per channel, before any implicit SBR upsampling.
    pub fn samples_per_frame(self) -> u32 {
        1024 * self.block_count() as u32
    }

    pub fn block_count(self) -> usize {
        usize::from(self.number_of_raw_data_blocks_in_frame) + 1
    }

    /// First raw_data_block(), past the optional position table and header CRC.
    pub fn payload_offset(self) -> usize {
        if self.protection_absent {
            Self::LEN
        } else {
            Self::LEN + 2 * self.block_count()
        }
    }

    /// Number of blocks in the first delimited payload range.
    fn leading_block_count(self) -> usize {
        if self.protection_absent {
            self.block_count()
        } else {
            1
        }
    }

    fn minimum_block_size(self) -> usize {
        // ID_END and alignment occupy one byte, plus an optional 16-bit CRC.
        if !self.protection_absent && self.block_count() > 1 {
            3
        } else {
            1
        }
    }

    pub fn channels(self) -> Option<u16> {
        // An ADTS header has only three bits and carries no PCE.
        if self.channel_configuration > 7 {
            return None;
        }
        indexed_channels(self.channel_configuration).map(u16::from)
    }

    /// Build an MPEG-4 VBR header for a single complete, nonempty raw block.
    /// The length must already include any leading program configuration.
    /// Use [`AdtsConfig::encode_access_unit`] to supply one from ASC.
    pub fn from_asc(asc: &AudioSpecificConfig, raw_payload_len: usize) -> AACCodecResult<Self> {
        AdtsConfig::try_from(asc)?.header(raw_payload_len)
    }

    /// Encode this 7-byte header into a fixed array after range validation.
    pub fn to_bytes(self) -> AACCodecResult<[u8; Self::LEN]> {
        self.checked_profile()?;
        if self.channel_configuration > 7 {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS channel configuration exceeds 3-bit range",
            ));
        }
        if !(Self::LEN..=Self::MAX_FRAME_LEN).contains(&self.aac_frame_length) {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS frame length out of 13-bit range",
            ));
        }
        if self.adts_buffer_fullness > Self::VBR_FULLNESS {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS buffer fullness exceeds 11-bit range",
            ));
        }
        if self.number_of_raw_data_blocks_in_frame > 3 {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS block count exceeds 2-bit range",
            ));
        }
        let len = self.aac_frame_length;
        let fullness = self.adts_buffer_fullness;
        Ok([
            0xff,
            0xf0 | (u8::from(self.id) << 3) | u8::from(self.protection_absent),
            ((self.profile & 0x03) << 6)
                | (u8::from(self.sampling_frequency_index) << 2)
                | (u8::from(self.private_bit) << 1)
                | ((self.channel_configuration >> 2) & 0x01),
            ((self.channel_configuration & 0x03) << 6)
                | (u8::from(self.original_copy) << 5)
                | (u8::from(self.home) << 4)
                | (u8::from(self.copyright_identification_bit) << 3)
                | (u8::from(self.copyright_identification_start) << 2)
                | (((len >> 11) as u8) & 0x03),
            ((len >> 3) & 0xff) as u8,
            (((len & 0x07) as u8) << 5) | (((fullness >> 6) as u8) & 0x1f),
            (((fullness & 0x3f) as u8) << 2) | (self.number_of_raw_data_blocks_in_frame & 0x03),
        ])
    }
}

impl WireEncode for AdtsHeader {
    type Error = AACCodecError;

    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let bytes = self.to_bytes()?;
        w.transaction(|w| {
            w.write_slice(&bytes);
            Ok(())
        })
    }

    fn encoded_size_hint(&self) -> usize {
        Self::LEN
    }
}

/// ADTS transport frame carrying fixed/variable headers, optional CRCs, and 1 to 4 raw data blocks.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "adts_frame",
    spec = media_standards::ISO_13818_7_2004,
    syntax = "6.2",
    semantics = "6.2"
)]
#[wire_scope(
    adts_header_error_check,
    doc = "Multi-block ADTS error-check header carrying block offsets and the header CRC."
)]
#[wire_scope(
    position,
    doc = "One 16-bit raw_data_block_position entry in adts_header_error_check."
)]
#[wire_scope(
    block,
    doc = "One raw_data_block and its trailing 16-bit CRC in a protected multi-block ADTS frame."
)]
#[wire_scope(
    raw_data_block,
    clause = "8.2.1",
    reference(spec = media_standards::ISO_14496_3_2019, clause = "4.4.2.1", role = syntax),
    doc = "One coded AAC raw_data_block() payload."
)]
#[wire_scope(
    raw_data_blocks,
    local,
    doc = "Groups unprotected blocks whose individual boundaries require entropy decoding."
)]
#[wire_transient(
    coded_blocks,
    local,
    doc = "Combined block payload retained until individual block boundaries are known."
)]
pub struct AdtsFrame {
    /// Fixed and variable 7-byte ADTS header.
    pub header: AdtsHeader,
    /// 16-bit byte offset of each subsequent raw_data_block() relative to block 0.
    #[wire(
        unit = "bytes",
        constraint = "6.2",
        note = "Cumulative byte offset from the start of block 0, including preceding block CRCs."
    )]
    pub raw_data_block_position: [Option<u16>; 3],
    /// 16-bit ADTS error-check CRC word.
    #[wire(
        hex,
        note = "16-bit CRC (generator 0x18005) protecting the ADTS header and, for single-block frames, the raw_data_block."
    )]
    pub crc_check: Option<u16>,
    /// 16-bit per-block CRC word from adts_raw_data_block_error_check().
    #[wire(
        hex,
        note = "16-bit CRC (generator 0x18005) protecting the preceding raw_data_block() in a multi-block frame."
    )]
    pub raw_data_block_crc: [Option<u16>; 4],
}

impl AdtsFrame {
    /// Parse one frame from the front of a stream without copying its payload.
    pub fn parse(bytes: &[u8]) -> AACCodecResult<Self> {
        Self::decode_wire(&mut ByteReader::new(bytes))
    }

    /// Extract decoder configuration, bounding any program to the first
    /// delimited payload range. A missing program can be inherited only
    /// from the same continuous stream and matching fixed header.
    pub fn audio_specific_config(&self, bytes: &[u8]) -> AACCodecResult<Option<Vec<u8>>> {
        self.header.config_from_payload(
            self.leading_payload(bytes)?,
            self.header.leading_block_count(),
        )
    }

    /// Data starting at the first syntactic element of this frame. A leading
    /// PCE must not consume a block CRC, a later indexed block or another
    /// frame. Unprotected blocks have no individual byte offsets.
    fn leading_payload<'a>(&self, frame: &'a [u8]) -> AACCodecResult<&'a [u8]> {
        let header = self.header;
        let short = AACCodecError::InvalidSyntax("invalid ADTS payload range");
        let payload = frame
            .get(header.payload_offset()..header.aac_frame_length)
            .ok_or(short)?;
        if header.protection_absent || header.block_count() == 1 {
            return Ok(payload);
        }
        self.raw_data_block_position[0]
            .and_then(|pos| usize::from(pos).checked_sub(2))
            .and_then(|len| payload.get(..len))
            .ok_or(AACCodecError::InvalidSyntax(
                "invalid ADTS first block position",
            ))
    }

    /// Scopes that a decoder can replace with their fully traced AAC syntax.
    pub fn is_contextual(node: &SyntaxNode) -> bool {
        let f = &Self::F;
        node.desc == f.raw_data_block.descriptor()
            || node.desc == f.raw_data_blocks.descriptor()
            || node.desc == f.block.descriptor()
    }

    pub(crate) fn read_envelope(c: &mut impl ByteCursor) -> AACCodecResult<Self> {
        let f = &Self::F;
        let header = AdtsHeader::read(c, true)?;
        let count = header.block_count();
        let mut frame = Self {
            header,
            raw_data_block_position: [None; 3],
            crc_check: None,
            raw_data_block_crc: [None; 4],
        };
        let len = header.aac_frame_length - header.payload_offset();
        let block_crcs = !header.protection_absent && count > 1;
        let minimum_block_size = header.minimum_block_size();
        if !block_crcs {
            if !header.protection_absent {
                frame.crc_check = Some(c.u16_be(f.crc_check)?);
            }
            return Ok(frame);
        }

        c.scope(f.adts_header_error_check, |c| -> AACCodecResult<()> {
            let mut previous = 0;
            for i in 1..count {
                let offset = c.scope_indexed(f.position, i as u32, |c| {
                    c.try_map_u16_be(f.raw_data_block_position, |pos| {
                        // Each interval includes its trailing two-byte CRC.
                        let earliest = previous + minimum_block_size;
                        let latest = len - minimum_block_size * (count - i);
                        if !(earliest..=latest).contains(&usize::from(pos)) {
                            return Err(AACCodecError::InvalidSyntax(
                                "invalid ADTS raw data block position",
                            ));
                        }
                        Ok(pos)
                    })
                })?;
                frame.raw_data_block_position[i - 1] = Some(offset);
                previous = usize::from(offset);
            }
            frame.crc_check = Some(c.u16_be(f.crc_check)?);
            Ok(())
        })?;

        Ok(frame)
    }

    /// The validated position table includes each preceding block's CRC.
    pub(crate) fn protected_len(&self, index: usize) -> usize {
        let offset = |i: usize| {
            self.raw_data_block_position
                .get(i)
                .copied()
                .flatten()
                .map_or(
                    self.header.aac_frame_length - self.header.payload_offset(),
                    usize::from,
                )
        };
        let start = index.checked_sub(1).map_or(0, offset);
        offset(index) - start - 2
    }
}

fn payload<C: ByteCursor>(c: &mut C, field: FieldSpec, len: usize) -> AACCodecResult<()> {
    if C::TRACING {
        c.bytes(field, len)?;
    } else {
        c.advance(field, len)?;
    }
    Ok(())
}

impl WireInspect for AdtsFrame {
    type Error = AACCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> AACCodecResult<Self> {
        let f = &Self::F;
        let mut frame = Self::read_envelope(c)?;
        let header = frame.header;
        let count = header.block_count();
        let len = header.aac_frame_length - header.payload_offset();
        if count == 1 {
            c.sub_bytes(f.raw_data_block, len, RawDataBlockPrefix::decode_wire)?;
        } else if header.protection_absent {
            // Only the AAC grammar can locate the individual ID_END markers.
            c.sub_bytes(f.raw_data_blocks, len, |c| payload(c, f.coded_blocks, len))?;
        } else {
            for i in 0..count {
                let crc = c.scope_indexed(f.block, i as u32, |c| -> AACCodecResult<u16> {
                    c.sub_bytes(
                        f.raw_data_block,
                        frame.protected_len(i),
                        RawDataBlockPrefix::decode_wire,
                    )?;
                    Ok(c.u16_be(f.raw_data_block_crc)?)
                })?;
                frame.raw_data_block_crc[i] = Some(crc);
            }
        }
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use crate::mpeg4_configuration::audio_specific_config::sampling_frequency_index::SamplingFrequency;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, WireCodecError};

    use super::*;

    const SINGLE: [u8; 9] = [0xff, 0xf1, 0x4c, 0x80, 0x01, 0x3f, 0xfc, 0xaa, 0xbb];
    const MULTI: [u8; 20] = [
        0xff, 0xf0, 0x4c, 0x80, 0x02, 0x9f, 0xfd, 0, 4, 0x12,
        0x34, // block 1 starts four bytes after block 0, header CRC
        0xa0, 0xa1, 0xaa, 0xbb, // block 0 and CRC
        0xb0, 0xb1, 0xb2, 0xcc, 0xdd, // block 1 and CRC
    ];

    #[test]
    fn adts_config_for_an_individual_block_does_not_require_sibling_payload() {
        let frame = [
            0xff, 0xf1, 0x8c, 0, 1, 0xff, 0xfd, 0xa1, 0x18, 0x80, 0, 0, 0, 0, 0xe0,
        ];
        let envelope = AdtsFrame::parse(&frame).unwrap();
        let first = &frame[AdtsHeader::LEN..];
        assert!(
            envelope
                .header
                .audio_specific_config_with_pce(first)
                .unwrap()
                .is_some()
        );
        assert!(envelope.audio_specific_config(&frame).is_err());
    }

    #[test]
    fn seven_byte_header_uses_exact_bit_spans_and_stops_at_frame_end() {
        let stream = [SINGLE.as_slice(), MULTI.as_slice()].concat();
        assert!(AdtsHeader::has_syncword(&stream));
        assert!(!AdtsHeader::has_syncword(&[0xff, 0xf6]));
        assert!(matches!(
            AdtsFrame::inspect_slice(&stream).parsed,
            Err(AACCodecError::Wire(WireCodecError::TrailingBytes(n))) if n == MULTI.len()
        ));
        let expected = AdtsFrame::parse(&stream).unwrap();
        let (report, suffix) = AdtsFrame::inspect_prefix(stream.into());
        let frame = report.parsed.unwrap();
        assert_eq!(frame, expected);
        assert_eq!(&suffix[..], MULTI.as_slice());
        assert!(report.tree.diagnostics.is_empty());
        assert_eq!(frame.header.audio_specific_config(), Some([0x11, 0x90]));
        assert_eq!(
            AdtsHeader {
                channel_configuration: 0,
                ..frame.header
            }
            .audio_specific_config(),
            None
        );
        assert_eq!(frame.header.sampling_frequency_index.hz(), 48_000);
        assert_eq!(frame.header.channels(), Some(2));
        assert_eq!(frame.header.payload_offset(), 7);
        assert_eq!(frame.header.adts_buffer_fullness, 0x7ff);
        assert_eq!(report.tree.root().unwrap().span.byte_range(), 0..9);
        for (name, start, bits) in [
            ("header.adts_fixed_header", 0, 28),
            ("syncword", 0, 12),
            ("profile", 16, 2),
            ("sampling_frequency_index", 18, 4),
            ("channel_configuration", 23, 3),
            ("header.adts_variable_header", 28, 28),
            ("aac_frame_length", 30, 13),
            ("adts_buffer_fullness", 43, 11),
            ("number_of_raw_data_blocks_in_frame", 54, 2),
            ("raw_data_block", 56, 16),
            ("raw_data_block.first_element.id_syn_ele", 56, 3),
            ("raw_data_block.first_element.element_instance_tag", 59, 4),
            ("raw_data_block.coded_data", 64, 8),
        ] {
            let node = report.tree.find_by_path(name).unwrap();
            assert_eq!(node.span.start.to_wire_bits(), start, "{name}");
            assert_eq!(node.span.effective_bits, bits, "{name}");
        }
        let rate = report
            .tree
            .find_by_path("sampling_frequency_index")
            .unwrap();
        assert_eq!(rate.value, SyntaxValue::UInt(3));
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(2, 5)),
            BitHit::Node(rate.id)
        );
        assert_eq!(rate.value_info().unwrap().label, "48000 Hz");
        let rate_refs: Vec<_> = rate.semantics().refs().map(|r| r.citation()).collect();
        assert!(rate_refs.contains(&"ISO/IEC 13818-7 §6.2.1".to_owned()));
        assert!(rate_refs.contains(&"ISO/IEC 14496-3 Table 1.22".to_owned()));
        let sync = report.tree.find_by_path("syncword").unwrap();
        assert_eq!(
            sync.desc.semantics.note,
            Some("Must be 0xFFF (12 one bits).")
        );
        assert!(
            sync.semantics()
                .refs()
                .any(|r| r.citation() == "ISO/IEC 13818-7 §6.2.1")
        );
        let len_node = report.tree.find_by_path("aac_frame_length").unwrap();
        assert_eq!(len_node.desc.unit, Some("bytes"));
        assert!(
            len_node
                .semantics()
                .refs()
                .any(|r| r.citation() == "ISO/IEC 13818-7 §6.2.2")
        );
    }

    #[test]
    fn protected_frame_separates_positions_and_crcs_from_compressed_bytes() {
        let report = AdtsFrame::inspect_slice(&MULTI);
        let frame = report.parsed.unwrap();
        assert_eq!(frame, AdtsFrame::parse(&MULTI).unwrap());
        assert_eq!(frame.header.payload_offset(), 11);
        assert_eq!(frame.raw_data_block_position, [Some(4), None, None]);
        assert_eq!(frame.crc_check, Some(0x1234));
        assert_eq!(
            frame.raw_data_block_crc,
            [Some(0xaabb), Some(0xccdd), None, None]
        );
        for (path, range) in [
            ("position[1].raw_data_block_position", 7..9),
            ("adts_header_error_check.crc_check", 9..11),
            ("block[0].raw_data_block", 11..13),
            ("block[0].raw_data_block_crc", 13..15),
            ("block[1].raw_data_block", 15..18),
            ("block[1].raw_data_block_crc", 18..20),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), range, "{path}");
            let leaf = if path.ends_with(".raw_data_block") {
                report
                    .tree
                    .find_by_path(&format!("{path}.first_element.id_syn_ele"))
                    .unwrap()
            } else {
                node
            };
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(leaf.id)
            );
        }
    }

    #[test]
    fn four_blocks_use_cumulative_offsets_and_the_declared_end() {
        let mut bytes = [
            0xff, 0xf0, 0x4c, 0x80, 3, 0x7f, 0xff, 0, 3, 0, 6, 0, 9, 0, 1, 0xe0, 0, 2, 0xe0, 0, 3,
            0xe0, 0, 4, 0xe0, 0, 5,
        ];
        let report = AdtsFrame::inspect_slice(&bytes);
        let frame = report.parsed.unwrap();
        assert_eq!(frame.header.payload_offset(), 15);
        assert_eq!(
            frame.raw_data_block_crc,
            [Some(2), Some(3), Some(4), Some(5)]
        );
        let last = report.tree.find_by_path("block[3].raw_data_block").unwrap();
        assert_eq!(last.span.byte_range(), 24..25);
        bytes[10] = 3;
        let bad = AdtsFrame::inspect_slice(&bytes);
        assert!(bad.parsed.is_err());
        assert_eq!(bad.tree.diagnostics[0].span.byte_range(), 9..11);
    }

    #[test]
    fn optional_single_crc_and_unprotected_multiple_blocks_do_not_change_payload_bytes() {
        let crc = [
            0xff, 0xf0, 0x4c, 0x80, 1, 0x7f, 0xfc, 0x12, 0x34, 0xaa, 0xbb,
        ];
        let report = AdtsFrame::inspect_slice(&crc);
        assert_eq!(report.parsed.unwrap().crc_check, Some(0x1234));
        assert_eq!(
            report
                .tree
                .find_by_path("raw_data_block")
                .unwrap()
                .span
                .byte_range(),
            9..11
        );
        let mut two = SINGLE;
        two[6] |= 1;
        let report = AdtsFrame::inspect_slice(&two);
        assert_eq!(report.parsed.unwrap().header.block_count(), 2);
        assert!(report.tree.find_by_path("raw_data_block").is_none());
        assert_eq!(
            report
                .tree
                .find_by_path("raw_data_blocks")
                .unwrap()
                .span
                .byte_range(),
            7..9
        );
    }

    #[test]
    fn all_short_prefixes_retain_their_truncation_diagnostic() {
        for len in 0..MULTI.len() {
            let short = &MULTI[..len];
            let report = AdtsFrame::inspect_slice(short);
            assert!(report.parsed.is_err() && AdtsFrame::parse(short).is_err());
            let root = report.tree.root().unwrap();
            assert_eq!(root.status, NodeStatus::Truncated, "prefix {len}");
            assert_eq!(root.span.byte_range(), 0..len);
            assert_eq!(report.tree.diagnostics.len(), 1);
            if len >= 3 {
                assert!(
                    report
                        .tree
                        .find_by_path("sampling_frequency_index")
                        .is_some()
                );
            }
        }
    }

    #[test]
    fn too_short_frame_points_at_length_and_retains_the_header_for_recovery() {
        for (bytes, len) in [(SINGLE.as_slice(), 7usize), (MULTI.as_slice(), 16)] {
            let mut bytes = bytes.to_vec();
            bytes[4] = (len >> 3) as u8;
            bytes[5] = (bytes[5] & 0x1f) | ((len & 7) << 5) as u8;
            assert_eq!(AdtsHeader::parse(&bytes).unwrap().aac_frame_length, len);
            let report = AdtsFrame::inspect_slice(&bytes);
            assert!(report.parsed.is_err() && AdtsFrame::parse(&bytes).is_err());
            let field = report.tree.find_by_path("aac_frame_length").unwrap();
            assert_eq!(field.status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics.len(), 1);
            assert_eq!(report.tree.diagnostics[0].node_id, field.id);
            assert_eq!(report.tree.diagnostics[0].span, field.span);
            assert_eq!(field.span.start.to_wire_bits(), 30);
            assert_eq!(field.span.effective_bits, 13);
        }
    }

    #[test]
    fn only_mpeg4_can_signal_long_term_prediction_in_adts() {
        for mpeg2 in [false, true] {
            for profile in 0..=3 {
                let mut raw = SINGLE;
                raw[1] |= u8::from(mpeg2) << 3;
                raw[2] = (raw[2] & 0x3f) | (profile << 6);
                let header = AdtsHeader {
                    id: mpeg2,
                    profile,
                    ..AdtsHeader::parse(&SINGLE).unwrap()
                };
                let report = AdtsFrame::inspect_slice(&raw);
                let field = report.tree.find_by_path("profile").unwrap();
                assert_eq!(field.value, SyntaxValue::UInt(profile.into()));
                assert_eq!(field.span.start.to_wire_bits(), 16);
                assert_eq!(field.span.end.to_wire_bits(), 18);
                if mpeg2 && profile == 3 {
                    for error in [
                        AdtsHeader::parse(&raw).unwrap_err(),
                        report.parsed.unwrap_err(),
                        header.to_bytes().unwrap_err(),
                        header.audio_specific_config_with_pce(&[]).unwrap_err(),
                        AdtsHeader {
                            channel_configuration: 0,
                            ..header
                        }
                        .audio_specific_config_with_pce(&[])
                        .unwrap_err(),
                    ] {
                        assert!(matches!(
                            error,
                            AACCodecError::InvalidSyntax("reserved MPEG-2 AAC profile")
                        ));
                    }
                    assert_eq!(field.status, NodeStatus::Invalid);
                    assert_eq!(report.tree.diagnostics[0].node_id, field.id);
                    assert!(header.audio_specific_config().is_none());
                } else {
                    assert_eq!(AdtsHeader::parse(&raw).unwrap(), header);
                    assert_eq!(report.parsed.unwrap().header, header);
                    assert_eq!(header.to_bytes().unwrap(), &raw[..AdtsHeader::LEN]);
                    assert_eq!(header.audio_specific_config().unwrap()[0] >> 3, profile + 1);
                }
            }
        }
    }

    #[test]
    fn adts_accepts_only_assigned_indexes_including_7350_hz() {
        for code in 0..=15 {
            let mut raw = SINGLE;
            raw[2] = 0x40 | code << 2;
            let report = AdtsFrame::inspect_slice(&raw);
            let field = report
                .tree
                .find_by_path("sampling_frequency_index")
                .unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(code.into()));
            assert_eq!(field.span.start.to_wire_bits(), 18);
            assert_eq!(field.span.end.to_wire_bits(), 22);
            let parsed = AdtsHeader::parse(&raw);
            if code >= 13 {
                for error in [parsed.unwrap_err(), report.parsed.unwrap_err()] {
                    assert!(
                        matches!(error, AACCodecError::UnknownAACSamplingFrequencyIndex(v) if v == code)
                    );
                }
                assert_eq!(field.status, NodeStatus::Invalid);
                assert_eq!(report.tree.diagnostics[0].node_id, field.id);
                assert_eq!(
                    field.value_info().unwrap().label,
                    if code == 15 { "Escape" } else { "Reserved" }
                );
                continue;
            }
            let header = parsed.unwrap();
            assert_eq!(report.parsed.unwrap().header, header);
            assert_eq!(header.to_bytes().unwrap(), &raw[..AdtsHeader::LEN]);
            let index = header.sampling_frequency_index;
            assert_eq!(u8::from(index), code);
            if code == 12 {
                assert_eq!(index.hz(), 7_350);
            }
            let asc = AudioSpecificConfig::parse(&header.audio_specific_config().unwrap()).unwrap();
            assert_eq!(asc.sampling_frequency, SamplingFrequency::Indexed(index));
            assert_eq!(asc.output_sample_rate(), Some(index.hz()));
        }
    }

    #[test]
    fn invalid_positions_and_header_fields_are_localized() {
        for (index, value, name) in [
            (0, 0, "syncword"),
            (1, 0xf2, "layer"),
            (2, 0x7c, "sampling_frequency_index"),
            (8, 2, "raw_data_block_position"),
            (8, 7, "raw_data_block_position"),
            (7, 0xff, "raw_data_block_position"),
        ] {
            let mut bytes = MULTI;
            bytes[index] = value;
            let report = AdtsFrame::inspect_slice(&bytes);
            assert!(report.parsed.is_err() && AdtsFrame::parse(&bytes).is_err());
            let node = report.tree.find_by_path(name).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        }
    }

    #[test]
    fn from_asc_roundtrips_through_encode_parse_and_inspect() {
        let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap(); // AAC-LC, 48kHz, stereo
        let header = AdtsHeader::from_asc(&asc, 120).unwrap();
        let mut buf = bytes::BytesMut::new();
        let mut writer = ByteWriter::new(&mut buf);
        header.encode(&mut writer).unwrap();
        assert_eq!(buf.len(), AdtsHeader::LEN);
        let parsed = AdtsHeader::parse(&buf).unwrap();
        assert_eq!(parsed, header);
        assert_eq!(parsed.sampling_frequency_index.hz(), 48_000);
        assert_eq!(parsed.channel_configuration, 2);
        assert_eq!(parsed.aac_frame_length, 127);

        let mut full = buf.to_vec();
        full.resize(127, 0x00);
        full[AdtsHeader::LEN] = 0xe0; // ID_END
        let report = AdtsFrame::inspect_slice(&full);
        assert_eq!(report.parsed.unwrap().header, header);
        assert!(AdtsHeader::from_asc(&asc, 0x1fff - AdtsHeader::LEN + 1).is_err());

        // Unsupported AOT (e.g. AAC Scalable = 6) is rejected explicitly.
        let mut scalable = asc.clone();
        scalable.audio_object_type =
            crate::mpeg4_configuration::audio_specific_config::audio_object_type::AudioObjectType::AACScalable;
        assert!(AdtsHeader::from_asc(&scalable, 10).is_err());

        // Buffer fullness overflow does not emit bytes.
        let mut bad = header;
        bad.adts_buffer_fullness = 0x800;
        let mut out = bytes::BytesMut::from(&[0xaa][..]);
        assert!(bad.encode(&mut ByteWriter::new(&mut out)).is_err());
        assert_eq!(&out[..], &[0xaa]);
    }
}
