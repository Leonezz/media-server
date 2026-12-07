use wire_codec::{ByteWriter, WireEncodeWith};

use crate::chunk::errors::ChunkMessageError;

use super::RtmpUserMessageBody;

impl WireEncodeWith<amf_formats::Version> for RtmpUserMessageBody {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        match self {
            RtmpUserMessageBody::C2SCommand(command) => command.encode_with(writer, version),
            RtmpUserMessageBody::S2Command(command) => command.encode_with(writer, version),
            RtmpUserMessageBody::MetaData { payload }
            | RtmpUserMessageBody::Audio { payload }
            | RtmpUserMessageBody::Video { payload }
            | RtmpUserMessageBody::Aggregate { payload } => {
                writer.write_slice(payload);
                Ok(())
            }
            RtmpUserMessageBody::SharedObject() => todo!(),
        }
    }
}
