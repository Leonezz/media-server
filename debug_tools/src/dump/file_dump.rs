use std::{
    fmt::Debug,
    io::{self, Write},
};

use wire_codec::MsbBitWriter;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::{DumpError, DumpResult, DumpTool};

pub struct FileDump {
    file: std::fs::File,
    writer: MsbBitWriter,
    bytes_written: usize,
    pending: Vec<u8>,
    name: String,
}

impl Debug for FileDump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileDump")
            .field("bytes_written", &self.bytes_written)
            .field("pending_bytes", &self.pending.len())
            .field("buffered_bits", &self.writer.bits_written())
            .finish_non_exhaustive()
    }
}

impl FileDump {
    pub fn new(name: &str) -> DumpResult<Self> {
        let path = std::path::Path::new(name);
        if path.try_exists().ctx(DumpError::Open, |error| {
            frame!("dump.stat").with_reason(error.diagnostic())
        })? {
            std::fs::remove_file(path).ctx(DumpError::Open, |error| {
                frame!("dump.replace").with_reason(error.diagnostic())
            })?;
        } else if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ctx(DumpError::Open, |error| {
                frame!("dump.mkdir").with_reason(error.diagnostic())
            })?;
        }
        let file = std::fs::File::create(path).ctx(DumpError::Open, |error| {
            frame!("dump.open").with_reason(error.diagnostic())
        })?;
        let writer = MsbBitWriter::with_capacity(1024);
        Ok(Self {
            file,
            name: name.to_string(),
            writer,
            bytes_written: 0,
            pending: Vec::new(),
        })
    }
}

impl DumpTool for FileDump {
    fn bit_writer(&mut self) -> &mut MsbBitWriter {
        &mut self.writer
    }

    fn get_id(&self) -> &str {
        &self.name
    }

    fn flush(&mut self) -> DumpResult<()> {
        // A previous short write must finish before newly buffered records.
        if !self.pending.is_empty() {
            write_pending(&mut self.file, &mut self.pending, &mut self.bytes_written)?;
        }
        self.pending = std::mem::take(&mut self.writer).into_vec();
        write_pending(&mut self.file, &mut self.pending, &mut self.bytes_written)?;
        self.file.flush().ctx(DumpError::Flush, |error| {
            frame!("dump.flush", written = self.bytes_written).with_reason(error.diagnostic())
        })
    }

    fn bytes_dumped(&self) -> usize {
        self.bytes_written
    }
}

// write_all cannot report how much reached the file on a later failure.
// Drain the committed prefix once, leaving the remaining suffix retryable.
fn write_pending(
    output: &mut impl Write,
    pending: &mut Vec<u8>,
    written: &mut usize,
) -> DumpResult<()> {
    let mut buffer = std::mem::take(pending);
    let mut offset = 0;
    while offset < buffer.len() {
        let error = match output.write(&buffer[offset..]) {
            Ok(0) => io::Error::from(io::ErrorKind::WriteZero),
            Ok(count) => {
                offset += count;
                *written += count;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => error,
        };
        buffer.drain(..offset);
        *pending = buffer;
        return Err(error).ctx(DumpError::Write, |error| {
            frame!("dump.write", written = *written, remaining = pending.len())
                .with_reason(error.diagnostic())
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitEncode, BitWrite, ByteWriter, WireEncode};
    use yams_diagnostics::{DiagnosticReport, find_source};

    struct Broken;

    #[derive(Debug, thiserror::Error)]
    #[error("PRIVATE_RECORD")]
    struct BadRecord;

    impl WireEncode for Broken {
        type Error = BadRecord;
        fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), BadRecord> {
            writer.write_u8(0xff);
            Err(BadRecord)
        }
    }

    impl BitEncode for Broken {
        type Error = BadRecord;
        fn encode_bits<W: BitWrite + ?Sized>(&self, writer: &mut W) -> Result<(), BadRecord> {
            writer.write_bits(8, 0xff).unwrap();
            Err(BadRecord)
        }
    }

    #[test]
    fn encoder_failures_preserve_the_existing_partial_byte_and_private_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("PRIVATE_NAME");
        let mut dump = FileDump::new(path.to_str().unwrap()).unwrap();
        dump.bit_writer().write_bits(11, 0x55d).unwrap();
        let record = dump.dump(&Broken).unwrap_err();
        let bits = dump.dump_bits(&Broken).unwrap_err();
        assert!(matches!(record, DumpError::Encode(_)));
        assert!(matches!(bits, DumpError::EncodeBits(_)));
        for (error, code) in [(record, "dump.encode"), (bits, "dump.encode_bits")] {
            assert!(find_source::<BadRecord>(&error).is_some());
            let report = DiagnosticReport::capture(&error);
            assert_eq!(report.code(), code);
            assert!(!format!("{dump:?} {error:?} {error} {report}").contains("PRIVATE"));
        }
        assert_eq!(dump.bytes_dumped(), 0);
        assert_eq!(dump.bit_writer().bits_written(), 11);
        dump.dump_bytes(&[0x42]).unwrap();
        assert_eq!(dump.bytes_dumped(), 3);
        assert_eq!(std::fs::read(path).unwrap(), [0xab, 0xa0, 0x42]);
    }

    #[test]
    fn output_setup_keeps_the_io_source_without_printing_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("PRIVATE_DIRECTORY");
        std::fs::create_dir(&existing).unwrap();
        let error = FileDump::new(existing.to_str().unwrap()).unwrap_err();
        assert!(matches!(error, DumpError::Open(_)));
        assert!(find_source::<io::Error>(&error).is_some());
        let report = DiagnosticReport::capture(&error);
        assert!(report.to_string().contains("dump.replace"));
        assert!(!format!("{error} {error:?} {report}").contains("PRIVATE_"));
        assert!(existing.is_dir());
    }

    #[test]
    fn interrupted_then_partial_write_retains_only_the_unwritten_suffix() {
        #[derive(Default)]
        struct ShortWrite(usize);
        impl Write for ShortWrite {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                self.0 += 1;
                match self.0 {
                    1 => Err(io::ErrorKind::Interrupted.into()),
                    2 => Ok(2),
                    _ => Err(io::Error::new(io::ErrorKind::BrokenPipe, "PRIVATE_SINK")),
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut pending = b"abcd".to_vec();
        let mut written = 10;
        let error =
            write_pending(&mut ShortWrite::default(), &mut pending, &mut written).unwrap_err();
        assert_eq!(written, 12);
        assert_eq!(pending, b"cd");
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "io.broken_pipe");
        assert!(report.to_string().contains("written=12 remaining=2"));
        assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
        assert_eq!(
            find_source::<io::Error>(&error).unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
        let mut full = &mut [][..];
        let error = write_pending(&mut full, &mut pending, &mut written).unwrap_err();
        assert_eq!(DiagnosticReport::capture(&error).code(), "io.write_zero");
        assert_eq!(written, 12);
        let mut tail = Vec::new();
        write_pending(&mut tail, &mut pending, &mut written).unwrap();
        assert_eq!(tail, b"cd");
        assert!(pending.is_empty());
        assert_eq!(written, 14);
    }
}
