//! NetConnection setup, RPC calls and stream target resolution.
use std::{collections::HashMap, time::Instant};

use either::Either;
use rtmp_formats::{
    chunk::ChunkMessageCommonHeader,
    commands::{
        CallCommandRequest, CapsExInfo, ConnectCommandRequest, CreateStreamCommandRequest,
        EnhancedRtmpCapabilities, FourCCInfo, RtmpC2SCommands, RtmpStatusCode, RtmpStatusLevel,
        consts::{RESPONSE_STREAM_ID, four_cc},
    },
    protocol_control::SetPeerBandWidthLimitType,
};
use server_utils::{
    auth::{AuthCredential, PlayIntent, PublishIntent},
    params::{ParamError, decode_segment, parse_rtmp},
};
use stream_types::{PlaybackOptions, StreamIdentifier};

use crate::{
    consts::{DEFAULT_WINDOW_ACK_SIZE, FMS_CAPABILITIES, FMSVER},
    errors::RtmpServerResult,
};

use super::{
    RtmpConnectInfo, RtmpEngineEvent, RtmpEnginePhase, RtmpPublishReply, RtmpSessionEngine,
};

impl RtmpSessionEngine {
    pub(super) fn handle_c2s_command(
        &mut self,
        command: RtmpC2SCommands,
        header: &ChunkMessageCommonHeader,
    ) -> RtmpServerResult<()> {
        match command {
            RtmpC2SCommands::Connect(request) => self.handle_connect(request)?,
            RtmpC2SCommands::CreateStream(request) => self.handle_create_stream(request)?,
            RtmpC2SCommands::Call(request) => self.handle_call(request)?,
            RtmpC2SCommands::Publish(request) => {
                self.request_publish(&request.publishing_name, RtmpPublishReply::PublishCommand)?
            }
            RtmpC2SCommands::Play(request) => self.handle_play(request, header)?,
            RtmpC2SCommands::Play2(request) => self.handle_play2(request, header)?,
            RtmpC2SCommands::DeleteStream(request) => self.handle_delete_stream(request)?,
            RtmpC2SCommands::ReceiveAudio(request) => self.handle_receive_audio(request),
            RtmpC2SCommands::ReceiveVideo(request) => self.handle_receive_video(request),
            RtmpC2SCommands::Pause(request) => self.handle_pause(request)?,
            RtmpC2SCommands::Seek(request) => self.handle_seek(request)?,
        }
        Ok(())
    }

