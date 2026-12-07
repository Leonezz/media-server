use wire_codec::{BitDecode, BitRead};

use crate::errors::AACCodecError;

use super::{
    DataWithLength, StructuredAudioSpecificConfig, StructuredAudioSpecificConfigChunk, SymbolName,
    SymbolTable,
    midi_file::MidiFile,
    orch_file::{OrchFile, OrchToken, OrchTokenContent},
    read_data_with_length,
    sample::{Sample, SampleLoop},
    sbf::Sbf,
    score_file::{
        ControlEvent, Event, EventTime, InstrEvent, ScoreFile, ScoreLine, TableEvent,
        TableEventContent,
    },
};

impl BitDecode for OrchToken {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let mut done = 0;
        let token = reader.read_u8(8)?;
        let content = match token {
            0xF0 => OrchTokenContent::Sym(reader.read_u16(16)?),
            0xF1 => OrchTokenContent::ValF32(f32::from_bits(reader.read_u32(32)?)),
            0xF2 => OrchTokenContent::ValU32(reader.read_u32(32)?),
            0xF3 => {
                let length = reader.read_u8(8)?;
                let data = reader.read_bytes_vec(length as usize)?;
                OrchTokenContent::String(DataWithLength { length, data })
            }
            0xF4 => OrchTokenContent::ValU8(reader.read_u8(8)?),
            0xFF => {
                done = 1;
                OrchTokenContent::End
            }
            _ => return Err(AACCodecError::UnknownOrchToken(token)),
        };
        Ok(Self {
            done,
            token,
            content,
        })
    }
}

impl BitDecode for OrchFile {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let length = reader.read_u16(16)?;
        read_data_with_length(length, reader)
    }
}

impl BitDecode for ScoreFile {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let num_lines = reader.read_u32(20)?;
        read_data_with_length(num_lines, reader)
    }
}

impl BitDecode for EventTime {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let use_if_late = reader.read_bit()?;
        let time = f32::from_bits(reader.read_u32(32)?);
        Ok(Self { use_if_late, time })
    }
}

impl BitDecode for InstrEvent {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let has_label = reader.read_bit()?;
        let label = if has_label {
            Some(reader.read_u16(16)?)
        } else {
            None
        };
        let iname_sym = reader.read_u16(16)?;
        let dur = f32::from_bits(reader.read_u32(32)?);
        let num_pf = reader.read_u8(8)?;
        let mut pf = Vec::with_capacity(num_pf as usize);
        for _ in 0..num_pf {
            pf.push(f32::from_bits(reader.read_u32(32)?));
        }
        Ok(Self {
            has_label,
            label,
            iname_sym,
            dur,
            num_pf,
            pf,
        })
    }
}

impl BitDecode for ControlEvent {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let has_label = reader.read_bit()?;
        let label = if has_label {
            Some(reader.read_u16(16)?)
        } else {
            None
        };
        let varsym = reader.read_u16(16)?;
        let value = f32::from_bits(reader.read_u32(32)?);
        Ok(Self {
            has_label,
            label,
            varsym,
            value,
        })
    }
}

impl BitDecode for TableEventContent {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let tgen = reader.read_u8(8)?;
        let refers_to_sample = reader.read_bit()?;
        let table_sym = if refers_to_sample {
            Some(reader.read_u16(16)?)
        } else {
            None
        };
        let num_pf = reader.read_u16(16)?;
        let (size, ft, pf) = if tgen == 0x7D {
            let size = f32::from_bits(reader.read_u32(32)?);
            let count = num_pf.saturating_sub(1);
            let mut ft = Vec::with_capacity(count as usize);
            for _ in 0..count {
                ft.push(reader.read_u16(16)?);
            }
            (Some(size), Some(ft), None)
        } else {
            let mut pf = Vec::with_capacity(num_pf as usize);
            for _ in 0..num_pf {
                pf.push(f32::from_bits(reader.read_u32(32)?));
            }
            (None, None, Some(pf))
        };
        Ok(Self {
            tgen,
            refers_to_sample,
            table_sym,
            num_pf,
            size,
            ft,
            pf,
        })
    }
}

impl BitDecode for TableEvent {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let tname = reader.read_u16(16)?;
        let destroy = reader.read_bit()?;
        let content = if !destroy {
            Some(TableEventContent::decode_bits(reader)?)
        } else {
            None
        };
        Ok(Self {
            tname,
            destroy,
            content,
        })
    }
}

