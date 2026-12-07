use wire_codec::{ByteWriter, WireEncode};

use crate::errors::CodecCommonError;

use super::AudioConfig;

impl WireEncode for AudioConfig {
    type Error = CodecCommonError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::AAC(config) => {
                let bytes = config.to_bytes().map_err(|err| {
                    CodecCommonError::WriteAudioConfigFailed(
                        Box::new(self.clone()),
                        format!("{}", err),
                    )
                })?;
                writer.write_slice(&bytes);
                Ok(())
            }
            Self::Opus(config) => {
                let head = config.to_opus_head().map_err(|err| {
                    CodecCommonError::WriteAudioConfigFailed(
                        Box::new(self.clone()),
                        format!("{}", err),
                    )
                })?;
                head.encode(writer)?;
                Ok(())
            }
        }
    }
}
