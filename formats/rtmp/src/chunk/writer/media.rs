use super::{
    Bytes, ChunkMessageResult, RtmpChunkMessageBody, RtmpMessageType, RtmpUserMessageBody, Writer,
    csid,
};

impl Writer {
    pub fn write_meta(&mut self, payload: Bytes, timestamp: u32) -> ChunkMessageResult<()> {
        self.write_meta_on_stream(0, payload, timestamp)
    }

    pub fn write_meta_on_stream(
        &mut self,
        message_stream_id: u32,
        payload: Bytes,
        timestamp: u32,
    ) -> ChunkMessageResult<()> {
        self.write_message(
            csid::NET_CONNECTION_COMMAND2,
            message_stream_id,
            timestamp,
            RtmpMessageType::AMF0Data.into(),
            RtmpChunkMessageBody::RtmpUserMessage(Box::new(RtmpUserMessageBody::MetaData {
                payload,
            })),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_audio(&mut self, payload: Bytes, timestamp: u32) -> ChunkMessageResult<()> {
        self.write_audio_on_stream(0, payload, timestamp)
    }

    pub fn write_audio_on_stream(
        &mut self,
        message_stream_id: u32,
        payload: Bytes,
        timestamp: u32,
    ) -> ChunkMessageResult<()> {
        self.write_message(
            csid::AUDIO,
            message_stream_id,
            timestamp,
            RtmpMessageType::Audio.into(),
            RtmpChunkMessageBody::RtmpUserMessage(Box::new(RtmpUserMessageBody::Audio { payload })),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_video(&mut self, payload: Bytes, timestamp: u32) -> ChunkMessageResult<()> {
        self.write_video_on_stream(0, payload, timestamp)
    }

    pub fn write_video_on_stream(
        &mut self,
        message_stream_id: u32,
        payload: Bytes,
        timestamp: u32,
    ) -> ChunkMessageResult<()> {
        self.write_message(
            csid::VIDEO,
            message_stream_id,
            timestamp,
            RtmpMessageType::Video.into(),
            RtmpChunkMessageBody::RtmpUserMessage(Box::new(RtmpUserMessageBody::Video { payload })),
            amf_formats::Version::Amf0,
        )
    }
}
