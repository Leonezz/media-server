use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{DataWithLength, Symbol, write_data_with_length};

#[derive(Debug, Clone)]
pub struct OrchToken {
    pub done: i32,
    pub token: u8,
    pub content: OrchTokenContent,
}

#[derive(Debug, Clone)]
pub enum OrchTokenContent {
    Sym(Symbol),
    ValF32(f32),
    ValU32(u32),
    String(DataWithLength<u8, u8>),
    ValU8(u8),
    End,
}

impl OrchTokenContent {
    pub fn get_token(&self) -> u8 {
        match self {
            Self::Sym(_) => 0xF0,
            Self::ValF32(_) => 0xF1,
            Self::ValU32(_) => 0xF2,
            Self::String(_) => 0xF3,
            Self::ValU8(_) => 0xF4,
            Self::End => 0xFF,
        }
    }
}

pub type OrchFile = DataWithLength<u16, OrchToken>;

impl BitEncode for OrchFile {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        write_data_with_length(self, 16, writer)
    }
}
