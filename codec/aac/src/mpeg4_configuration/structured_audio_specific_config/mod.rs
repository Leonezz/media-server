use midi_file::MidiFile;
use num::{ToPrimitive, Unsigned};
use orch_file::OrchFile;
use sample::Sample;
use sbf::Sbf;
use score_file::ScoreFile;
use wire_codec::{BitDecode, BitEncode, BitRead, BitWrite};

use crate::errors::AACCodecError;

pub mod midi_file;
pub mod orch_file;
pub mod reader;
pub mod sample;
pub mod sbf;
pub mod score_file;
pub mod writer;

/// @see: 5.5.2 Bitstream syntax
#[derive(Debug, Clone)]
pub struct StructuredAudioSpecificConfig {
    pub chunks: Vec<StructuredAudioSpecificConfigChunk>,
}

#[derive(Debug, Clone)]
pub enum StructuredAudioSpecificConfigChunk {
    Orc(OrchFile),
    Score(ScoreFile),
    SMF(MidiFile),
    Samp(Sample),
    SampleBank(Sbf),
    Sym(SymbolTable),
}

impl StructuredAudioSpecificConfig {
    pub(super) fn retained_heap_bytes(&self) -> usize {
        size_of_val(self.chunks.as_slice())
            + self
                .chunks
                .iter()
                .map(StructuredAudioSpecificConfigChunk::retained_heap_bytes)
                .sum::<usize>()
    }
}

impl StructuredAudioSpecificConfigChunk {
    fn retained_heap_bytes(&self) -> usize {
        use orch_file::OrchTokenContent;
        use score_file::Event;

        match self {
            Self::Orc(file) => {
                size_of_val(file.data.as_slice())
                    + file
                        .data
                        .iter()
                        .map(|token| match &token.content {
                            OrchTokenContent::String(text) => text.data.len(),
                            _ => 0,
                        })
                        .sum::<usize>()
            }
            Self::Score(file) => {
                size_of_val(file.data.as_slice())
                    + file
                        .data
                        .iter()
                        .map(|line| match &line.event {
                            Event::Inst(event) => size_of_val(event.pf.as_slice()),
                            Event::Table(table) => table.content.as_ref().map_or(0, |content| {
                                content.ft.as_deref().map_or(0, size_of_val)
                                    + content.pf.as_deref().map_or(0, size_of_val)
                            }),
                            Event::Control(_) | Event::End() | Event::Tempo { .. } => 0,
                        })
                        .sum::<usize>()
            }
            Self::SMF(file) => file.data.len(),
            Self::SampleBank(bank) => bank.data.len(),
            Self::Samp(sample) => {
                sample.float_sample_data.as_deref().map_or(0, size_of_val)
                    + sample.sample_data.as_deref().map_or(0, size_of_val)
            }
            Self::Sym(table) => {
                size_of_val(table.data.as_slice())
                    + table
                        .data
                        .iter()
                        .map(|symbol| symbol.name.len())
                        .sum::<usize>()
            }
        }
    }

    pub fn chunk_type(&self) -> u8 {
        match self {
            Self::Orc(_) => 0b000,
            Self::Score(_) => 0b001,
            Self::SMF(_) => 0b010,
            Self::Samp(_) => 0b011,
            Self::SampleBank(_) => 0b100,
            Self::Sym(_) => 0b101,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DataWithLength<L: Unsigned, T> {
    pub length: L,
    pub data: Vec<T>,
}

pub fn read_data_with_length<
    L: Unsigned + ToPrimitive + Copy,
    R: BitRead + ?Sized,
    T: BitDecode<Error = AACCodecError>,
>(
    length: L,
    reader: &mut R,
) -> Result<DataWithLength<L, T>, AACCodecError> {
    let count = length.to_usize().unwrap_or(0);
    let mut data = Vec::with_capacity(count);
    for _ in 0..count {
        data.push(T::decode_bits(reader)?);
    }
    Ok(DataWithLength { length, data })
}

pub fn write_data_with_length<
    L: Unsigned + ToPrimitive + Copy,
    W: BitWrite + ?Sized,
    T: BitEncode<Error = AACCodecError>,
>(
    data: &DataWithLength<L, T>,
    bit_width: u32,
    writer: &mut W,
) -> Result<(), AACCodecError> {
    writer.write_bits(bit_width, data.length.to_u64().unwrap_or(0))?;
    for item in &data.data {
        item.encode_bits(writer)?;
    }
    Ok(())
}

pub type Symbol = u16;

#[derive(Debug, Clone)]
pub struct SymbolName {
    pub length: u8,    // 4 bits
    pub name: Vec<u8>, // u8 name[length]
}

pub type SymbolTable = DataWithLength<u16, SymbolName>;
