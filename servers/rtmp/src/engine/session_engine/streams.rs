//! NetStream commands and responses to the host's play/publish decisions.
use std::time::Instant;

use flv_adapter::FlvDemuxState;
use rtmp_formats::{
    chunk::ChunkMessageCommonHeader,
    commands::{
        DeleteStreamCommand, PauseCommand, Play2Command, PlayCommand, ReceiveAudioCommand,
        ReceiveVideoCommand, SeekCommand, consts::RESPONSE_STREAM_ID,
    },
};

use crate::{
    consts::{response_code, response_level},
    errors::RtmpServerResult,
};

use super::{RtmpEngineEvent, RtmpEnginePhase, RtmpPlayState, RtmpPublishReply, RtmpSessionEngine};

impl RtmpSessionEngine {
    // FMLE clients may send releaseStream, FCPublish and publish for one
    // target. A new name must pass the same host decision as a fresh stream.
    pub(super) fn request_publish(
        &mut self,
        raw: &str,
        reply: RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        let (stream_name, query) = Self::parse_stream_target(raw)?;
        if self.is_publishing() && self.stream_properties.stream_name == stream_name {
            return self.write_publish_success(&reply);
        }
        self.apply_stream_target(&stream_name, query);
        self.phase = RtmpEnginePhase::PendingPublish;
        self.events.push_back(RtmpEngineEvent::PublishRequested {
            app: self.stream_properties.app.clone(),
            stream_name,
            stream_context: self.stream_properties.stream_context.clone(),
            reply,
        });
        Ok(())
    }