impl BitDecode for ScoreLine {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let has_time = reader.read_bit()?;
        let event_time = if has_time {
            Some(EventTime::decode_bits(reader)?)
        } else {
            None
        };
        let high_priority = reader.read_bit()?;
        let event_type = reader.read_u8(3)?;
        let event = match event_type {
            0b000 => Event::Inst(InstrEvent::decode_bits(reader)?),
            0b001 => Event::Control(ControlEvent::decode_bits(reader)?),
            0b010 => Event::Table(TableEvent::decode_bits(reader)?),
            0b100 => Event::End(),
            0b101 => Event::Tempo {
                tempo: f32::from_bits(reader.read_u32(32)?),
            },
            _ => return Err(AACCodecError::UnknownScoreLineType(event_type)),
        };
        Ok(Self {
            has_time,
            event_time,
            high_priority,
            event_type,
            event,
        })
    }
}

impl BitDecode for MidiFile {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let length = reader.read_u32(32)?;
        let data = reader.read_bytes_vec(length as usize)?;
        Ok(Self { length, data })
    }
}

impl BitDecode for SampleLoop {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let loopstart = reader.read_u32(24)?;
        let loopend = reader.read_u32(24)?;
        Ok(Self { loopstart, loopend })
    }
}

impl BitDecode for Sample {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let sample_name_sym = reader.read_u16(16)?;
        let length = reader.read_u32(24)?;
        let has_srate = reader.read_bit()?;
        let srate = if has_srate {
            Some(reader.read_u32(17)?)
        } else {
            None
        };
        let has_loop = reader.read_bit()?;
        let sample_loop = if has_loop {
            Some(SampleLoop::decode_bits(reader)?)
        } else {
            None
        };
        let has_base = reader.read_bit()?;
        let basecps = if has_base {
            Some(f32::from_bits(reader.read_u32(32)?))
        } else {
            None
        };
        let float_sample = reader.read_bit()?;
        let (float_sample_data, sample_data) = if float_sample {
            let mut data = Vec::with_capacity(length as usize);
            for _ in 0..length {
                data.push(f32::from_bits(reader.read_u32(32)?));
            }
            (Some(data), None)
        } else {
            let mut data = Vec::with_capacity(length as usize);
            for _ in 0..length {
                data.push(reader.read_signed(16)? as i16);
            }
            (None, Some(data))
        };
        Ok(Sample {
            sample_name_sym,
            length,
            has_srate,
            srate,
            has_loop,
            sample_loop,
            has_base,
            basecps,
            float_sample,
            float_sample_data,
            sample_data,
        })
    }
}

impl BitDecode for Sbf {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let length = reader.read_u32(32)?;
        let mut data = Vec::with_capacity(length as usize);
        for _ in 0..length {
            data.push(reader.read_signed(8)? as i8);
        }
        Ok(Self { length, data })
    }
}

impl BitDecode for SymbolName {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let length = reader.read_u8(4)?;
        let name = reader.read_bytes_vec(length as usize)?;
        Ok(Self { length, name })
    }
}

impl BitDecode for SymbolTable {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let length = reader.read_u16(16)?;
        read_data_with_length(length, reader)
    }
}

impl BitDecode for StructuredAudioSpecificConfig {
    type Error = AACCodecError;

    fn decode_bits<R: BitRead + ?Sized>(reader: &mut R) -> Result<Self, Self::Error> {
        let mut chunks = Vec::new();
        loop {
            let chunk_type = reader.read_u8(3)?;
            let chunk = match chunk_type {
                0b000 => StructuredAudioSpecificConfigChunk::Orc(OrchFile::decode_bits(reader)?),
                0b001 => StructuredAudioSpecificConfigChunk::Score(ScoreFile::decode_bits(reader)?),
                0b010 => StructuredAudioSpecificConfigChunk::SMF(MidiFile::decode_bits(reader)?),
                0b011 => StructuredAudioSpecificConfigChunk::Samp(Sample::decode_bits(reader)?),
                0b100 => StructuredAudioSpecificConfigChunk::SampleBank(Sbf::decode_bits(reader)?),
                0b101 => StructuredAudioSpecificConfigChunk::Sym(SymbolTable::decode_bits(reader)?),
                _ => {
                    return Err(AACCodecError::InvalidSyntax(
                        "unknown StructuredAudioSpecificConfig chunk_type",
                    ));
                }
            };
            chunks.push(chunk);
            if !reader.read_bit()? {
                break;
            }
        }
        Ok(Self { chunks })
    }
}
