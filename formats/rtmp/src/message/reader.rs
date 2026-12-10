use tokio_util::bytes::Buf;
use wire_codec::{ByteCursor, ByteReader, StructSchema, WireDecodeWith, WireInspectWith};

use crate::{
    chunk::{ChunkMessageCommonHeader, errors::ChunkMessageError},
    commands,
};

use super::{RtmpMessageType, RtmpUserMessageBody};

impl WireInspectWith<(amf_formats::Version, bool, &ChunkMessageCommonHeader)>
    for RtmpUserMessageBody
{
    type Error = ChunkMessageError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        cursor: &mut C,
        header: (amf_formats::Version, bool, &ChunkMessageCommonHeader),
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (version, c2s, header) = header;
        cursor.sub_bytes(
            f.payload,
            header.message_length as usize,
            |payload_cursor| {
                let message = match header.message_type_id.try_into()? {
                    RtmpMessageType::AMF0Data | RtmpMessageType::AMF3Data => {
                        RtmpUserMessageBody::MetaData {
                            payload: payload_cursor.remaining_bytes(f.metadata),
                        }
                    }
                    RtmpMessageType::Audio => RtmpUserMessageBody::Audio {
                        payload: payload_cursor.remaining_bytes(f.audio),
                    },
                    RtmpMessageType::Video => RtmpUserMessageBody::Video {
                        payload: payload_cursor.remaining_bytes(f.video),
                    },
                    RtmpMessageType::Aggregate => RtmpUserMessageBody::Aggregate {
                        payload: payload_cursor.remaining_bytes(f.aggregate),
                    },
                    RtmpMessageType::AMF0Command | RtmpMessageType::AMF3Command => {
                        if c2s {
                            RtmpUserMessageBody::C2SCommand(
                                payload_cursor.scope(f.command, |c| {
                                    commands::RtmpC2SCommands::decode_wire_with(c, version)
                                })?,
                            )
                        } else {
                            RtmpUserMessageBody::S2Command(
                                payload_cursor.scope(f.command, |c| {
                                    commands::RtmpS2CCommands::decode_wire_with(c, version)
                                })?,
                            )
                        }
                    }
                    RtmpMessageType::AMF0SharedObject | RtmpMessageType::AMF3SharedObject => {
                        RtmpUserMessageBody::SharedObject()
                    }
                };

                Ok(message)
            },
        )
    }
}

impl WireDecodeWith<(amf_formats::Version, bool, &ChunkMessageCommonHeader)>
    for RtmpUserMessageBody
{
    type Error = ChunkMessageError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        header: (amf_formats::Version, bool, &ChunkMessageCommonHeader),
    ) -> Result<Self, Self::Error> {
        Self::decode_wire_with(reader, header)
    }
}
