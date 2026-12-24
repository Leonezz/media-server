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

use super::{
    PlayRejection, PublishRejection, RtmpEngineEvent, RtmpEnginePhase, RtmpPlayState,
    RtmpPublishReply, RtmpSessionEngine,
};

impl RtmpSessionEngine {
    // FMLE clients may send releaseStream, FCPublish and publish for one
    // target. A new name must pass the same host decision as a fresh stream.
    pub(super) fn request_publish(
        &mut self,
        raw: &str,
        reply: RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        use std::hash::BuildHasher;
        let (intent, credential) = self.publish_target(raw)?;
        self.phase = RtmpEnginePhase::PendingPublish;
        // Used only to ignore a stale FCUnpublish, never as proof of identity.
        self.publish_scope = Some((intent.clone(), self.scope_hash.hash_one(&credential)));
        self.events.push_back(RtmpEngineEvent::PublishRequested {
            intent,
            credential,
            reply,
        });
        Ok(())
    }

    pub fn confirm_publish(
        &mut self,
        now: Instant,
        reply: &RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        self.phase = RtmpEnginePhase::Publishing;
        self.write_publish_success(reply)?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }
    pub fn accept_publish(
        &mut self,
        now: Instant,
        reply: &RtmpPublishReply,
    ) -> RtmpServerResult<()> {
        self.ingress_demux = FlvDemuxState::single_video_track();
        self.confirm_publish(now, reply)
    }

    fn write_publish_success(&mut self, reply: &RtmpPublishReply) -> RtmpServerResult<()> {
        match reply {
            RtmpPublishReply::Call { transaction_id } => {
                self.chunk_writer
                    .write_call_response(true, *transaction_id, None, None)?;
            }
            RtmpPublishReply::PublishCommand => {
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
        rejection: PublishRejection,
    ) -> RtmpServerResult<()> {
        use rtmp_formats::commands::consts::publish_status;
        let (code, reason) = match rejection {
            PublishRejection::NameInUse => {
                (publish_status::NAME_IN_USE, "stream already published")
            }
            PublishRejection::Busy => (publish_status::BUSY, "stream service is busy"),
            PublishRejection::Rejected => (publish_status::REJECTED, "publish rejected"),
        };
        self.phase = RtmpEnginePhase::Connected;
        self.publish_scope = None;
        match reply {
            RtmpPublishReply::Call { transaction_id } => {
                let response = [(
                    "code".to_owned(),
                    amf_formats::string(code, amf_formats::Version::Amf0),
                )]
                .into();
                self.chunk_writer.write_call_response(
                    false,
                    *transaction_id,
                    None,
                    Some(response),
                )?;
            }
            RtmpPublishReply::PublishCommand => {
                self.chunk_writer.write_on_status_response(
                    response_level::ERROR,
                    code,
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

        self.flv_mux = flv_adapter::FlvMuxState::default();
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

    pub fn reject_play(&mut self, now: Instant, rejection: PlayRejection) -> RtmpServerResult<()> {
        let (code, reason) = match rejection {
            PlayRejection::Busy => (
                rtmp_formats::commands::consts::play_status::BUSY,
                "stream service is busy",
            ),
            PlayRejection::Rejected => (response_code::NET_STREAM_PLAY_FAILED, "play rejected"),
            PlayRejection::UnsupportedAudio => (
                response_code::NET_STREAM_PLAY_FAILED,
                "audio codec not negotiated",
            ),
        };
        self.phase = RtmpEnginePhase::Connected;
        self.chunk_writer.write_on_status_response(
            response_level::ERROR,
            code,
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
            rtmp_formats::commands::consts::play_status::NOT_FOUND,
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
        let (intent, credential) = self.play_target(&request.stream_name)?;
        self.publish_scope = None;
        let message_stream_id = header.message_stream_id;
        let reset = request.reset;

        self.phase = RtmpEnginePhase::PendingPlay {
            message_stream_id,
            reset,
        };
        self.events.push_back(RtmpEngineEvent::PlayRequested {
            intent,
            credential,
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

        self.ignored_command("rtmp.missing_play_name");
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
        _request: DeleteStreamCommand,
    ) -> RtmpServerResult<()> {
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

        self.publish_scope = None;
        self.events.push_back(RtmpEngineEvent::StreamDeleted);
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
            self.ignored_command("rtmp.not_playing");
        }
        Ok(())
    }

    pub(super) fn handle_seek(&mut self, _request: SeekCommand) -> RtmpServerResult<()> {
        self.ignored_command("rtmp.live_seek");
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
