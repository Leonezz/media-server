//! NetConnection transactions and NetStream lifecycle.
use std::time::Instant;

use client_utils::tap::WireTap;
use either::Either;
use rtmp_formats::commands::{
    CallCommandRequest, CapsExInfo, ConnectCommandRequest, ConnectCommandRequestObject,
    CreateStreamCommandRequest, DeleteStreamCommand, EnhancedRtmpCapabilities, FourCCInfo,
    OnStatusCommand, PlayCommand, PublishCommand, RtmpC2SCommands, RtmpS2CCommands,
    RtmpS2CCommandsType, RtmpStatusCode, RtmpStatusLevel,
    consts::{audio_codecs, c2s_command_names, four_cc, s2c_command_names, video_codecs},
    transaction_key,
};

use super::{RtmpClientEngine, RtmpClientEvent, RtmpClientMode, RtmpClientPhase, RtmpStreamEnd};
use crate::errors::{RtmpClientError, RtmpClientResult, RtmpCommandStage};

impl RtmpClientEngine {
    /// Queue graceful stream teardown commands (`FCUnpublish` when publishing + `deleteStream`)
    /// and transition the engine to `Closed`.
    pub fn initiate_close<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        if self.phase == RtmpClientPhase::Closed {
            return Ok(());
        }

        if matches!(self.phase, RtmpClientPhase::Publishing { .. })
            && let RtmpClientMode::Publish {
                send_fc_publish: true,
                ..
            } = &self.mode
        {
            self.call_stream(now, "FCUnpublish", tap)?;
        }

        if let RtmpClientPhase::WaitingPlayStart { stream_id }
        | RtmpClientPhase::WaitingPublishStart { stream_id }
        | RtmpClientPhase::Playing { stream_id }
        | RtmpClientPhase::Publishing { stream_id } = self.phase
        {
            self.write_c2s_command(
                now,
                stream_id,
                c2s_command_names::DELETE_STREAM,
                0.0,
                RtmpC2SCommands::DeleteStream(DeleteStreamCommand::new(f64::from(stream_id))),
                tap,
            )?;
        }

        self.phase = RtmpClientPhase::Closed;
        self.pending_txs.clear();
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    fn alloc_tx_id(&mut self) -> u64 {
        let id = self.next_tx_id;
        self.next_tx_id += 1;
        id
    }

    fn call_stream<T: WireTap>(
        &mut self,
        now: Instant,
        name: &str,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        let tx = self.alloc_tx_id();
        let call = CallCommandRequest {
            procedure_name: name.to_owned(),
            transaction_id: tx as f64,
            command_object: None,
            optional_arguments: Some(Either::Left(amf_formats::string(
                self.target.stream_target.clone(),
                amf_formats::Version::Amf0,
            ))),
        };
        self.write_c2s_command(now, 0, name, tx as f64, RtmpC2SCommands::Call(call), tap)?;
        self.pending_txs.insert(tx, RtmpS2CCommandsType::Call);
        Ok(())
    }

