use std::{
    fmt::Debug,
    io::{self, Write},
};

use wire_codec::MsbBitWriter;

use crate::dump::DumpTool;

pub struct FileDump {
    file: std::fs::File,
    writer: MsbBitWriter,
    bytes_written: usize,
    name: String,
}

impl Debug for FileDump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "name: {}, bytes_written: {}",
            self.name, self.bytes_written
        )
    }
}

impl FileDump {
    pub fn new(name: &str) -> std::io::Result<Self> {
        if std::path::Path::new(name).exists() {
            std::fs::remove_file(name)?;
        } else {
            std::fs::create_dir_all(
                std::path::Path::new(name)
                    .parent()
                    .unwrap_or(std::path::Path::new("./")),
            )?;
        }
        let file = std::fs::File::create(name)?;
        let writer = MsbBitWriter::with_capacity(1024);
        Ok(Self {
            file,
            name: name.to_string(),
            writer,
            bytes_written: 0,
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

    fn flush(&mut self) -> io::Result<()> {
        let writer = std::mem::take(&mut self.writer);
        let buffer = writer.into_vec();
        self.bytes_written += buffer.len();
        self.file.write_all(&buffer)?;
        self.file.flush()?;
        Ok(())
    }

    fn bytes_dumped(&self) -> usize {
        self.bytes_written
    }
}
