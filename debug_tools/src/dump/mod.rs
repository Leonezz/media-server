use std::{fmt::Debug, io};

use wire_codec::{BitEncode, BitWrite, MsbBitWriter, WireEncode};

pub mod file_dump;

pub trait DumpTool {
    fn dump<T>(&mut self, data: &T) -> io::Result<()>
    where
        T: WireEncode,
        T::Error: Debug,
    {
        let bytes = data
            .encode_to_bytes()
            .map_err(|e| io::Error::other(format!("{:?}", e)))?;
        self.dump_bytes(&bytes)
    }

    fn dump_bits<T>(&mut self, data: &T) -> io::Result<()>
    where
        T: BitEncode,
        T::Error: Debug,
    {
        let writer = self.bit_writer();
        data.encode_bits(writer)
            .map_err(|e| io::Error::other(format!("{:?}", e)))?;
        Ok(())
    }

    fn dump_bytes(&mut self, data: &impl AsRef<[u8]>) -> io::Result<()> {
        let writer = self.bit_writer();
        if !writer.is_byte_aligned() {
            tracing::warn!("dump bytes but bit writer is not byte aligned, align it first");
            writer.byte_align_zero();
        }
        writer
            .write_bytes(data.as_ref())
            .map_err(|e| io::Error::other(format!("dump bytes failed: {:?}", e)))?;
        self.flush()?;
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()>;
    fn get_id(&self) -> &str;
    fn bit_writer(&mut self) -> &mut MsbBitWriter;
    fn bytes_dumped(&self) -> usize;
}
