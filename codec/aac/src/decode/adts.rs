//! ADTS framing, CRC coverage and block boundaries (ISO/IEC 13818-7
//! §§6.2 and 8.1.1.1). The raw-data-block reader owns element lengths.

use std::ops::Range;

use bytes::Bytes;
use wire_codec::{
    ByteCursor, ByteReader, InspectOptions, InspectReport, NodeStatus, StructSchema,
    WireCodecError, WireInspectWith,
};

use super::{
    DecodeError, DecodedFrame, Decoder, PayloadBlock, RawDataBlock, SynthesisMode,
    checksum::Checksum, sbr, syntax::BlockConfig,
};
use crate::{adts::AdtsFrame, errors::AACCodecError};

/// One independently timed raw_data_block() inside an ADTS frame.
#[derive(Debug)]
pub struct AdtsBlock {
    /// Relative to the ADTS syncword, excluding framing and CRCs.
    pub bytes: Range<usize>,
    /// Per-channel output sample range relative to the start of this frame.
    pub samples: Range<usize>,
    /// Syntax fields are relative to this block. Cross-block window
    /// inputs use the payload of the containing ADTS frame.
    pub frame: DecodedFrame,
}

struct AccessUnit {
    frame: AdtsFrame,
    blocks: Vec<(Range<usize>, RawDataBlock)>,
}

impl AccessUnit {
    fn history<'a>(&'a self, decoder: &'a Decoder) -> sbr::History<'a> {
        match self.blocks.last() {
            Some((_, raw)) => sbr::History::Parsed(&raw.sbr, decoder.sbr_startup),
            None => sbr::History::Rendered(&decoder.sbr, decoder.sbr_startup),
        }
    }

    fn read_exact(
        &mut self,
        c: &mut impl ByteCursor,
        decoder: &Decoder,
        offset: usize,
        len: usize,
        crc: Option<&mut Checksum>,
    ) -> Result<(), DecodeError> {
        let raw = c.sub_bytes(AdtsFrame::F.raw_data_block, len, |c| {
            RawDataBlock::parse(
                c,
                BlockConfig::adts(decoder.config, self.frame.header.version()),
                self.history(decoder),
                crc,
            )
        })?;
        self.blocks.push((offset..offset + len, raw));
        Ok(())
    }
}

impl WireInspectWith<&Decoder> for AccessUnit {
    type Error = DecodeError;
    const SCHEMA: &'static StructSchema = &AdtsFrame::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, decoder: &Decoder) -> Result<Self, DecodeError> {
        // Fixed and variable headers plus at most three block positions.
        let mut prefix = [0; 7 + 3 * 2];
        c.peek_up_to(&mut prefix);
        let frame = AdtsFrame::read_envelope(c).map_err(|error| match error {
            AACCodecError::Wire(e) => DecodeError::Wire(e),
            other => DecodeError::Adts(other),
        })?;
        let header = frame.header;
        if decoder.config.program_type().map(u8::from) != Some(header.profile)
            || header.sampling_frequency_index.hz() != decoder.config.sample_rate()
            || header.channel_configuration != decoder.config.layout()
            || decoder.config.samples_per_frame() != 1024
        {
            return Err(DecodeError::Adts(AACCodecError::InvalidSyntax(
                "ADTS header and AAC decoder configuration disagree",
            )));
        }
        let count = header.block_count();
        let start = header.payload_offset();
        let len = header.aac_frame_length - start;
        let f = &AdtsFrame::F;
        let mut unit = Self {
            frame,
            blocks: Vec::with_capacity(count),
        };
        let mut crc = unit.frame.crc_check.map(|_| {
            let mut sum = Checksum::ADTS;
            let bits = (start - 2) * 8;
            sum.feed(&prefix, 0..bits, bits);
            sum
        });
        if count == 1 {
            unit.read_exact(c, decoder, start, len, crc.as_mut())?;
            if let (Some(sum), Some(value)) = (crc, unit.frame.crc_check) {
                sum.check((start - 2) * 8, value)?;
            }
        } else if let (Some(sum), Some(value)) = (crc, unit.frame.crc_check) {
            sum.check((start - 2) * 8, value)?;
            let mut offset = start;
            for i in 0..count {
                let size = unit.frame.protected_len(i);
                let value = c.scope_indexed(f.block, i as u32, |c| {
                    let mut sum = Checksum::ADTS;
                    unit.read_exact(c, decoder, offset, size, Some(&mut sum))?;
                    c.try_map_u16_be(f.raw_data_block_crc, |actual| {
                        sum.check((offset + size) * 8, actual)
                    })
                })?;
                unit.frame.raw_data_block_crc[i] = Some(value);
                offset += size + 2;
            }
        } else {
            c.sub_bytes(f.raw_data_blocks, len, |c| -> Result<(), DecodeError> {
                for i in 0..count {
                    let offset = header.aac_frame_length - c.remaining();
                    let raw = c.scope_indexed(f.block, i as u32, |c| {
                        c.scope(f.raw_data_block, |c| {
                            RawDataBlock::parse_adts_prefix(
                                c,
                                BlockConfig::adts(decoder.config, header.version()),
                                unit.history(decoder),
                            )
                        })
                    })?;
                    let end = header.aac_frame_length - c.remaining();
                    unit.blocks.push((offset..end, raw));
                }
                if c.has_remaining() {
                    return Err(WireCodecError::TrailingBytes(c.remaining()).into());
                }
                Ok(())
            })?;
        }
        Ok(unit)
    }
}

