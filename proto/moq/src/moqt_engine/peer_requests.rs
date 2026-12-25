use quinn_proto::StreamId;
use tokio_util::bytes::{Bytes, BytesMut};

use moq_adapter::egress::{MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::{
    primitives::{FullTrackName, Location, RequestId, SubgroupId, SubscriberPriority, TrackAlias},
    transport::{
        data_streams::{FetchHeader, FetchObjectRecord, ObjectStatus},
        error_codes::{RequestErrorCode, SessionErrorCode},
        messages::{
            ControlStreamMessage, RequestErrorMessage, RequestOkMessage, RequestStreamMessage,
            SubscribeOkMessage,
        },
        params::{GroupOrder, MessageParameter, SubscriptionFilter},
    },
};
use wire_codec::{ByteWriter, WireEncode};

use super::{
    MoqtSessionEngine, MoqtSessionEvent, MoqtTransportAction, OutboundUniContext,
    decode_request_messages,
};
use crate::underlay_engine::MoqEndpointRole;

impl MoqtSessionEngine {
    /// Accept a peer `PUBLISH_NAMESPACE` request with `REQUEST_OK`.
    pub fn accept_publish_namespace(&mut self, request_id: RequestId) {
        let Some(&stream_id) = self.peer_req_id_to_stream.get(&request_id) else {
            return;
        };
        let msg = RequestStreamMessage::RequestOk(RequestOkMessage {
            request_id,
            parameters: Vec::new(),
        });
        if let Ok(bytes) = msg.encode_to_bytes() {
            self.record_tx_trace(stream_id, "REQUEST_OK", &bytes);
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: false,
            });
        }
    }

    /// Accept a peer `PUBLISH` request and register its inbound `TrackAlias`.
    pub fn accept_publish(
        &mut self,
        request_id: RequestId,
        track: FullTrackName,
        alias: TrackAlias,
    ) {
        let Some(&stream_id) = self.peer_req_id_to_stream.get(&request_id) else {
            return;
        };
        if self.inbound_alias_to_track.contains_key(&alias) {
            self.fail_session(
                SessionErrorCode::DuplicateTrackAlias,
                format!("duplicate inbound track_alias {}", alias.0),
            );
            return;
        }
        self.inbound_alias_to_track.insert(
            alias,
            super::InboundTrack {
                track,
                request_id: Some(request_id),
            },
        );
        self.replay_pending_uni_streams_for_alias(alias);
        let msg =
            RequestStreamMessage::PublishOk(moq_formats::transport::messages::PublishOkMessage {
                request_id,
                forward: true,
                subscriber_priority: SubscriberPriority(32),
                group_order: GroupOrder::Ascending,
                filter: SubscriptionFilter::LatestObject,
                parameters: Vec::new(),
            });
        if let Ok(bytes) = msg.encode_to_bytes() {
            self.record_tx_trace(stream_id, "PUBLISH_OK", &bytes);
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: false,
            });
        }
    }

    /// Each matching subscription needs its own object sequence, including
    /// when it starts with a replay of a group that is still open.
    pub fn accept_subscribe(
        &mut self,
        request_id: RequestId,
        track: &FullTrackName,
        kind: MoqStandardTrackKind,
    ) -> Option<TrackAlias> {
        let &stream_id = self.peer_req_id_to_stream.get(&request_id)?;
        let aliases = self
            .egress_track_aliases
            .get(track)
            .map_or(&[][..], Vec::as_slice);
        let reusable = aliases.iter().position(|&(owner, alias)| {
            owner.is_client_initiated() == request_id.is_client_initiated()
                && !self.peer_req_id_to_stream.contains_key(&owner)
                && !self
                    .outbound_subgroups
                    .keys()
                    .any(|key| key.track_alias == alias)
                && !self
                    .stopped_subgroups
                    .iter()
                    .any(|key| key.track_alias == alias)
        });
        let alias = if let Some(index) = reusable {
            aliases[index].1
        } else {
            // Reserve at least one usable group per video subscription. Opening
            // more would immediately evict a sibling's current live subgroup.
            let limit = match kind {
                MoqStandardTrackKind::Video => self.cfg.max_pending_video_groups.get(),
                _ => super::MAX_PENDING_STREAMS,
            };
            if aliases.len() >= limit {
                self.reject_request(
                    request_id,
                    RequestErrorCode::NotSupported,
                    "subscription capacity reached",
                );
                return None;
            }
            TrackAlias(self.next_egress_alias)
        };
        let ok = RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            request_id,
            track_alias: alias,
            parameters: vec![MessageParameter::PublisherPriority(
                kind.default_publisher_priority(),
            )],
        });
        let Ok(bytes) = ok.encode_to_bytes() else {
            self.reject_request(
                request_id,
                RequestErrorCode::InternalError,
                "invalid SUBSCRIBE response",
            );
            return None;
        };
        let aliases = self.egress_track_aliases.entry(track.clone()).or_default();
        if let Some(index) = reusable {
            aliases[index].0 = request_id;
        } else {
            aliases.push((request_id, alias));
            self.next_egress_alias += 1;
        }
        self.record_tx_trace(stream_id, "SUBSCRIBE_OK", &bytes);
        // Queue the binding ahead of cached media, which can exceed the
        // receiver's pre-alias buffer in this turn.
        self.pending_actions
            .push(MoqtTransportAction::SetStreamPriority {
                stream_id,
                priority: super::SUBSCRIBE_REPLY_PRIORITY,
            });
        self.pending_actions.push(MoqtTransportAction::WriteStream {
            stream_id,
            bytes,
            fin: false,
        });
        Some(alias)
    }

    /// Reject any peer-initiated bidirectional request with `REQUEST_ERROR` and close the request stream.
    pub fn reject_request(
        &mut self,
        request_id: RequestId,
        error_code: RequestErrorCode,
        reason: impl Into<String>,
    ) {
        if self.closed {
            return;
        }
        let Some(stream_id) = self.peer_req_id_to_stream.remove(&request_id) else {
            return;
        };
        let err = RequestStreamMessage::RequestError(RequestErrorMessage {
            request_id,
            error_code,
            retry_interval_ms: None,
            reason_phrase: reason.into(),
        });
        if let Ok(bytes) = err.encode_to_bytes() {
            self.record_tx_trace(stream_id, "REQUEST_ERROR", &bytes);
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes,
                fin: true,
            });
        }
    }

    /// Serve a peer `FETCH` request with a slice of cached objects over a dedicated `FETCH_HEADER` stream.
    ///
    /// Returns `true` when `FETCH_OK` and the outbound `FETCH_HEADER` data stream were accepted and
    /// queued for transmission.
    pub fn fulfill_fetch(
        &mut self,
        request_id: RequestId,
        group_order: GroupOrder,
        end_location: Location,
        objects: &[PackagedMoqObject],
    ) -> bool {
        if !self.peer_request_active(request_id) {
            return false;
        }
        let group_order = match group_order {
            GroupOrder::Default => GroupOrder::Ascending,
            explicit => explicit,
        };
        let mut data_buf = BytesMut::with_capacity(256);
        {
            let mut writer = ByteWriter::new(&mut data_buf);
            if (FetchHeader { request_id }).encode(&mut writer).is_err() {
                self.reject_request(
                    request_id,
                    RequestErrorCode::InternalError,
                    "invalid FETCH header",
                );
                return false;
            }
            // Reverse whole groups only. Object IDs within a group stay ascending.
            let mut groups = objects.chunk_by(|a, b| a.group_id == b.group_id);
            let ordered = std::iter::from_fn(|| match group_order {
                GroupOrder::Descending => groups.next_back(),
                _ => groups.next(),
            });
            for obj in ordered.flatten() {
                let rec = FetchObjectRecord {
                    group_id: obj.group_id,
                    subgroup_id: SubgroupId(0),
                    object_id: obj.object_id,
                    publisher_priority: obj.publisher_priority,
                    properties: obj.properties.clone(),
                    status: ObjectStatus::Normal,
                    payload: obj.payload.clone(),
                };
                let reject = if writer.len().saturating_add(rec.payload.len())
                    > super::MAX_QUEUED_STREAM_BYTES
                {
                    Some("FETCH exceeds send budget")
                } else if rec.encode(&mut writer).is_err() {
                    Some("invalid FETCH object")
                } else if writer.len() > super::MAX_QUEUED_STREAM_BYTES {
                    Some("FETCH exceeds send budget")
                } else {
                    None
                };
                if let Some(reason) = reject {
                    self.reject_request(request_id, RequestErrorCode::InternalError, reason);
                    return false;
                }
            }
        }

        let ok = RequestStreamMessage::FetchOk(moq_formats::transport::messages::FetchOkMessage {
            request_id,
            group_order,
            end_of_track: false,
            end_location,
            parameters: Vec::new(),
        });
        // Keep the request stream available for REQUEST_ERROR until both encodings succeed.
        let Ok(bytes) = ok.encode_to_bytes() else {
            self.reject_request(
                request_id,
                RequestErrorCode::InternalError,
                "invalid FETCH response",
            );
            return false;
        };
        let Some(req_stream) = self.peer_req_id_to_stream.remove(&request_id) else {
            return false;
        };
        self.record_tx_trace(req_stream, "FETCH_OK", &bytes);
        self.pending_actions.push(MoqtTransportAction::WriteStream {
            stream_id: req_stream,
            bytes,
            fin: true,
        });

        self.pending_actions
            .push(MoqtTransportAction::OpenUniDataStream {
                context: OutboundUniContext::Fetch {
                    request_id,
                    priority: 500_000,
                },
                initial_bytes: data_buf.freeze(),
                fin: true,
            });
        true
    }

    pub(super) fn process_peer_initiated_req_stream(
        &mut self,
        stream_id: StreamId,
        data: &[u8],
        fin: bool,
    ) {
        let entry = self
            .peer_req_streams
            .entry(stream_id)
            .or_insert_with(|| (None, BytesMut::new()));
        let messages = decode_request_messages(
            &mut entry.1,
            data,
            fin,
            stream_id,
            self.record_wire_traces.then_some(&mut self.wire_traces),
        );
        let messages = match messages {
            Ok(messages) => messages,
            Err(error) => return self.fail_decode(error, "moq.request"),
        };

        for msg in messages {
            let req_id = msg.request_id();
            let bound_id = self.peer_req_streams.get(&stream_id).and_then(|e| e.0);

            if bound_id.is_none() {
                if !msg.is_request_initiator() {
                    self.fail_session(
                        SessionErrorCode::ProtocolViolation,
                        "non-initiator message at start of peer request stream",
                    );
                    return;
                }
                let valid_parity = match self.role {
                    MoqEndpointRole::Server => req_id.is_client_initiated(),
                    MoqEndpointRole::Client => req_id.is_server_initiated(),
                };
                if !valid_parity {
                    self.fail_session(
                        SessionErrorCode::InvalidRequestId,
                        format!("peer sent invalid-parity RequestId {}", req_id.0),
                    );
                    return;
                }
                if req_id.0 >= self.max_peer_request_id {
                    self.fail_session(
                        SessionErrorCode::TooManyRequests,
                        format!(
                            "RequestId {} >= max_peer_request_id {}",
                            req_id.0, self.max_peer_request_id
                        ),
                    );
                    return;
                }
                if !self.seen_peer_request_ids.insert(req_id) {
                    self.fail_session(
                        SessionErrorCode::InvalidRequestId,
                        format!("duplicate peer RequestId {}", req_id.0),
                    );
                    return;
                }

                self.requests_rx += 1;
                if let Some(slot) = self.peer_req_streams.get_mut(&stream_id) {
                    slot.0 = Some(req_id);
                }
                self.peer_req_id_to_stream.insert(req_id, stream_id);

                // Replenish MAX_REQUEST_ID credit proactively
                if self.requests_rx.is_multiple_of(32) {
                    self.max_peer_request_id = self.max_peer_request_id.saturating_add(64);
                    if let Ok(bytes) =
                        ControlStreamMessage::MaxRequestId(RequestId(self.max_peer_request_id))
                            .encode_to_bytes()
                        && let Some(ctrl) = self.control_stream
                    {
                        self.record_tx_trace(ctrl, "MAX_REQUEST_ID", &bytes);
                        self.pending_actions.push(MoqtTransportAction::WriteStream {
                            stream_id: ctrl,
                            bytes,
                            fin: false,
                        });
                    }
                }

                match msg {
                    RequestStreamMessage::PublishNamespace(request) => {
                        self.pending_events
                            .push(MoqtSessionEvent::PublishNamespaceRequested {
                                stream_id,
                                request,
                            });
                    }
                    RequestStreamMessage::Publish(request) => {
                        self.pending_events
                            .push(MoqtSessionEvent::PublishRequested { stream_id, request });
                    }
                    RequestStreamMessage::Subscribe(request) => {
                        if request
                            .parameters
                            .iter()
                            .any(|p| matches!(p, MessageParameter::NewGroupRequest(_)))
                        {
                            self.pending_events.push(
                                MoqtSessionEvent::SubscriberRequestedNewGroup {
                                    request_id: req_id,
                                },
                            );
                        }
                        self.pending_events
                            .push(MoqtSessionEvent::SubscribeRequested { stream_id, request });
                    }
                    RequestStreamMessage::Fetch(request) => {
                        self.pending_events
                            .push(MoqtSessionEvent::FetchRequested { stream_id, request });
                    }
                    RequestStreamMessage::SubscribeNamespace(_)
                    | RequestStreamMessage::TrackStatus(_) => {
                        self.accept_publish_namespace(req_id);
                    }
                    _ => {}
                }
            } else {
                if bound_id != Some(req_id) {
                    self.fail_session(
                        SessionErrorCode::InvalidRequestId,
                        "mismatched RequestId on follow-up message",
                    );
                    return;
                }
                // A rejection or FETCH_OK already closed our half of the stream.
                if self.peer_req_id_to_stream.contains_key(&req_id)
                    && let RequestStreamMessage::RequestUpdate(upd) = msg
                {
                    if upd
                        .parameters
                        .iter()
                        .any(|p| matches!(p, MessageParameter::NewGroupRequest(_)))
                    {
                        self.pending_events
                            .push(MoqtSessionEvent::SubscriberRequestedNewGroup {
                                request_id: req_id,
                            });
                    }
                    self.accept_publish_namespace(req_id);
                }
            }
        }

        if fin {
            self.cancel_peer_stream(stream_id);
        }
    }

    pub(super) fn cancel_peer_stream(&mut self, stream_id: StreamId) {
        if let Some((Some(req_id), _)) = self.peer_req_streams.remove(&stream_id)
            && self.peer_req_id_to_stream.remove(&req_id).is_some()
        {
            if let Some((&alias, binding)) = self
                .inbound_alias_to_track
                .iter_mut()
                .find(|(_, binding)| binding.request_id == Some(req_id))
            {
                binding.request_id = None;
                self.evict_subgroups(Some(alias));
            }
            self.pending_actions.push(MoqtTransportAction::WriteStream {
                stream_id,
                bytes: Bytes::new(),
                fin: true,
            });
            self.pending_events
                .push(MoqtSessionEvent::RequestCancelled { request_id: req_id });
        }
    }
}
