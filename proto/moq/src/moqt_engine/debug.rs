//! Session state includes unparsed credentials, application metadata and
//! private media. Expose only transport identities, counts and typed codes.
use std::fmt;

use super::{MoqtControlTrace, MoqtSessionEngine, MoqtSessionEvent, MoqtTransportAction};

impl fmt::Debug for MoqtControlTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MoqtControlTrace")
            .field("is_tx", &self.is_tx)
            .field("stream_id", &self.stream_id)
            .field("msg_kind", &self.msg_kind)
            .field("len", &self.raw_bytes.len())
            .finish()
    }
}

impl fmt::Debug for MoqtSessionEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MoqtSessionEngine")
            .field("role", &self.role)
            .field("version", &self.version)
            .field("requests_rx", &self.requests_rx)
            .field("requests_tx", &self.requests_tx)
            .field("subscriptions", &self.subscriptions.len())
            .field("outbound_fetches", &self.outbound_fetches.len())
            .field("inbound_fetches", &self.inbound_fetches.len())
            .field("inbound_uni", &self.inbound_uni.len())
            .field("outbound_subgroups", &self.outbound_subgroups.len())
            .field("closed", &self.closed)
            .finish_non_exhaustive()
    }
}

impl fmt::Debug for MoqtTransportAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OpenBiRequestStream {
                request_id,
                initial_bytes,
            } => f
                .debug_struct("OpenBiRequestStream")
                .field("request_id", request_id)
                .field("len", &initial_bytes.len())
                .finish(),
            Self::OpenUniDataStream {
                context,
                initial_bytes,
                fin,
            } => f
                .debug_struct("OpenUniDataStream")
                .field("context", context)
                .field("len", &initial_bytes.len())
                .field("fin", fin)
                .finish(),
            Self::WriteStream {
                stream_id,
                bytes,
                fin,
            } => f
                .debug_struct("WriteStream")
                .field("stream_id", stream_id)
                .field("len", &bytes.len())
                .field("fin", fin)
                .finish(),
            Self::SetStreamPriority {
                stream_id,
                priority,
            } => f
                .debug_struct("SetStreamPriority")
                .field("stream_id", stream_id)
                .field("priority", priority)
                .finish(),
            Self::SetPendingSubgroupPriority {
                track_alias,
                subscriber,
            } => f
                .debug_struct("SetPendingSubgroupPriority")
                .field("track_alias", track_alias)
                .field("subscriber", subscriber)
                .finish(),
            Self::ResetStream { stream_id, code } => f
                .debug_struct("ResetStream")
                .field("stream_id", stream_id)
                .field("code", code)
                .finish(),
            Self::StopSending { stream_id, code } => f
                .debug_struct("StopSending")
                .field("stream_id", stream_id)
                .field("code", code)
                .finish(),
            Self::CancelPendingSubgroup { key } => {
                f.debug_tuple("CancelPendingSubgroup").field(key).finish()
            }
            Self::CancelFetch { request_id } => {
                f.debug_tuple("CancelFetch").field(request_id).finish()
            }
            Self::FailFetch { request_id } => f.debug_tuple("FailFetch").field(request_id).finish(),
            Self::SendDatagram {
                track_alias,
                location,
                bytes,
                ..
            } => f
                .debug_struct("SendDatagram")
                .field("track_alias", track_alias)
                .field("location", location)
                .field("len", &bytes.len())
                .finish(),
            Self::CloseSession { code, reason } => f
                .debug_struct("CloseSession")
                .field("code", code)
                .field("reason_bytes", &reason.len())
                .finish(),
        }
    }
}

impl fmt::Debug for MoqtSessionEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (kind, id) = match self {
            Self::Discovery(event) => return event.fmt(f),
            Self::SetupCompleted { version } => {
                return f.debug_tuple("SetupCompleted").field(version).finish();
            }
            Self::PublishNamespaceRequested { request, .. } => {
                ("PublishNamespaceRequested", request.request_id)
            }
            Self::PublishRequested { request, .. } => ("PublishRequested", request.request_id),
            Self::SubscribeRequested { request, .. } => ("SubscribeRequested", request.request_id),
            Self::FetchRequested { request, .. } => ("FetchRequested", request.request_id),
            Self::TrackStatusRequested { request, .. } => {
                ("TrackStatusRequested", request.request_id)
            }
            Self::TrackStatusReceived { request_id, .. } => ("TrackStatusReceived", *request_id),
            Self::ServerSubscribeAccepted { request_id, .. } => {
                ("ServerSubscribeAccepted", *request_id)
            }
            Self::FetchAccepted { request_id, .. } => ("FetchAccepted", *request_id),
            Self::PublishNamespaceAccepted { request_id, .. } => {
                ("PublishNamespaceAccepted", *request_id)
            }
            Self::PublishAccepted { request_id, .. } => ("PublishAccepted", *request_id),
            Self::PublishDone {
                request_id,
                status_code,
                stream_count,
            } => {
                return f
                    .debug_struct("PublishDone")
                    .field("request_id", request_id)
                    .field("status_code", status_code)
                    .field("stream_count", stream_count)
                    .finish();
            }
            Self::PublishStateNotified { request_id, .. } => ("PublishStateNotified", *request_id),
            Self::SubscriptionUpdated { request_id, update } => {
                return f
                    .debug_struct("SubscriptionUpdated")
                    .field("request_id", request_id)
                    .field("update_id", &update.request_id)
                    .finish();
            }
            Self::RequestUpdated {
                request_id,
                update_id,
                ..
            } => {
                return f
                    .debug_struct("RequestUpdated")
                    .field("request_id", request_id)
                    .field("update_id", update_id)
                    .finish();
            }
            Self::RequestGoaway { request_id, .. } => ("RequestGoaway", *request_id),
            Self::RequestRejected {
                request_id,
                error_code,
                retry_after,
                reason_bytes,
            } => {
                return f
                    .debug_struct("RequestRejected")
                    .field("request_id", request_id)
                    .field("error_code", error_code)
                    .field("retry_after", retry_after)
                    .field("reason_bytes", reason_bytes)
                    .finish();
            }
            Self::Object { request_id, event } => {
                return f
                    .debug_tuple("Object")
                    .field(request_id)
                    .field(event)
                    .finish();
            }
            Self::InboundDataReset { code, .. } => {
                return f.debug_tuple("InboundDataReset").field(code).finish();
            }
            Self::InboundObject {
                request_id,
                track_alias,
                group_id,
                object_id,
                payload,
                ..
            } => {
                return f
                    .debug_struct("InboundObject")
                    .field("request_id", request_id)
                    .field("track_alias", track_alias)
                    .field("group_id", group_id)
                    .field("object_id", object_id)
                    .field("len", &payload.len())
                    .finish();
            }
            Self::InboundFetchObject {
                request_id, record, ..
            } => {
                return f
                    .debug_struct("InboundFetchObject")
                    .field("request_id", request_id)
                    .field("record", record)
                    .finish();
            }
            Self::FillAborted { request_id, .. } => ("FillAborted", *request_id),
            Self::FetchStreamFinished { request_id } => ("FetchStreamFinished", *request_id),
            Self::RequestCancelled { request_id } => ("RequestCancelled", *request_id),
            Self::GoawayReceived { timeout, .. } => {
                return f
                    .debug_struct("GoawayReceived")
                    .field("timeout", timeout)
                    .finish();
            }
        };
        f.debug_struct(kind)
            .field("request_id", &id)
            .finish_non_exhaustive()
    }
}
