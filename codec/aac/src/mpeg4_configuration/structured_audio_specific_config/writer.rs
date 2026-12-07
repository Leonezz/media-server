use wire_codec::{BitEncode, BitWrite};

use crate::errors::AACCodecError;

use super::{
    DataWithLength, StructuredAudioSpecificConfig, StructuredAudioSpecificConfigChunk, SymbolName,
    SymbolTable,
    midi_file::MidiFile,
    orch_file::{OrchToken, OrchTokenContent},
    sample::{Sample, SampleLoop},
    sbf::Sbf,
    score_file::{
        ControlEvent, Event, EventTime, InstrEvent, ScoreFile, ScoreLine, TableEvent,
        TableEventContent,
    },
    write_data_with_length,
};

impl BitEncode for StructuredAudioSpecificConfig {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        let len = self.chunks.len();
        for (i, item) in self.chunks.iter().enumerate() {
            writer.write_bits(3, item.chunk_type() as u64)?;
            item.encode_bits(writer)?;
            writer.write_bit(i + 1 < len);
        }
        Ok(())
    }
}

impl BitEncode for OrchToken {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(8, self.content.get_token() as u64)?;
        self.content.encode_bits(writer)
    }
}

impl BitEncode for OrchTokenContent {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        match self {
            Self::Sym(sym) => writer.write_bits(16, *sym as u64)?,
            Self::ValF32(val) => writer.write_bits(32, val.to_bits() as u64)?,
            Self::ValU32(val) => writer.write_bits(32, *val as u64)?,
            Self::String(DataWithLength { data, .. }) => {
                writer.write_bits(8, data.len() as u64)?;
                writer.write_bytes(data)?;
            }
            Self::ValU8(val) => writer.write_bits(8, *val as u64)?,
            Self::End => {}
        }
        Ok(())
    }
}

impl BitEncode for EventTime {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bit(self.use_if_late);
        writer.write_bits(32, self.time.to_bits() as u64)?;
        Ok(())
    }
}

impl BitEncode for ScoreLine {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if let Some(time) = self.event_time.as_ref() {
            writer.write_bit(true);
            time.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        writer.write_bit(self.high_priority);
        writer.write_bits(3, self.event.get_type() as u64)?;
        self.event.encode_bits(writer)
    }
}

impl BitEncode for Event {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        match self {
            Self::Inst(inst) => inst.encode_bits(writer),
            Self::Control(control) => control.encode_bits(writer),
            Self::Table(table) => table.encode_bits(writer),
            Self::End() => Ok(()),
            Self::Tempo { tempo } => {
                writer.write_bits(32, tempo.to_bits() as u64)?;
                Ok(())
            }
        }
    }
}

impl BitEncode for TableEventContent {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(8, self.tgen as u64)?;
        if let Some(table_sym) = self.table_sym {
            writer.write_bit(true);
            writer.write_bits(16, table_sym as u64)?;
        } else {
            writer.write_bit(false);
        }
        writer.write_bits(16, self.num_pf as u64)?;
        if self.tgen == 0x7D {
            writer.write_bits(32, self.size.unwrap_or(0.0).to_bits() as u64)?;
            if let Some(ft) = self.ft.as_ref() {
                for &item in ft {
                    writer.write_bits(16, item as u64)?;
                }
            }
        } else if let Some(pf) = self.pf.as_ref() {
            for &item in pf {
                writer.write_bits(32, item.to_bits() as u64)?;
            }
        }
        Ok(())
    }
}

impl BitEncode for TableEvent {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(16, self.tname as u64)?;
        if let Some(content) = self.content.as_ref() {
            writer.write_bit(false);
            content.encode_bits(writer)?;
        } else {
            writer.write_bit(true);
        }
        Ok(())
    }
}

impl BitEncode for ControlEvent {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if let Some(label) = self.label {
            writer.write_bit(true);
            writer.write_bits(16, label as u64)?;
        } else {
            writer.write_bit(false);
        }
        writer.write_bits(16, self.varsym as u64)?;
        writer.write_bits(32, self.value.to_bits() as u64)?;
        Ok(())
    }
}

impl BitEncode for InstrEvent {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        if let Some(label) = self.label {
            writer.write_bit(true);
            writer.write_bits(16, label as u64)?;
        } else {
            writer.write_bit(false);
        }
        writer.write_bits(16, self.iname_sym as u64)?;
        writer.write_bits(32, self.dur.to_bits() as u64)?;
        writer.write_bits(8, self.pf.len() as u64)?;
        for &item in &self.pf {
            writer.write_bits(32, item.to_bits() as u64)?;
        }
        Ok(())
    }
}

impl BitEncode for ScoreFile {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        write_data_with_length(self, 20, writer)
    }
}

impl BitEncode for MidiFile {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(32, self.data.len() as u64)?;
        writer.write_bytes(&self.data)?;
        Ok(())
    }
}

impl BitEncode for SampleLoop {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(24, self.loopstart as u64)?;
        writer.write_bits(24, self.loopend as u64)?;
        Ok(())
    }
}

impl BitEncode for Sample {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(16, self.sample_name_sym as u64)?;
        writer.write_bits(24, self.length as u64)?;
        if let Some(srate) = self.srate {
            writer.write_bit(true);
            writer.write_bits(17, srate as u64)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(lp) = self.sample_loop.as_ref() {
            writer.write_bit(true);
            lp.encode_bits(writer)?;
        } else {
            writer.write_bit(false);
        }
        if let Some(base) = self.basecps {
            writer.write_bit(true);
            writer.write_bits(32, base.to_bits() as u64)?;
        } else {
            writer.write_bit(false);
        }
        writer.write_bit(self.float_sample);
        if self.float_sample {
            if let Some(data) = self.float_sample_data.as_ref() {
                for &item in data {
                    writer.write_bits(32, item.to_bits() as u64)?;
                }
            }
        } else if let Some(data) = self.sample_data.as_ref() {
            for &item in data {
                writer.write_signed(16, item as i64)?;
            }
        }
        Ok(())
    }
}

impl BitEncode for Sbf {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(32, self.length as u64)?;
        for &item in &self.data {
            writer.write_signed(8, item as i64)?;
        }
        Ok(())
    }
}

impl BitEncode for SymbolName {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        writer.write_bits(4, self.length as u64)?;
        writer.write_bytes(&self.name)?;
        Ok(())
    }
}

impl BitEncode for SymbolTable {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        write_data_with_length(self, 16, writer)
    }
}

impl BitEncode for StructuredAudioSpecificConfigChunk {
    type Error = AACCodecError;

    fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), Self::Error> {
        match self {
            Self::Orc(orc) => orc.encode_bits(writer),
            Self::Score(score) => score.encode_bits(writer),
            Self::SMF(smf) => smf.encode_bits(writer),
            Self::Samp(samp) => samp.encode_bits(writer),
            Self::SampleBank(sb) => sb.encode_bits(writer),
            Self::Sym(sym) => sym.encode_bits(writer),
        }
    }
}
