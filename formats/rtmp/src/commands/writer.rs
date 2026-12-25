use num::ToPrimitive;
use tokio_util::either::Either;
use wire_codec::{ByteWriter, WireEncode, WireEncodeWith};

use crate::chunk::errors::ChunkMessageError;

use super::{
    CallCommandRequest, CallCommandResponse, ConnectCommandRequest, ConnectCommandResponse,
    CreateStreamCommandRequest, CreateStreamCommandResponse, DeleteStreamCommand, OnStatusCommand,
    PauseCommand, Play2Command, PlayCommand, PublishCommand, ReceiveAudioCommand,
    ReceiveVideoCommand, RtmpC2SCommands, RtmpS2CCommands, SeekCommand,
    consts::{c2s_command_names, s2c_command_names},
};

impl WireEncodeWith<amf_formats::Version> for RtmpC2SCommands {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        amf_version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        match self {
            RtmpC2SCommands::Connect(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::Call(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::CreateStream(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::Play(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::Play2(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::DeleteStream(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::ReceiveAudio(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::ReceiveVideo(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::Publish(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::Seek(command) => command.encode_with(writer, amf_version),
            RtmpC2SCommands::Pause(command) => command.encode_with(writer, amf_version),
        }
    }
}

impl WireEncodeWith<amf_formats::Version> for ConnectCommandRequest {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        amf_version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::CONNECT, writer, amf_version)?;
        amf_formats::Value::write_number(1, writer, amf_version)?;
        amf_formats::Value::write_nullable_object(
            Some(self.command_object.clone()),
            writer,
            amf_version,
        )?;
        amf_formats::Value::write_nullable_object(
            self.optional_user_arguments.clone(),
            writer,
            amf_version,
        )?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for CallCommandRequest {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(&self.procedure_name, writer, version)?;
        amf_formats::Value::write_number(self.transaction_id, writer, version)?;
        amf_formats::Value::write_nullable_object(self.command_object.clone(), writer, version)?;

        if let Some(opt_args) = &self.optional_arguments {
            match opt_args {
                Either::Left(any) => any.encode(writer)?,
                Either::Right(object) => amf_formats::Value::write_nullable_object(
                    Some(object.clone()),
                    writer,
                    version,
                )?,
            }
        }
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for CreateStreamCommandRequest {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::CREATE_STREAM, writer, version)?;
        amf_formats::Value::write_number(self.transaction_id, writer, version)?;
        amf_formats::Value::write_nullable_object(self.command_object.clone(), writer, version)?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for PlayCommand {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::PLAY, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_str(&self.stream_name, writer, version)?;
        amf_formats::Value::write_number(self.start.to_f64().unwrap(), writer, version)?;
        amf_formats::Value::write_number(self.duration.to_f64().unwrap(), writer, version)?;
        if let Some(reset) = self.reset {
            amf_formats::Value::write_bool(reset, writer, version)?;
        }
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for Play2Command {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::PLAY2, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_nullable_object(Some(self.parameters.clone()), writer, version)?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for DeleteStreamCommand {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::DELETE_STREAM, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_number(self.stream_id, writer, version)?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for ReceiveAudioCommand {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::RECEIVE_AUDIO, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_bool(self.bool_flag, writer, version)?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for ReceiveVideoCommand {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::RECEIVE_VIDEO, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_bool(self.bool_flag, writer, version)?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for PublishCommand {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::PUBLISH, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_str(&self.publishing_name, writer, version)?;
        amf_formats::Value::write_str(&self.publishing_type, writer, version)?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for SeekCommand {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::SEEK, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_number(
            self.milliseconds
                .to_f64()
                .expect("milliseconds overflow f64"),
            writer,
            version,
        )?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for PauseCommand {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(c2s_command_names::PAUSE, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_bool(self.pause_flag, writer, version)?;
        amf_formats::Value::write_number(
            self.milliseconds
                .to_f64()
                .expect("milliseconds overflow f64"),
            writer,
            version,
        )?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for RtmpS2CCommands {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        match self {
            RtmpS2CCommands::Connect(command) => command.encode_with(writer, version),
            RtmpS2CCommands::CreateStream(command) => command.encode_with(writer, version),
            RtmpS2CCommands::Call(command) => command.encode_with(writer, version),
            RtmpS2CCommands::OnStatus(command) => command.encode_with(writer, version),
        }
    }
}

impl WireEncodeWith<amf_formats::Version> for ConnectCommandResponse {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        let command_name = if self.success {
            s2c_command_names::RESULT
        } else {
            s2c_command_names::ERROR
        };
        amf_formats::Value::write_str(command_name, writer, version)?;
        amf_formats::Value::write_number(1, writer, version)?;
        amf_formats::Value::write_nullable_object(self.properties.clone(), writer, version)?;
        if let Some(info) = &self.information {
            match info {
                Either::Left(any) => any.encode(writer)?,
                Either::Right(object) => amf_formats::Value::write_nullable_object(
                    Some(object.clone()),
                    writer,
                    version,
                )?,
            }
        }
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for CreateStreamCommandResponse {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        let command_name = if self.success {
            s2c_command_names::RESULT
        } else {
            s2c_command_names::ERROR
        };
        amf_formats::Value::write_str(command_name, writer, version)?;
        amf_formats::Value::write_number(self.transaction_id, writer, version)?;
        amf_formats::Value::write_nullable_object(self.command_object.clone(), writer, version)?;
        amf_formats::Value::write_number(self.stream_id, writer, version)?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for CallCommandResponse {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(&self.command_name, writer, version)?;
        amf_formats::Value::write_number(self.transaction_id, writer, version)?;
        amf_formats::Value::write_nullable_object(self.command_object.clone(), writer, version)?;
        amf_formats::Value::write_nullable_object(self.response.clone(), writer, version)?;
        Ok(())
    }
}

impl WireEncodeWith<amf_formats::Version> for OnStatusCommand {
    type Error = ChunkMessageError;

    fn encode_with(
        &self,
        writer: &mut ByteWriter<'_>,
        version: amf_formats::Version,
    ) -> Result<(), Self::Error> {
        amf_formats::Value::write_str(s2c_command_names::ON_STATUS, writer, version)?;
        amf_formats::Value::write_number(0, writer, version)?;
        amf_formats::Value::write_null(writer, version)?;
        amf_formats::Value::write_nullable_object(Some(self.info_object.clone()), writer, version)?;
        Ok(())
    }
}
