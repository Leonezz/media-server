//! NetConnection setup, RPC calls and stream target resolution.
use std::{collections::HashMap, time::Instant};

use rtmp_formats::{
    chunk::ChunkMessageCommonHeader,
    commands::{
        CallCommandRequest, ConnectCommandRequest, CreateStreamCommandRequest, RtmpC2SCommands,
        consts::RESPONSE_STREAM_ID,
    },
    protocol_control::SetPeerBandWidthLimitType,
};
use tokio_util::either::Either;
use url::Url;

use crate::{
    consts::{DEFAULT_WINDOW_ACK_SIZE, FMS_CAPABILITIES, FMSVER, response_code, response_level},
    errors::{RtmpServerError, RtmpServerResult},
};

use super::{RtmpEngineEvent, RtmpEnginePhase, RtmpPublishReply, RtmpSessionEngine};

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
            RtmpC2SCommands::Publish(request) => self.request_publish(
                &request.publishing_name,
                RtmpPublishReply::PublishCommand {
                    publishing_type: request.publishing_type,
                },
            )?,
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

        self.connection_context.clear();
        if let Ok(tc_url) = Url::parse(&request.command_object.tc_url) {
            for (k, v) in tc_url.query_pairs() {
                self.connection_context
                    .insert(k.into_owned(), v.into_owned());
            }
        }

        let raw_app = request.command_object.app.trim_matches('/');
        if let Ok(app_url) = Url::parse(&format!("rtmp://fake_host/{raw_app}")) {
            let app_path = app_url.path().trim_matches('/').to_owned();
            self.stream_properties.app = if app_path.is_empty() {
                request.command_object.app.clone()
            } else {
                app_path
            };
            for (k, v) in app_url.query_pairs() {
                self.connection_context
                    .insert(k.into_owned(), v.into_owned());
            }
        } else {
            self.stream_properties.app = request.command_object.app.clone();
        }

        self.stream_properties
            .stream_context
            .clone_from(&self.connection_context);
        self.connect_info = request.command_object;
        self.phase = RtmpEnginePhase::Connected;

        self.chunk_writer.write_connect_response(
            true,
            request.transaction_id.into(),
            FMSVER,
            FMS_CAPABILITIES,
            response_code::NET_CONNECTION_CONNECT_SUCCESS,
            response_level::STATUS,
            "Connection Succeeded.",
            self.connect_info.object_encoding,
        )?;

        self.events
            .push_back(RtmpEngineEvent::Connected(self.connect_info.clone()));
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
                    tracing::warn!(
                        "ignoring {} call without stream name: {:?}",
                        request.procedure_name,
                        request
                    );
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
                    Self::parse_stream_target(&raw).is_ok_and(|(name, query)| {
                        self.matches_stream_target(&name, &self.target_context(query))
                    })
                });
                if self.is_publishing() && matches_active {
                    self.phase = RtmpEnginePhase::Connected;
                    self.events.push_back(RtmpEngineEvent::UnpublishRequested {
                        app: self.stream_properties.app.clone(),
                        stream_name: self.stream_properties.stream_name.clone(),
                    });
                }
            }
            _ => {
                tracing::debug!("ignoring rtmp rpc call: {:?}", request);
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

    fn target_context(&self, query_params: Vec<(String, String)>) -> HashMap<String, String> {
        let mut context = self.connection_context.clone();
        context.extend(query_params);
        context
    }

    fn matches_stream_target(&self, name: &str, context: &HashMap<String, String>) -> bool {
        self.stream_properties.stream_name == name
            && &self.stream_properties.stream_context == context
    }

    /// Return whether the target or its effective authorization context changed.
    pub(super) fn apply_stream_target(
        &mut self,
        name: &str,
        query_params: Vec<(String, String)>,
    ) -> bool {
        let context = self.target_context(query_params);
        if self.matches_stream_target(name, &context) {
            return false;
        }
        self.stream_properties.stream_name = name.to_owned();
        self.stream_properties.stream_context = context;
        true
    }

    pub(super) fn parse_stream_target(
        raw_target: &str,
    ) -> RtmpServerResult<(String, Vec<(String, String)>)> {
        let trimmed = raw_target.trim().trim_start_matches('/');
        if trimmed.is_empty() {
            return Err(RtmpServerError::InvalidStreamParam(
                "stream name must not be empty".to_owned(),
            ));
        }

        let url = Url::parse(&format!("rtmp://fake_host/{trimmed}")).map_err(|err| {
            RtmpServerError::InvalidStreamParam(format!(
                "invalid stream target '{}': {}",
                raw_target, err
            ))
        })?;

        let stream_name = url
            .path_segments()
            .and_then(|mut segs| segs.next())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RtmpServerError::InvalidStreamParam(format!(
                    "missing stream name in target '{}'",
                    raw_target
                ))
            })?
            .to_owned();

        let query_params = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();

        Ok((stream_name, query_params))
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
            response_level::STATUS,
            response_code::NET_CONNECTION_CONNECT_RECONNECT_REQUEST,
            description.unwrap_or("The streaming server is undergoing updates."),
            self.connect_info.object_encoding,
            Some(tc_url_arg),
        )?;
        self.flush_writer_to_out_buf(now);
        Ok(())
    }
}