impl Decoder {
    /// Inspect one complete ADTS frame without changing synthesis history.
    pub fn inspect_adts(&self, bytes: Bytes) -> InspectReport<AdtsFrame, DecodeError> {
        self.inspect_adts_with_options(bytes, InspectOptions::default())
    }

    pub fn inspect_adts_with_options(
        &self,
        bytes: Bytes,
        options: InspectOptions,
    ) -> InspectReport<AdtsFrame, DecodeError> {
        let InspectReport { parsed, mut tree } =
            AccessUnit::inspect_bytes_with_options(bytes, self, options);
        // crc_check precedes its protected payload. When that deferred check
        // fails, keep all parsed fields but point the diagnostic at the word.
        if let Err(DecodeError::Checksum { bit, .. }) = &parsed
            && let Some(node) = tree.nodes.iter().find(|node| {
                node.desc == AdtsFrame::F.crc_check.descriptor()
                    && node.span.start.to_wire_bits() as usize == *bit
            })
            && let Some(error) = tree.diagnostics.first_mut()
            && error.node_id.index() == 0
        {
            error.node_id = node.id;
            error.span = node.span;
            let mut next = Some(node.id);
            while let Some(id) = next {
                let n = &mut tree.nodes[id.index()];
                n.status = NodeStatus::Invalid;
                next = n.parent;
            }
        }
        InspectReport {
            parsed: parsed.map(|unit| unit.frame),
            tree,
        }
    }

    /// Decode precisely one complete ADTS frame. The full set of blocks,
    /// including the final CRC and synthesis, must succeed to advance state.
    pub fn decode_adts(&mut self, bytes: Bytes) -> Result<Vec<AdtsBlock>, DecodeError> {
        self.process_adts(bytes, SynthesisMode::Analyze)
    }

    /// Advance a complete, validated transport frame without publishing any
    /// samples. Each raw block can restore a different Main reset group.
    pub fn preroll_adts(&mut self, bytes: Bytes) -> Result<(), DecodeError> {
        self.process_adts(bytes, SynthesisMode::Preroll).map(drop)
    }

    /// Concatenate the interleaved samples from all blocks in an ADTS frame.
    pub fn decode_adts_pcm(&mut self, bytes: Bytes) -> Result<Vec<f32>, DecodeError> {
        let blocks = self.process_adts(bytes, SynthesisMode::Playback)?;
        let mut frames = blocks.into_iter().map(|block| block.frame.pcm);
        let mut pcm = frames.next().expect("ADTS carries at least one block");
        for remainder in frames {
            pcm.extend(remainder);
        }
        Ok(pcm)
    }

    fn process_adts(
        &mut self,
        bytes: Bytes,
        mode: SynthesisMode,
    ) -> Result<Vec<AdtsBlock>, DecodeError> {
        let mut reader = ByteReader::from_bytes(bytes);
        let unit = AccessUnit::decode_wire_with(&mut reader, &*self)?;
        if reader.has_remaining() {
            return Err(WireCodecError::TrailingBytes(reader.remaining()).into());
        }
        let mut out = Vec::with_capacity(unit.blocks.len());
        let mut staged = None;
        let mut cursor = 0;
        let payload = unit.frame.header.payload_offset();
        for (index, (bytes, raw)) in unit.blocks.into_iter().enumerate() {
            let current = staged.as_ref().unwrap_or(self);
            let block = PayloadBlock {
                index,
                bit_offset: (bytes.start - payload) * 8,
            };
            let (next, frame) = current.synthesize(raw, mode, block)?;
            if staged.is_some()
                && (current.channels() != next.channels()
                    || current.sample_rate() != next.sample_rate())
            {
                return Err(DecodeError::Unsupported {
                    tool: "output format change within one ADTS frame",
                    bit: bytes.start * 8,
                });
            }
            let end = cursor + next.samples_per_frame();
            out.push(AdtsBlock {
                bytes,
                samples: cursor..end,
                frame,
            });
            staged = Some(next);
            cursor = end;
        }
        *self = staged.expect("ADTS carries at least one block");
        Ok(out)
    }
}
