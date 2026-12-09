use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, WireDecodeWith};

use crate::{
    chunk::{ChunkMessageCommonHeader, errors::ChunkMessageError},
    commands,
};

use super::{RtmpMessageType, RtmpUserMessageBody};

impl WireDecodeWith<(amf_formats::Version, bool, &ChunkMessageCommonHeader)>
    for RtmpUserMessageBody
{
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: (amf_formats::Version, bool, &ChunkMessageCommonHeader),
    ) -> Result<Self, Self::Error> {
        let (version, c2s, header) = header;
        let mut payload_reader = reader.split_sub_reader(header.message_length as usize)?;

        let message = match header.message_type_id.try_into()? {
            RtmpMessageType::AMF0Data | RtmpMessageType::AMF3Data => {
                RtmpUserMessageBody::MetaData {
                    payload: payload_reader.read_remaining_bytes(),
                }
            }
            RtmpMessageType::Audio => RtmpUserMessageBody::Audio {
                payload: payload_reader.read_remaining_bytes(),
            },
            RtmpMessageType::Video => RtmpUserMessageBody::Video {
                payload: payload_reader.read_remaining_bytes(),
            },
            RtmpMessageType::Aggregate => RtmpUserMessageBody::Aggregate {
                payload: payload_reader.read_remaining_bytes(),
            },
            RtmpMessageType::AMF0Command | RtmpMessageType::AMF3Command => {
                if c2s {
                    RtmpUserMessageBody::C2SCommand(commands::RtmpC2SCommands::decode_with(
                        &mut payload_reader,
                        version,
                    )?)
                } else {
                    RtmpUserMessageBody::S2Command(commands::RtmpS2CCommands::decode_with(
                        &mut payload_reader,
                        version,
                    )?)
                }
            }
            RtmpMessageType::AMF0SharedObject | RtmpMessageType::AMF3SharedObject => {
                RtmpUserMessageBody::SharedObject()
            }
        };

        Ok(message)
    }
}
