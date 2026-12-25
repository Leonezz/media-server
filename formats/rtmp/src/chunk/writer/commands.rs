use super::{
    ChunkMessageResult, RtmpChunkMessageBody, RtmpMessageType, RtmpUserMessageBody, Writer, csid,
};
use crate::commands::{
    CallCommandRequest, CallCommandResponse, ConnectCommandRequest, ConnectCommandResponse,
    CreateStreamCommandRequest, CreateStreamCommandResponse, DeleteStreamCommand,
    EnhancedRtmpCapabilities, OnStatusCommand, PauseCommand, Play2Command, PlayCommand,
    PublishCommand, ReceiveAudioCommand, ReceiveVideoCommand, RtmpC2SCommands, RtmpS2CCommands,
    SeekCommand,
    consts::s2c_command_names::{self, ON_STATUS},
};
use std::collections::HashMap;
use tokio_util::either::Either;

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
        code: &str,
        level: &str,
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
        let mut information = HashMap::new();
        information.insert("level".into(), amf_formats::string(level, encoding));
        information.insert("code".into(), amf_formats::string(code, encoding));
        information.insert(
            "description".into(),
            amf_formats::string(description, encoding),
        );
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
        level: &str,
        code: &str,
        description: &str,
        encoding: amf_formats::Version,
        additional: Option<HashMap<String, amf_formats::Value>>,
    ) -> ChunkMessageResult<()> {
        let mut info_object = HashMap::new();
        info_object.insert("level".into(), amf_formats::string(level, encoding));
        info_object.insert("code".into(), amf_formats::string(code, encoding));
        info_object.insert(
            "description".into(),
            amf_formats::string(description, encoding),
        );
        if let Some(additional) = additional {
            info_object.extend(additional);
        }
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
