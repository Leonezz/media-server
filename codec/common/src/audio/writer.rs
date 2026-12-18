use wire_codec::{ByteWriter, WireEncode};

use yams_diagnostics::{ResultExt, frame};

use crate::errors::CodecCommonError;

use super::AudioConfig;

impl WireEncode for AudioConfig {
    type Error = CodecCommonError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::AAC(config) => {
                let bytes = config
                    .to_bytes()
                    .ctx(CodecCommonError::WriteAudioConfigFailed, |_| {
                        frame!("codec.encode_audio_config", codec = "AAC")
                    })?;
                writer.write_slice(&bytes);
                Ok(())
            }
            Self::Opus(config) => {
                config
                    .to_opus_head()
                    .ctx(CodecCommonError::WriteAudioConfigFailed, |_| {
                        frame!("codec.prepare_opus_head")
                    })?
                    .encode(writer)
                    .ctx(CodecCommonError::WriteAudioConfigFailed, |_| {
                        frame!("codec.encode_audio_config", codec = "OPUS")
                    })?;
                Ok(())
            }
        }
    }
}