    fn handle_connect(&mut self, request: ConnectCommandRequest) -> RtmpServerResult<()> {
        self.chunk_writer
            .write_window_ack_size_message(DEFAULT_WINDOW_ACK_SIZE)?;
        self.chunk_writer.write_set_peer_bandwidth(
            DEFAULT_WINDOW_ACK_SIZE,
            SetPeerBandWidthLimitType::Dynamic,
        )?;

        if !self.connect_info.app.is_empty() {
            return Err(ParamError::Target.into());
        }
        let command = request.command_object;
        // tcUrl describes the connection and never supplies credentials.
        let (raw_app, query) = split_target(&command.app);
        let app = decode_segment(raw_app)?;
        stream_types::validate_segment(&app).map_err(|_| ParamError::Target)?;
        let (_, credential) = parse_rtmp(query, false)?;

        let peer = command.enhanced;
        self.flv_options = flv_adapter::FlvMuxOptions::negotiated(
            peer.supports_nano_offsets(),
            peer.accepts_audio(four_cc::MP3),
            peer.accepts_audio(four_cc::AC3),
            peer.accepts_audio(four_cc::EAC3),
        )
        .restrict_fourcc(
            peer.accepts_audio(four_cc::AAC),
            peer.accepts_video(four_cc::AVC),
        );
        // Advertise our ingest support to enhanced publishers. Never
        // reflect the peer's untrusted codec names or unsupported flags.
        let enhanced = if peer.advertised() {
            EnhancedRtmpCapabilities::for_codecs(
                CapsExInfo {
                    support_mod_ex: true,
                    support_timestamp_nano: true,
                    ..Default::default()
                },
                FourCCInfo {
                    can_forward: true,
                    ..Default::default()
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
        self.connect_info = RtmpConnectInfo {
            app,
            object_encoding: command.object_encoding,
            four_cc_list: peer
                .four_cc_list
                .unwrap_or_default()
                .into_iter()
                .filter(|cc| four_cc::is_known(cc))
                .collect(),
        };
        self.phase = RtmpEnginePhase::Connected;

        self.chunk_writer.write_connect_response(
            true,
            request.transaction_id.into(),
            FMSVER,
            FMS_CAPABILITIES,
            enhanced,
            RtmpStatusLevel::Status,
            RtmpStatusCode::ConnectSuccess,
            "Connection Succeeded.",
            self.connect_info.object_encoding,
        )?;

        self.events.push_back(RtmpEngineEvent::Connected(
            self.connect_info.clone(),
            credential.unwrap_or_default(),
        ));
        Ok(())
    }

    fn handle_create_stream(
        &mut self,
        request: CreateStreamCommandRequest,
    ) -> RtmpServerResult<()> {
        self.chunk_writer.write_create_stream_response(
            true,
            request.transaction_id,
            None,
            RESPONSE_STREAM_ID.into(),
        )?;
        Ok(())
    }

    fn handle_call(&mut self, request: CallCommandRequest) -> RtmpServerResult<()> {
        match request.procedure_name.as_str() {
            "releaseStream" | "FCPublish" => {
                let Some(raw_stream) = Self::extract_call_stream_name(&request) else {
                    self.ignored_command("rtmp.missing_publish_name");
                    return Ok(());
                };

                self.request_publish(
                    &raw_stream,
                    RtmpPublishReply::Call {
                        transaction_id: request.transaction_id,
                    },
                )?;
            }
            "FCUnpublish" => {
                let raw_stream = Self::extract_call_stream_name(&request);
                self.chunk_writer
                    .write_call_response(true, request.transaction_id, None, None)?;
                // A delayed cancellation may name a previous authorization of the same stream.
                let matches_active = raw_stream.is_some_and(|raw| {
                    self.publish_target(&raw).is_ok_and(|(intent, credential)| {
                        use std::hash::BuildHasher;
                        self.publish_scope.as_ref()
                            == Some(&(intent, self.scope_hash.hash_one(&credential)))
                    })
                });
                if self.is_publishing() && matches_active {
                    self.publish_scope = None;
                    self.phase = RtmpEnginePhase::Connected;
                    self.events.push_back(RtmpEngineEvent::UnpublishRequested);
                }
            }
            _ => {
                self.ignored_command("rtmp.unknown_call");
            }
        }
        Ok(())
    }

    fn extract_call_stream_name(request: &CallCommandRequest) -> Option<String> {
        match &request.optional_arguments {
            Some(Either::Left(amf_any)) => amf_any.try_as_str().map(str::to_owned),
            _ => None,
        }
    }

    fn parse_target(
        &self,
        raw: &str,
        play: bool,
    ) -> RtmpServerResult<(StreamIdentifier, PlaybackOptions, AuthCredential)> {
        let (name, query) = split_target(raw);
        let stream = StreamIdentifier::new(self.connect_info.app.clone(), decode_segment(name)?)
            .map_err(|_| ParamError::Target)?;
        let (options, token) = parse_rtmp(query, play)?;
        let credential = token.unwrap_or_default();
        Ok((stream, options, credential))
    }

    pub(super) fn publish_target(
        &self,
        raw: &str,
    ) -> RtmpServerResult<(PublishIntent, AuthCredential)> {
        let (stream, _, credential) = self.parse_target(raw, false)?;
        Ok((PublishIntent { stream }, credential))
    }

    pub(super) fn play_target(&self, raw: &str) -> RtmpServerResult<(PlayIntent, AuthCredential)> {
        let (stream, options, credential) = self.parse_target(raw, true)?;
        Ok((PlayIntent { stream, options }, credential))
    }

    pub fn write_reconnect_request(
        &mut self,
        now: Instant,
        new_tc_url: &str,
        description: Option<&str>,
    ) -> RtmpServerResult<()> {
        let mut tc_url_arg = HashMap::new();
        tc_url_arg.insert(
            "tcUrl".to_string(),
            amf_formats::string(new_tc_url, self.connect_info.object_encoding),
        );
        self.chunk_writer.write_on_status_response(
            RtmpStatusLevel::Status,
            RtmpStatusCode::ConnectReconnectRequest,
            description.unwrap_or("The streaming server is undergoing updates."),
            self.connect_info.object_encoding,
            Some(tc_url_arg),
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }
}

fn split_target(raw: &str) -> (&str, Option<&str>) {
    raw.split_once('?')
        .map_or((raw, None), |(name, query)| (name, Some(query)))
}
