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

impl StructuredAudioSpecificConfigChunk {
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
