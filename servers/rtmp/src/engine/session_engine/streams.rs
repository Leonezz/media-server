//! NetStream commands and responses to the host's play/publish decisions.
use std::time::Instant;

use flv_adapter::FlvDemuxState;
use rtmp_formats::{
    chunk::ChunkMessageCommonHeader,
    commands::{
        DeleteStreamCommand, PauseCommand, Play2Command, PlayCommand, ReceiveAudioCommand,
        ReceiveVideoCommand, RtmpStatusCode, RtmpStatusLevel, SeekCommand,
        consts::RESPONSE_STREAM_ID,
    },
};
use server_utils::playback::AudioFallback;
use stream_types::PlaybackOptions;

use crate::errors::RtmpServerResult;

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
                    RtmpStatusLevel::Status,
                    RtmpStatusCode::PublishStart,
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
        let (code, reason) = match rejection {
            PublishRejection::NameInUse => {
                (RtmpStatusCode::PublishBadName, "stream already published")
            }
            PublishRejection::Busy => (RtmpStatusCode::PublishBusy, "stream service is busy"),
            PublishRejection::Rejected => (RtmpStatusCode::PublishRejected, "publish rejected"),
        };
        self.phase = RtmpEnginePhase::Connected;
        self.publish_scope = None;
        match reply {
            RtmpPublishReply::Call { transaction_id } => {
                self.chunk_writer.write_call_error(*transaction_id, code)?;
            }
            RtmpPublishReply::PublishCommand => {
                self.chunk_writer.write_on_status_response(
                    RtmpStatusLevel::Error,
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

    pub fn accept_play(
        &mut self,
        now: Instant,
        playback: PlaybackOptions,
        known_audio: bool,
    ) -> RtmpServerResult<()> {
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
            playback,
            fallback: AudioFallback::new(known_audio),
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
                RtmpStatusLevel::Status,
                RtmpStatusCode::PlayReset,
                "reset stream",
                self.connect_info.object_encoding,
                None,
            )?;
        }
        self.chunk_writer.write_on_status_response(
            RtmpStatusLevel::Status,
            RtmpStatusCode::PlayStart,
            "play start",
            self.connect_info.object_encoding,
            None,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    pub fn reject_play(&mut self, now: Instant, rejection: PlayRejection) -> RtmpServerResult<()> {
        let (code, reason) = match rejection {
            PlayRejection::Busy => (RtmpStatusCode::PlayBusy, "stream service is busy"),
            PlayRejection::Rejected => (RtmpStatusCode::PlayFailed, "play rejected"),
            PlayRejection::UnsupportedAudio => {
                (RtmpStatusCode::PlayFailed, "audio codec not negotiated")
            }
            PlayRejection::UnsupportedVideo => {
                (RtmpStatusCode::PlayFailed, "unsupported video codec")
            }
        };
        self.phase = RtmpEnginePhase::Connected;
        self.chunk_writer.write_on_status_response(
            RtmpStatusLevel::Error,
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
            RtmpStatusLevel::Error,
            RtmpStatusCode::PlayStreamNotFound,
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
        let reset = request.reset.unwrap_or(false);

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
            RtmpStatusLevel::Error,
            RtmpStatusCode::PlayFailed,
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
            RtmpStatusLevel::Status,
            RtmpStatusCode::DeleteStreamSuccess,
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
                (RtmpStatusCode::PauseNotify, "Paused live stream.")
            } else {
                (RtmpStatusCode::UnpauseNotify, "Unpaused live stream.")
            };
            self.chunk_writer.write_on_status_response(
                RtmpStatusLevel::Status,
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
            RtmpStatusLevel::Error,
            RtmpStatusCode::SeekFailed,
            "seek is not supported on live streams",
            self.connect_info.object_encoding,
            None,
        )?;
        Ok(())
    }
}