    pub(super) fn queue_connect_preamble<T: WireTap>(
        &mut self,
        now: Instant,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        self.chunk_writer
            .write_set_chunk_size(self.flow_control.out_chunk_size)?;
        self.chunk_writer
            .write_window_ack_size_message(self.config.window_ack_size)?;

        let is_play = matches!(self.mode, RtmpClientMode::Play { .. });
        let enhanced = if self.config.enable_enhanced_rtmp {
            EnhancedRtmpCapabilities::for_codecs(
                CapsExInfo {
                    support_reconnect: true,
                    support_mod_ex: true,
                    support_multi_track: true,
                    support_timestamp_nano: true,
                },
                FourCCInfo {
                    can_decode: is_play,
                    can_encode: !is_play,
                    can_forward: true,
                },
                &[
                    four_cc::HEVC,
                    four_cc::AV1,
                    four_cc::VP9,
                    four_cc::VP8,
                    four_cc::AVC,
                ],
                &[
                    four_cc::OPUS,
                    four_cc::AAC,
                    four_cc::MP3,
                    four_cc::AC3,
                    four_cc::EAC3,
                ],
            )
        } else {
            EnhancedRtmpCapabilities::default()
        };

        let req_obj = ConnectCommandRequestObject {
            app: self.target.app.clone(),
            flash_version: self.config.flash_ver.clone(),
            swf_url: String::new(),
            tc_url: self.target.tc_url.clone(),
            fpad: false,
            audio_codecs: audio_codecs::SUPPORT_SND_ALL,
            video_codecs: video_codecs::SUPPORT_VID_ALL,
            video_function: 1,
            page_url: String::new(),
            object_encoding: amf_formats::Version::Amf0,
            enhanced,
        };

        self.pending_txs.insert(1, RtmpS2CCommandsType::Connect);
        self.write_c2s_command(
            now,
            0,
            c2s_command_names::CONNECT,
            1.0,
            RtmpC2SCommands::Connect(ConnectCommandRequest::new(req_obj)),
            tap,
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }

    // An uncorrelated _error remains a rejection. Only a matching reply
    // can complete a request or supply a retryable publish status.
    fn take_pending(&mut self, id: f64, kind: RtmpS2CCommandsType) -> bool {
        let Some(key) = transaction_key(id) else {
            return false;
        };
        if self.pending_txs.get(&key) != Some(&kind) {
            return false;
        }
        self.pending_txs.remove(&key);
        true
    }

    pub(super) fn handle_s2c_command<T: WireTap>(
        &mut self,
        now: Instant,
        cmd: RtmpS2CCommands,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        match cmd {
            RtmpS2CCommands::Connect(resp) => {
                let pending =
                    self.take_pending(f64::from(resp.transaction_id), RtmpS2CCommandsType::Connect);
                if !resp.success {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: RtmpCommandStage::Connect,
                        code: RtmpStatusCode::ConnectRejected,
                    });
                }
                if !pending {
                    return Ok(());
                }

                if self.config.enable_enhanced_rtmp
                    && matches!(self.mode, RtmpClientMode::Publish { .. })
                {
                    let peer = resp.into_enhanced();
                    self.flv_options = flv_adapter::FlvMuxOptions::negotiated(
                        self.config.emit_mod_ex && peer.supports_nano_offsets(),
                        peer.accepts_audio(four_cc::MP3),
                        peer.accepts_audio(four_cc::AC3),
                        peer.accepts_audio(four_cc::EAC3),
                    )
                    .restrict_fourcc(
                        peer.accepts_audio(four_cc::AAC),
                        peer.accepts_video(four_cc::AVC),
                    );
                }
                self.events.push_back(RtmpClientEvent::Connected);

                if matches!(
                    self.mode,
                    RtmpClientMode::Publish {
                        send_fc_publish: true,
                        ..
                    }
                ) {
                    for name in ["releaseStream", "FCPublish"] {
                        self.call_stream(now, name, tap)?;
                    }
                }
                let create_tx = self.alloc_tx_id();
                self.pending_txs
                    .insert(create_tx, RtmpS2CCommandsType::CreateStream);
                self.write_c2s_command(
                    now,
                    0,
                    c2s_command_names::CREATE_STREAM,
                    create_tx as f64,
                    RtmpC2SCommands::CreateStream(CreateStreamCommandRequest::new(
                        create_tx as f64,
                    )),
                    tap,
                )?;
                self.phase = RtmpClientPhase::WaitingCreateStream {
                    create_tx_id: create_tx,
                };
            }
            RtmpS2CCommands::CreateStream(resp) => {
                let pending =
                    self.take_pending(resp.transaction_id, RtmpS2CCommandsType::CreateStream);
                if !resp.success {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: RtmpCommandStage::CreateStream,
                        code: RtmpStatusCode::CreateFailed,
                    });
                }
                if !pending {
                    return Ok(());
                }

                let stream_id = (resp.stream_id.round() as u32).max(1);

