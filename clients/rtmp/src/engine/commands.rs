//! NetConnection transactions and NetStream lifecycle.
use std::{collections::HashMap, time::Instant};

use amf_formats::AmfComplexObject;
use client_utils::tap::WireTap;
use rtmp_formats::commands::{
    CallCommandRequest, CapsExInfo, ConnectCommandRequest, ConnectCommandRequestObject,
    CreateStreamCommandRequest, DeleteStreamCommand, FourCCInfo, OnStatusCommand, PlayCommand,
    PublishCommand, RtmpC2SCommands, RtmpS2CCommands, RtmpS2CCommandsType,
    consts::{
        audio_codecs, c2s_command_names, four_cc, play_status, publish_status, s2c_command_names,
        video_codecs,
    },
};
use tokio_util::either::Either;

use super::{RtmpClientEngine, RtmpClientEvent, RtmpClientMode, RtmpClientPhase};
use crate::errors::{RtmpClientError, RtmpClientResult};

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
        let (caps_ex_info, four_cc_list, video_four_cc_info, audio_four_cc_info) =
            if self.config.enable_enhanced_rtmp {
                let caps = CapsExInfo {
                    support_reconnect: true,
                    support_mod_ex: true,
                    support_multi_track: true,
                    support_timestamp_nano: true,
                };
                let capability = FourCCInfo {
                    can_decode: is_play,
                    can_encode: !is_play,
                    can_forward: true,
                };
                let v_list = [
                    four_cc::HEVC,
                    four_cc::AV1,
                    four_cc::VP9,
                    four_cc::VP8,
                    four_cc::AVC,
                ];
                let a_list = [four_cc::OPUS, four_cc::AAC, four_cc::MP3, four_cc::AC3];
                let mut four_ccs = Vec::with_capacity(v_list.len() + a_list.len());
                let mut v_map = HashMap::with_capacity(v_list.len());
                let mut a_map = HashMap::with_capacity(a_list.len());
                for cc in v_list {
                    four_ccs.push(cc.to_owned());
                    v_map.insert(cc.to_owned(), capability);
                }
                for cc in a_list {
                    four_ccs.push(cc.to_owned());
                    a_map.insert(cc.to_owned(), capability);
                }
                (Some(caps), Some(four_ccs), Some(v_map), Some(a_map))
            } else {
                (None, None, None, None)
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
            caps_ex_info,
            four_cc_list,
            video_four_cc_info,
            audio_four_cc_info,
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

    pub(super) fn handle_s2c_command<T: WireTap>(
        &mut self,
        now: Instant,
        cmd: RtmpS2CCommands,
        tap: &mut T,
    ) -> RtmpClientResult<()> {
        match cmd {
            RtmpS2CCommands::Connect(resp) => {
                self.pending_txs.remove(&1);
                if !resp.success {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: "connect",
                        code: "NetConnection.Connect.Rejected",
                    });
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
                let tx_u64 = resp.transaction_id.round() as u64;
                self.pending_txs.remove(&tx_u64);
                if !resp.success {
                    self.phase = RtmpClientPhase::Closed;
                    return Err(RtmpClientError::CommandRejected {
                        stage: "createStream",
                        code: "NetStream.Create.Failed",
                    });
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
                let tx_u64 = resp.transaction_id.round() as u64;
                let pending = self.pending_txs.remove(&tx_u64);
                if resp.command_name == s2c_command_names::ERROR {
                    self.phase = RtmpClientPhase::Closed;
                    if pending == Some(RtmpS2CCommandsType::Call)
                        && matches!(self.mode, RtmpClientMode::Publish { .. })
                        && let Some(code) = resp
                            .response
                            .as_ref()
                            .and_then(|fields| fields.get("code"))
                            .and_then(|value| value.try_as_str())
                        && let Some(error) = temporary_publish_error("rpc_call", code)
                    {
                        return Err(error);
                    }
                    return Err(RtmpClientError::CommandRejected {
                        stage: "rpc_call",
                        code: publish_status::REJECTED,
                    });
                }
            }
            RtmpS2CCommands::OnStatus(status) => {
                self.handle_on_status(status)?;
            }
        }
        Ok(())
    }

    fn handle_on_status(&mut self, status: OnStatusCommand) -> RtmpClientResult<()> {
        let level = status
            .info_object
            .extract_string_field("level")
            .unwrap_or_default();
        let code = status
            .info_object
            .extract_string_field("code")
            .unwrap_or_default();
        if code == "NetConnection.Connect.ReconnectRequest" {
            let tc_url = status
                .info_object
                .extract_string_field("tcUrl")
                .and_then(|raw| crate::url::ReconnectTarget::parse(&raw));
            self.events
                .push_back(RtmpClientEvent::ReconnectRequested { tc_url });
            return Ok(());
        }

        let failed_playback = matches!(
            code.as_str(),
            play_status::BUSY
                | play_status::NOT_FOUND
                | "NetStream.Play.Failed"
                | "NetStream.Play.Rejected"
        );
        let rejection_stage = match self.phase {
            RtmpClientPhase::WaitingPlayStart { .. } if level == "error" || failed_playback => {
                Some("play")
            }
            RtmpClientPhase::Playing { .. } if level == "error" || failed_playback => {
                Some("playing")
            }
            RtmpClientPhase::WaitingPublishStart { .. }
                if level == "error"
                    || (code.starts_with("NetStream.Publish.")
                        && code != "NetStream.Publish.Start") =>
            {
                Some("publish")
            }
            RtmpClientPhase::Publishing { .. } if level == "error" => Some("publishing"),
            _ => None,
        };
        if let Some(stage) = rejection_stage {
            let publishing = matches!(
                self.phase,
                RtmpClientPhase::WaitingPublishStart { .. } | RtmpClientPhase::Publishing { .. }
            );
            self.phase = RtmpClientPhase::Closed;
            if publishing && let Some(error) = temporary_publish_error(stage, &code) {
                return Err(error);
            }
            if !publishing {
                match code.as_str() {
                    play_status::BUSY => return Err(RtmpClientError::PlayBusy { stage }),
                    play_status::NOT_FOUND => return Err(RtmpClientError::PlayNotFound { stage }),
                    _ => {}
                }
            }
            return Err(RtmpClientError::CommandRejected {
                stage,
                code: public_status_code(&code),
            });
        }
        match self.phase {
            RtmpClientPhase::WaitingPlayStart { stream_id } if code == "NetStream.Play.Start" => {
                self.phase = RtmpClientPhase::Playing { stream_id };
                self.events
                    .push_back(RtmpClientEvent::PlayStarted { stream_id });
            }
            RtmpClientPhase::WaitingPublishStart { stream_id }
                if code == "NetStream.Publish.Start" =>
            {
                self.phase = RtmpClientPhase::Publishing { stream_id };
                self.events
                    .push_back(RtmpClientEvent::PublishStarted { stream_id });
            }
            RtmpClientPhase::Playing { .. }
                if matches!(
                    code.as_str(),
                    "NetStream.Play.Stop"
                        | "NetStream.Play.Complete"
                        | "NetStream.Play.UnpublishNotify"
                ) =>
            {
                self.events
                    .push_back(RtmpClientEvent::StreamEnded { reason: code });
            }
            _ => {}
        }
        Ok(())
    }
}

// A remote description or arbitrary status code may echo the request URL.
fn public_status_code(code: &str) -> &'static str {
    match code {
        "NetStream.Play.Stop" => "NetStream.Play.Stop",
        "NetStream.Play.Complete" => "NetStream.Play.Complete",
        "NetStream.Play.UnpublishNotify" => "NetStream.Play.UnpublishNotify",
        "NetStream.Play.Failed" => "NetStream.Play.Failed",
        "NetStream.Play.Rejected" => "NetStream.Play.Rejected",
        "NetStream.Publish.BadName" => "NetStream.Publish.BadName",
        "NetStream.Publish.Rejected" => "NetStream.Publish.Rejected",
        "NetStream.Publish.Failed" => "NetStream.Publish.Failed",
        _ => "NetStream.Failed",
    }
}

// Only whitelisted protocol status fields, never a free-form peer description.
fn temporary_publish_error(stage: &'static str, code: &str) -> Option<RtmpClientError> {
    let code = match code {
        publish_status::NAME_IN_USE => publish_status::NAME_IN_USE,
        publish_status::BUSY => publish_status::BUSY,
        _ => return None,
    };
    Some(RtmpClientError::PublishBusy { stage, code })
}
