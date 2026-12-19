use wire_codec::{ByteWriter, WireEncode};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::CodecCommonError;

use super::AudioConfig;

impl WireEncode for AudioConfig {
    type Error = CodecCommonError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        match self {
            Self::AAC(config) => {
                let bytes =
                    config
                        .to_bytes()
                        .ctx(CodecCommonError::WriteAudioConfigFailed, |error| {
                            frame!("codec.encode_audio_config", codec = "AAC")
                                .with_reason(error.diagnostic())
                        })?;
                writer.write_slice(&bytes);
                Ok(())
            }
            Self::Opus(config) => {
                config
                    .to_opus_head()
                    .ctx(CodecCommonError::WriteAudioConfigFailed, |error| {
                        frame!("codec.prepare_opus_head").with_reason(error.diagnostic())
                    })?
                    .encode(writer)
                    .ctx(CodecCommonError::WriteAudioConfigFailed, |error| {
                        frame!("codec.encode_audio_config", codec = "OPUS")
                            .with_reason(error.diagnostic())
                    })?;
                Ok(())
            }
        }
    }
}
