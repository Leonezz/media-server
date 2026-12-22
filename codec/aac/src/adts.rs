//! ISO/IEC 13818-7 §6.2, tables 2–7. ADTS frames carry one to four
//! raw_data_block()s. Only protected multi-block frames signal their boundaries.

use wire_codec::{
    BitCursor, BitEncode, BitWrite, ByteCursor, ByteReader, FieldSpec, MsbBitReader, MsbBitWriter,
    StructSchema, SyntaxNode, WireInspect, WireSchema,
};

use crate::{
    errors::{AACCodecError, AACCodecResult},
    mpeg4_configuration::audio_specific_config::{
        indexed_channels, sampling_frequency_index::SamplingFrequencyIndex,
    },
    mpeg4_configuration::program_config_element::ProgramConfigElement,
    raw_data_block::RawDataBlockPrefix,
};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire_scope(adts_fixed_header)]
#[wire_scope(adts_variable_header)]
#[wire_transient(syncword, hex)]
#[wire_transient(layer)]
pub struct AdtsHeader {
    /// MPEG-2 when set, MPEG-4 otherwise.
    pub id: bool,
    pub protection_absent: bool,
    /// Audio object type minus one.
    pub profile: u8,
    pub sampling_frequency_index: u8,
    #[wire(skip)]
    pub sample_rate: u32,
    pub private_bit: bool,
    pub channel_configuration: u8,
    pub original_copy: bool,
    pub home: bool,
    pub copyright_identification_bit: bool,
    pub copyright_identification_start: bool,
    /// Total size, including all headers and CRCs.
    #[wire(unit = "bytes")]
    pub aac_frame_length: usize,
    pub adts_buffer_fullness: u16,
    /// Number of raw data blocks minus one.
    pub number_of_raw_data_blocks_in_frame: u8,
}

impl AdtsHeader {
    pub const LEN: usize = 7;

    /// Recognize the syncword and zero layer bits before checking the rest of a header.
    pub fn has_syncword(bytes: &[u8]) -> bool {
        matches!(bytes, [0xff, next, ..] if next & 0xf6 == 0xf0)
    }

    /// Decoder configuration with default GA flags. A program config element
    /// would require more than the two bytes derivable from the ADTS header.
    pub fn audio_specific_config(self) -> Option<[u8; 2]> {
        let rate = self.sampling_frequency_index;
        let channels = self.channel_configuration;
        if self.profile > 3 || rate > 12 || !(1..=7).contains(&channels) {
            return None;
        }
        Some([
            ((self.profile + 1) << 3) | (rate >> 1),
            (rate << 7) | (channels << 3),
        ])
    }

    /// Resolve a configuration from a complete, headerless raw data block.
    /// A zero channel index requires a leading program configuration. Its
    /// byte alignment in ASC differs from its alignment after ID_PCE.
    /// When no new PCE is present the caller retains the prior configuration.
    pub fn audio_specific_config_with_pce(
        self,
        raw_data_block: &[u8],
    ) -> AACCodecResult<Option<Vec<u8>>> {
        if self.channel_configuration != 0 {
            return Ok(self.audio_specific_config().map(Vec::from));
        }
        let mut b = MsbBitReader::new(raw_data_block);
        if b.u8_bits(RawDataBlockPrefix::F.id_syn_ele, 3)? != 5 {
            return Ok(None);
        }
        let pce = ProgramConfigElement::decode_bits_cursor(&mut b)?;
        if u8::from(pce.object_type) != self.profile
            || u8::from(pce.sampling_frequency_index) != self.sampling_frequency_index
        {
            return Err(AACCodecError::InvalidSyntax(
                "ADTS and program configuration disagree",
            ));
        }
        let mut writer = MsbBitWriter::with_capacity(16);
        writer.write_bits(5, u64::from(self.profile) + 1)?;
        writer.write_bits(4, u64::from(self.sampling_frequency_index))?;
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
        let mut h = Self::default();
        b.scope(f.adts_fixed_header, |b| -> AACCodecResult<()> {
            b.try_map_bits(f.syncword, 12, |word| match word {
                0xfff => Ok(()),
                _ => Err(AACCodecError::InvalidSyntax("missing ADTS syncword")),
            })?;
            h.id = b.bit(f.id)?;
            b.try_map_bits(f.layer, 2, |layer| match layer {
                0 => Ok(()),
                _ => Err(AACCodecError::InvalidSyntax("ADTS layer must be zero")),
            })?;
            h.protection_absent = b.bit(f.protection_absent)?;
            h.profile = b.u8_bits(f.profile, 2)?;
            h.sample_rate = b.try_map_bits(f.sampling_frequency_index, 4, |index| {
                h.sampling_frequency_index = index as u8;
                SamplingFrequencyIndex::try_from(index as u8)?
                    .get_sampling_frequency()
                    .ok_or(AACCodecError::UnknownAACSamplingFrequencyIndex(index as u8))
            })?;
            h.private_bit = b.bit(f.private_bit)?;
            h.channel_configuration = b.u8_bits(f.channel_configuration, 3)?;
            h.original_copy = b.bit(f.original_copy)?;
            h.home = b.bit(f.home)?;
            Ok(())
        })?;
        b.scope(f.adts_variable_header, |b| -> AACCodecResult<()> {
            h.copyright_identification_bit = b.bit(f.copyright_identification_bit)?;
            h.copyright_identification_start = b.bit(f.copyright_identification_start)?;
            h.aac_frame_length = b.u16_bits(f.aac_frame_length, 13)? as usize;
            h.adts_buffer_fullness = b.u16_bits(f.adts_buffer_fullness, 11)?;
            h.number_of_raw_data_blocks_in_frame =
                b.u8_bits(f.number_of_raw_data_blocks_in_frame, 2)?;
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
            Ok(())
        })?;
        Ok(h)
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
}

/// A frame's transport fields. CRC words are exposed as transmitted, not
/// verified: the protected bit ranges also depend on the AAC payload syntax.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "adts_frame")]
#[wire_scope(adts_header_error_check)]
#[wire_scope(position)]
#[wire_scope(block)]
#[wire_scope(raw_data_block)]
#[wire_scope(raw_data_blocks)]
#[wire_transient(coded_blocks)]
pub struct AdtsFrame {
    pub header: AdtsHeader,
    /// Byte offsets of blocks 1..3 relative to block 0.
    #[wire(unit = "bytes")]
    pub raw_data_block_position: [Option<u16>; 3],
    #[wire(hex)]
    pub crc_check: Option<u16>,
    #[wire(hex)]
    pub raw_data_block_crc: [Option<u16>; 4],
}

impl AdtsFrame {
    /// Parse one frame from the front of a stream without copying its payload.
    pub fn parse(bytes: &[u8]) -> AACCodecResult<Self> {
        Self::decode_wire(&mut ByteReader::new(bytes))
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
        assert_eq!(frame.header.sample_rate, 48_000);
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
}