                match &self.mode {
                    RtmpClientMode::Play { buffer_length_ms } => {
                        let buf_ms = *buffer_length_ms;
                        let target_name = self.target.stream_target.clone();
                        self.write_c2s_command(
                            now,
                            stream_id,
                            c2s_command_names::PLAY,
                            0.0,
                            RtmpC2SCommands::Play(PlayCommand::new(target_name, -2, -1, false)),
                            tap,
                        )?;
                        self.chunk_writer
                            .write_set_buffer_length(stream_id, buf_ms)?;
                        self.phase = RtmpClientPhase::WaitingPlayStart { stream_id };
                    }
                    RtmpClientMode::Publish {
                        publishing_type, ..
                    } => {
                        let pub_type = publishing_type.clone();
                        let target_name = self.target.stream_target.clone();
                        self.write_c2s_command(
                            now,
                            stream_id,
                            c2s_command_names::PUBLISH,
                            0.0,
                            RtmpC2SCommands::Publish(PublishCommand::new(target_name, pub_type)),
                            tap,
                        )?;
                        self.phase = RtmpClientPhase::WaitingPublishStart { stream_id };
                    }
                }
            }
            RtmpS2CCommands::Call(resp) => {
                if !matches!(
                    resp.command_name.as_str(),
                    s2c_command_names::RESULT | s2c_command_names::ERROR
                ) {
                    return Ok(());
                }
                let pending = self.take_pending(resp.transaction_id, RtmpS2CCommandsType::Call);
                if resp.command_name == s2c_command_names::ERROR {
                    self.phase = RtmpClientPhase::Closed;
                    // Only a reply to one of our publish RPCs can report occupancy.
                    let code = if pending && matches!(self.mode, RtmpClientMode::Publish { .. }) {
                        resp.status_code()
                    } else {
                        None
                    };
                    return Err(status_error(
                        RtmpCommandStage::RpcCall,
                        code.unwrap_or(RtmpStatusCode::PublishRejected),
                    ));
                }
            }
            RtmpS2CCommands::OnStatus(status) => {
                self.handle_on_status(status)?;
            }
        }
        Ok(())
    }

    fn handle_on_status(&mut self, status: OnStatusCommand) -> RtmpClientResult<()> {
        let code = status.code();
        if code == Some(RtmpStatusCode::ConnectReconnectRequest) {
            let tc_url = status
                .info_object
                .get("tcUrl")
                .and_then(amf_formats::Value::try_as_str)
                .and_then(crate::url::ReconnectTarget::parse);
            self.events
                .push_back(RtmpClientEvent::ReconnectRequested { tc_url });
            return Ok(());
        }

        let error = status.level() == Some(RtmpStatusLevel::Error);
        let failed_playback = matches!(
            code,
            Some(
                RtmpStatusCode::PlayBusy
                    | RtmpStatusCode::PlayStreamNotFound
                    | RtmpStatusCode::PlayFailed
                    | RtmpStatusCode::PlayRejected
            )
        );
        let rejection_stage = match self.phase {
            RtmpClientPhase::WaitingPlayStart { .. } if error || failed_playback => {
                Some(RtmpCommandStage::Play)
            }
            RtmpClientPhase::Playing { .. } if error || failed_playback => {
                Some(RtmpCommandStage::Playing)
            }
            RtmpClientPhase::WaitingPublishStart { .. }
                if error
                    || (status.is_publish_status()
                        && code != Some(RtmpStatusCode::PublishStart)) =>
            {
                Some(RtmpCommandStage::Publish)
            }
            RtmpClientPhase::Publishing { .. } if error => Some(RtmpCommandStage::Publishing),
            _ => None,
        };
        if let Some(stage) = rejection_stage {
            self.phase = RtmpClientPhase::Closed;
            // Unknown codes and descriptions may echo the request URL.
            return Err(status_error(
                stage,
                code.unwrap_or(RtmpStatusCode::StreamFailed),
            ));
        }

        let Some(code) = code else {
            return Ok(());
        };
        match (self.phase, code) {
            (
                RtmpClientPhase::WaitingPlayStart { .. } | RtmpClientPhase::Playing { .. },
                RtmpStatusCode::PlayReset,
            ) => {
                // A reset starts a new play timeline on the same connection.
                self.flv_demux_state = Default::default();
            }
            (RtmpClientPhase::WaitingPlayStart { stream_id }, RtmpStatusCode::PlayStart) => {
                self.phase = RtmpClientPhase::Playing { stream_id };
                self.events
                    .push_back(RtmpClientEvent::PlayStarted { stream_id });
            }
            (RtmpClientPhase::WaitingPublishStart { stream_id }, RtmpStatusCode::PublishStart) => {
                self.phase = RtmpClientPhase::Publishing { stream_id };
                self.events
                    .push_back(RtmpClientEvent::PublishStarted { stream_id });
            }
            (
                RtmpClientPhase::Playing { .. },
                RtmpStatusCode::PlayStop
                | RtmpStatusCode::PlayComplete
                | RtmpStatusCode::PlayUnpublishNotify,
            ) => {
                self.events.push_back(RtmpClientEvent::StreamEnded {
                    reason: RtmpStreamEnd::Status(code),
                });
            }
            _ => {}
        }
        Ok(())
    }
}

fn status_error(stage: RtmpCommandStage, code: RtmpStatusCode) -> RtmpClientError {
    use RtmpCommandStage as Stage;
    use RtmpStatusCode as Code;

    match (stage, code) {
        (Stage::Play | Stage::Playing, Code::PlayBusy) => RtmpClientError::PlayBusy { stage },
        (Stage::Play | Stage::Playing, Code::PlayStreamNotFound) => {
            RtmpClientError::PlayNotFound { stage }
        }
        (
            Stage::Publish | Stage::Publishing | Stage::RpcCall,
            Code::PublishBusy | Code::PublishBadName,
        ) => RtmpClientError::PublishBusy { stage, code },
        _ => RtmpClientError::CommandRejected { stage, code },
    }
}