    pub fn accept_publish(
        &mut self,
        now: Instant,
        reply: &RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        self.ingress_demux = FlvDemuxState::single_video_track();
        self.phase = RtmpEnginePhase::Publishing;
        self.write_publish_success(reply)?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    fn write_publish_success(&mut self, reply: &RtmpPublishReply) -> RtmpServerResult<()> {
        match reply {
            RtmpPublishReply::Call { transaction_id } => {
                self.chunk_writer
                    .write_call_response(true, *transaction_id, None, None)?;
            }
            RtmpPublishReply::PublishCommand { .. } => {
                self.chunk_writer.write_on_status_response(
                    response_level::STATUS,
                    response_code::NET_STREAM_PUBLISH_START_SUCCESS,
                    "publish start",
                    self.connect_info.object_encoding,
                    None,
                )?;
            }
        }
        Ok(())
    }

    pub fn reject_publish(
        &mut self,
        now: Instant,
        reply: &RtmpPublishReply,
        reason: &str,
    ) -> RtmpServerResult<()> {
        self.phase = RtmpEnginePhase::Connected;
        match reply {
            RtmpPublishReply::Call { transaction_id } => {
                self.chunk_writer
                    .write_call_response(false, *transaction_id, None, None)?;
            }
            RtmpPublishReply::PublishCommand { .. } => {
                self.chunk_writer.write_on_status_response(
                    response_level::ERROR,
                    response_code::NET_STREAM_PUBLISH_REJECTED,
                    reason,
                    self.connect_info.object_encoding,
                    None,
                )?;
            }
        }
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub fn accept_play(&mut self, now: Instant) -> RtmpServerResult<()> {
        let (message_stream_id, reset) = match self.phase {
            RtmpEnginePhase::PendingPlay {
                message_stream_id,
                reset,
            } => (message_stream_id, reset),
            _ => (u32::from(RESPONSE_STREAM_ID), false),
        };

        self.egress_nalu_length = None;
        self.phase = RtmpEnginePhase::Playing(RtmpPlayState {
            message_stream_id,
            receive_audio: self.client_receive_audio,
            receive_video: self.client_receive_video,
            paused: false,
            buffer_length_ms: self.client_buffer_length_ms,
        });

        self.chunk_writer
            .write_set_chunk_size(self.flow_control.out_chunk_size)?;
        self.chunk_writer.write_stream_begin(message_stream_id)?;
        if reset {
            self.chunk_writer.write_on_status_response(
                response_level::STATUS,
                response_code::NET_STREAM_PLAY_RESET,
                "reset stream",
                self.connect_info.object_encoding,
                None,
            )?;
        }
        self.chunk_writer.write_on_status_response(
            response_level::STATUS,
            response_code::NET_STREAM_PLAY_START,
            "play start",
            self.connect_info.object_encoding,
            None,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub fn reject_play_auth(&mut self, now: Instant, reason: &str) -> RtmpServerResult<()> {
        self.phase = RtmpEnginePhase::Connected;
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            response_code::NET_STREAM_PLAY_FAILED,
            reason,
            self.connect_info.object_encoding,
            None,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub fn reject_play_not_found(&mut self, now: Instant) -> RtmpServerResult<()> {
        let message_stream_id = match self.phase {
            RtmpEnginePhase::PendingPlay {
                message_stream_id, ..
            } => message_stream_id,
            _ => u32::from(RESPONSE_STREAM_ID),
        };
        self.phase = RtmpEnginePhase::Connected;
        self.chunk_writer
            .write_set_chunk_size(self.flow_control.out_chunk_size)?;
        self.chunk_writer.write_stream_begin(message_stream_id)?;
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            response_code::NET_STREAM_PLAY_NOT_FOUND,
            "stream not found",
            self.connect_info.object_encoding,
            None,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub(super) fn handle_play(
        &mut self,
        request: PlayCommand,
        header: &ChunkMessageCommonHeader,
    ) -> RtmpServerResult<()> {
        let (stream_name, query) = Self::parse_stream_target(&request.stream_name)?;
        self.apply_stream_target(&stream_name, query);
        let message_stream_id = header.message_stream_id;
        let reset = request.reset;

        self.phase = RtmpEnginePhase::PendingPlay {
            message_stream_id,
            reset,
        };
        self.events.push_back(RtmpEngineEvent::PlayRequested {
            app: self.stream_properties.app.clone(),
            stream_name,
            stream_context: self.stream_properties.stream_context.clone(),
            message_stream_id,
            reset,
        });
        Ok(())
    }

    pub(super) fn handle_play2(
        &mut self,
        request: Play2Command,
        header: &ChunkMessageCommonHeader,
    ) -> RtmpServerResult<()> {
        if let Some(stream_val) = request.parameters.get("streamName")
            && let Some(stream_str) = stream_val.try_as_str()
        {
            return self.handle_play(PlayCommand::new(stream_str, -2, -1, false), header);
        }

        tracing::warn!(
            "unsupported play2 request without streamName: {:?}",
            request
        );
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            response_code::NET_STREAM_PLAY_FAILED,
            "play2 dynamic transition not supported",
            self.connect_info.object_encoding,
            None,
        )?;
        Ok(())
    }

    pub(super) fn handle_delete_stream(
        &mut self,
        request: DeleteStreamCommand,
    ) -> RtmpServerResult<()> {
        tracing::info!("rtmp deleteStream request: {:?}", request);
        let was_publishing = matches!(self.phase, RtmpEnginePhase::Publishing);
        let was_playing = matches!(self.phase, RtmpEnginePhase::Playing(_));
        if was_publishing || was_playing {
            self.phase = RtmpEnginePhase::Connected;
        }

        self.chunk_writer.write_on_status_response(
            response_level::STATUS,
            response_code::NET_STREAM_DELETE_SUCCESS,
            "delete stream success",
            self.connect_info.object_encoding,
            None,
        )?;

        self.events.push_back(RtmpEngineEvent::StreamDeleted {
            app: self.stream_properties.app.clone(),
            stream_name: self.stream_properties.stream_name.clone(),
            was_publishing,
            was_playing,
        });
        Ok(())
    }

    pub(super) fn handle_receive_audio(&mut self, request: ReceiveAudioCommand) {
        self.client_receive_audio = request.bool_flag;
        if let RtmpEnginePhase::Playing(play) = &mut self.phase {
            play.receive_audio = request.bool_flag;
        }
    }

    pub(super) fn handle_receive_video(&mut self, request: ReceiveVideoCommand) {
        self.client_receive_video = request.bool_flag;
        if let RtmpEnginePhase::Playing(play) = &mut self.phase {
            play.receive_video = request.bool_flag;
        }
    }

    pub(super) fn handle_pause(&mut self, request: PauseCommand) -> RtmpServerResult<()> {
        if let RtmpEnginePhase::Playing(play) = &mut self.phase {
            play.paused = request.pause_flag;
            let (code, desc) = if request.pause_flag {
                (
                    response_code::NET_STREAM_PAUSE_NOTIFY,
                    "Paused live stream.",
                )
            } else {
                (
                    response_code::NET_STREAM_UNPAUSE_NOTIFY,
                    "Unpaused live stream.",
                )
            };
            self.chunk_writer.write_on_status_response(
                response_level::STATUS,
                code,
                desc,
                self.connect_info.object_encoding,
                None,
            )?;
        } else {
            tracing::debug!(
                "ignoring pause request outside Playing phase: {:?}",
                request
            );
        }
        Ok(())
    }

    pub(super) fn handle_seek(&mut self, request: SeekCommand) -> RtmpServerResult<()> {
        tracing::debug!("rejecting seek on live rtmp stream: {:?}", request);
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            response_code::NET_STREAM_SEEK_FAILED,
            "seek is not supported on live streams",
            self.connect_info.object_encoding,
            None,
        )?;
        Ok(())
    }
}
