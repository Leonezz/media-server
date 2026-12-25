use std::collections::HashMap;

use tokio_util::either::Either;

use super::{
    ChunkMessageResult, RtmpChunkMessageBody, RtmpMessageType, RtmpUserMessageBody, Writer, csid,
};
use crate::commands::{
    CallCommandRequest, CallCommandResponse, ConnectCommandRequest, ConnectCommandResponse,
    CreateStreamCommandRequest, CreateStreamCommandResponse, DeleteStreamCommand,
    EnhancedRtmpCapabilities, OnStatusCommand, PauseCommand, Play2Command, PlayCommand,
    PublishCommand, ReceiveAudioCommand, ReceiveVideoCommand, RtmpC2SCommands, RtmpS2CCommands,
    RtmpStatusCode, RtmpStatusLevel, SeekCommand,
    consts::s2c_command_names::{self, ON_STATUS},
};

fn status_fields(
    level: RtmpStatusLevel,
    code: RtmpStatusCode,
    description: &str,
    encoding: amf_formats::Version,
    mut fields: HashMap<String, amf_formats::Value>,
) -> HashMap<String, amf_formats::Value> {
    // Extensions may supply e.g. tcUrl, but cannot override the response.
    for (key, value) in [
        ("level", level.as_str()),
        ("code", code.as_str()),
        ("description", description),
    ] {
        fields.insert(key.into(), amf_formats::string(value, encoding));
    }
    fields
}

impl Writer {
    pub fn write_connect_request(
        &mut self,
        message: ConnectCommandRequest,
    ) -> ChunkMessageResult<()> {
        let version = message.command_object.object_encoding;
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Connect(message)),
            version,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn write_connect_response(
        &mut self,
        success: bool,
        transaction_id: f64,
        fmsver: &str,
        capabilities: f64,
        enhanced: EnhancedRtmpCapabilities,
        level: RtmpStatusLevel,
        code: RtmpStatusCode,
        description: &str,
        encoding: amf_formats::Version,
    ) -> ChunkMessageResult<()> {
        let mut properties = HashMap::new();
        properties.insert("fmsVer".into(), amf_formats::string(fmsver, encoding));
        properties.insert(
            "capabilities".into(),
            amf_formats::number(capabilities, encoding),
        );

        enhanced.insert_into(&mut properties, encoding);
        let mut information = status_fields(level, code, description, encoding, HashMap::new());
        information.insert(
            "objectEncoding".into(),
            amf_formats::number(encoding as u8, encoding),
        );
        self.write_command(
            RtmpUserMessageBody::S2Command(RtmpS2CCommands::Connect(ConnectCommandResponse {
                success,
                transaction_id: transaction_id as u8,
                properties: Some(properties),
                information: Some(Either::Right(information)),
            })),
            encoding,
        )
    }

    pub fn write_call_request(&mut self, message: CallCommandRequest) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Call(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_call_response(
        &mut self,
        success: bool,
        transaction_id: f64,
        command_object: Option<HashMap<String, amf_formats::Value>>,
        response: Option<HashMap<String, amf_formats::Value>>,
    ) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::S2Command(RtmpS2CCommands::Call(CallCommandResponse {
                command_name: if success {
                    s2c_command_names::RESULT.to_string()
                } else {
                    s2c_command_names::ERROR.to_string()
                },
                transaction_id,
                command_object,
                response,
            })),
            amf_formats::Version::Amf0,
        )
    }

    /// Send a code-only RPC error, as used by releaseStream and FCPublish.
    pub fn write_call_error(
        &mut self,
        transaction_id: f64,
        code: RtmpStatusCode,
    ) -> ChunkMessageResult<()> {
        let value = amf_formats::string(code.as_str(), amf_formats::Version::Amf0);
        self.write_call_response(
            false,
            transaction_id,
            None,
            Some([("code".into(), value)].into()),
        )
    }

    pub fn write_create_stream_request(
        &mut self,
        message: CreateStreamCommandRequest,
    ) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::CreateStream(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_create_stream_response(
        &mut self,
        success: bool,
        transaction_id: f64,
        command_object: Option<HashMap<String, amf_formats::Value>>,
        stream_id: f64,
    ) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::S2Command(RtmpS2CCommands::CreateStream(
                CreateStreamCommandResponse {
                    success,
                    transaction_id,
                    command_object,
                    stream_id,
                },
            )),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_play_request(&mut self, message: PlayCommand) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Play(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_play2_request(&mut self, message: Play2Command) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Play2(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_delete_stream_request(
        &mut self,
        message: DeleteStreamCommand,
    ) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::DeleteStream(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_receive_audio_request(
        &mut self,
        message: ReceiveAudioCommand,
    ) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::ReceiveAudio(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_receive_video_request(
        &mut self,
        message: ReceiveVideoCommand,
    ) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::ReceiveVideo(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_publish_request(&mut self, message: PublishCommand) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Publish(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_seek_request(&mut self, message: SeekCommand) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Seek(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_pause_request(&mut self, message: PauseCommand) -> ChunkMessageResult<()> {
        self.write_command(
            RtmpUserMessageBody::C2SCommand(RtmpC2SCommands::Pause(message)),
            amf_formats::Version::Amf0,
        )
    }

    pub fn write_on_status_response(
        &mut self,
        level: RtmpStatusLevel,
        code: RtmpStatusCode,
        description: &str,
        encoding: amf_formats::Version,
        additional: Option<HashMap<String, amf_formats::Value>>,
    ) -> ChunkMessageResult<()> {
        let info_object = status_fields(
            level,
            code,
            description,
            encoding,
            additional.unwrap_or_default(),
        );
        self.write_command(
            RtmpUserMessageBody::S2Command(RtmpS2CCommands::OnStatus(OnStatusCommand {
                command_name: ON_STATUS.into(),
                transaction_id: 0,
                info_object,
            })),
            amf_formats::Version::Amf0,
        )
    }

    fn write_command(
        &mut self,
        command: RtmpUserMessageBody,
        version: amf_formats::Version,
    ) -> ChunkMessageResult<()> {
        self.write_message(
            csid::NET_CONNECTION_COMMAND,
            0,
            0,
            RtmpMessageType::AMF0Command.into(),
            RtmpChunkMessageBody::RtmpUserMessage(Box::new(command)),
            version,
        )
    }
}
