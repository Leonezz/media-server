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
            Self::Opus(_) => Err(CodecCommonError::WriteAudioConfigFailed(
                Box::new(self.clone()),
                "opus config raw serialization is not supported".to_string(),
            )),
        }
    }
}
