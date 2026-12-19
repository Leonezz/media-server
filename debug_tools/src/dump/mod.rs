use std::error::Error;

use wire_codec::{BitEncode, BitWrite, MsbBitWriter, WireEncode};
use yams_diagnostics::{Diagnostic, Reason, ResultExt, frame, reason, with_context};

pub mod file_dump;

#[with_context]
#[derive(Debug, thiserror::Error)]
pub enum DumpError {
    #[context]
    #[error("could not prepare dump output")]
    Open,
    #[context]
    #[error("record encoding failed")]
    Encode,
    #[context]
    #[error("bit encoding failed")]
    EncodeBits,
    #[context(from = wire_codec::WireCodecError, diagnostic)]
    #[error("buffering dump bytes failed")]
    Buffer,
    #[context]
    #[error("dump write failed")]
    Write,
    #[context]
    #[error("dump flush failed")]
    Flush,
}

impl Diagnostic for DumpError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Open(e)
            | Self::Encode(e)
            | Self::EncodeBits(e)
            | Self::Buffer(e)
            | Self::Write(e)
            | Self::Flush(e) => e.diagnostic(),
        }
    }
}

pub type DumpResult<T> = Result<T, DumpError>;

pub trait DumpTool {
    fn dump<T>(&mut self, data: &T) -> DumpResult<()>
    where
        T: WireEncode,
        T::Error: Error + Send + Sync + 'static,
    {
        let bytes = data.encode_to_bytes().ctx(DumpError::Encode, |_| {
            frame!("dump.encode", written = self.bytes_dumped()).with_reason(reason!("dump.encode"))
        })?;
        self.dump_bytes(&bytes)
    }

    fn dump_bits<T>(&mut self, data: &T) -> DumpResult<()>
    where
        T: BitEncode,
        T::Error: Error + Send + Sync + 'static,
    {
        let writer = self.bit_writer();
        writer.encode_record(data).ctx(DumpError::EncodeBits, |_| {
            frame!("dump.encode_bits", bit_offset = writer.bits_written())
                .with_reason(reason!("dump.encode_bits"))
        })
    }

    fn dump_bytes(&mut self, data: &impl AsRef<[u8]>) -> DumpResult<()> {
        let writer = self.bit_writer();
        if !writer.is_byte_aligned() {
            tracing::debug!(
                operation = "dump.align",
                padding_bits = 8 - writer.bits_written() % 8,
                "Padding a partial byte before the next byte record"
            );
            writer.byte_align_zero();
        }
        writer.write_bytes(data.as_ref())?;
        self.flush()
    }

    /// If a file write fails, retry this method to continue from the last
    /// accepted byte. Resubmitting the original record would append it twice.
    fn flush(&mut self) -> DumpResult<()>;
    fn get_id(&self) -> &str;
    fn bit_writer(&mut self) -> &mut MsbBitWriter;
    /// Bytes accepted by the writer, including partial writes before an error.
    fn bytes_dumped(&self) -> usize;
}
