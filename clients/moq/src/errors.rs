use std::{sync::Arc, time::Duration};

use moq_formats::primitives::{GroupId, ObjectId, SubgroupId, TrackAlias};
use moq_formats::transport::error_codes::{
    PublishDoneCode, RequestErrorCode, StreamResetErrorCode,
};
use moq_proto::{connection_driver::ConnectionClose, moqt_engine::OutboundSubgroupKey};
use thiserror::Error;
use yams_diagnostics::{Diagnostic, Reason, reason, with_context};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutStage {
    PublishSetup,
    FetchSetup,
    SubscribeSetup,
    PublishAcceptance,
    PublishDrain,
    StandaloneFetch,
    DatagramWrite,
}

impl TimeoutStage {
    fn label(self) -> &'static str {
        match self {
            Self::PublishSetup => "publish_setup",
            Self::FetchSetup => "fetch_setup",
            Self::SubscribeSetup => "subscribe_setup",
            Self::PublishAcceptance => "publish_acceptance",
            Self::PublishDrain => "publish_drain",
            Self::StandaloneFetch => "standalone_fetch",
            Self::DatagramWrite => "datagram_write",
        }
    }
}

#[derive(Debug, Clone, Error)]
pub enum PublishFailure {
    #[error("MoQ publication input has already ended")]
    InputClosed,
    #[error("MoQ outbound publish queue full")]
    QueueFull,
    #[error("MoQ publish request could not be queued")]
    RequestUnavailable,
    #[error("MoQ publish request failed")]
    Request(#[source] Arc<moq_proto::errors::MoqProtoError>),
    #[error("MoQ object could not be queued for transmission")]
    ObjectUnavailable,
    // Both the terminal event and subsequent push attempts observe the first
    // error. Share the actual source without copying the object payload.
    #[error("MoQ object encoding failed")]
    Encoding(#[source] Arc<moq_proto::errors::MoqProtoError>),
    #[error("MoQ publication subgroup {key:?} stopped ({code:?})")]
    StreamStopped {
        key: OutboundSubgroupKey,
        code: StreamResetErrorCode,
    },
}

impl PublishFailure {
    pub(crate) fn request(error: moq_proto::errors::MoqProtoError) -> Self {
        match error {
            moq_proto::errors::MoqProtoError::RequestUnavailable => Self::RequestUnavailable,
            error => Self::Request(error.into()),
        }
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum ObjectFailure {
    #[context]
    #[error("invalid MoQ track properties")]
    TrackProperties,
    #[error("MoQ TRACK_STATUS reported no largest object for the latest group")]
    NoLargestObject,
    #[error("incomplete MoQ object stream before {group}/{object}")]
    ObjectGap { group: u64, object: u64 },
    #[error("incomplete MoQ FETCH range ({kind:?}) through {group}/{object}")]
    IncompleteRange {
        kind: moq_formats::transport::data_streams::FetchRangeKind,
        group: u64,
        object: u64,
    },
    #[context]
    #[error("invalid MSF catalog object")]
    Catalog,
    #[context]
    #[error("invalid subscribed media object")]
    Subscription,
    #[context]
    #[error("invalid fetched media object")]
    Fetch,
    #[error("subscribed media arrived after a newer group was delivered")]
    LateGroup {
        alias: TrackAlias,
        group: GroupId,
        /// DATAGRAM objects have no subgroup, including subgroup zero.
        subgroup: Option<SubgroupId>,
        object: ObjectId,
        newer: GroupId,
    },
}

impl Diagnostic for ObjectFailure {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::TrackProperties(e)
            | Self::Catalog(e)
            | Self::Subscription(e)
            | Self::Fetch(e) => e.diagnostic(),
            Self::LateGroup {
                alias,
                group,
                subgroup,
                object,
                newer,
            } => {
                let reason = reason!(
                    "moq.late_group",
                    alias = alias.0,
                    group = group.0,
                    object = object.0,
                    newer_group = newer.0
                );
                Some(match subgroup {
                    Some(id) => reason.field("subgroup", id.0),
                    None => reason.field("datagram", true),
                })
            }
            Self::NoLargestObject => Some(reason!("moq.fetch_no_largest_object")),
            Self::ObjectGap { group, object } => {
                Some(reason!("moq.object_gap", group = *group, object = *object))
            }
            Self::IncompleteRange {
                kind,
                group,
                object,
            } => Some(reason!(
                "moq.fetch_incomplete",
                status = u64::from(*kind),
                group = *group,
                object = *object
            )),
        }
    }
}

#[with_context]
#[derive(Debug, Error)]
pub enum MoqClientError {
    #[error("MoQ object delivery failed")]
    Object(#[from] Arc<ObjectFailure>),

    #[error("expected a non-empty native MOQT USE_VALUE credential")]
    InvalidCredential,

    #[error("invalid MoQ URL: {0}")]
    InvalidUrl(&'static str),
    #[context]
    #[error("invalid MoQ target")]
    ParseTarget,
    #[context]
    #[error("MoQ DNS lookup failed")]
    DnsResolution,
    #[error("MoQ DNS lookup returned no addresses")]
    NoAddresses,
    #[context]
    #[error("MoQ socket operation failed")]
    Socket,
    #[error("sent {written} of {expected} MoQ datagram bytes")]
    ShortDatagram { written: usize, expected: usize },

    #[error("client utils error: {0}")]
    ClientUtils(#[from] client_utils::errors::ClientUtilsError),

    #[error("moq wire format error: {0}")]
    Format(#[from] moq_formats::errors::MoqFormatError),

    #[error("moq media adapter error: {0}")]
    Adapter(#[from] moq_adapter::errors::MoqAdapterError),

    #[error("moq protocol error: {0}")]
    Proto(#[source] Arc<moq_proto::errors::MoqProtoError>),

    #[error("too many pending MoQ fill controls")]
    ControlQueueFull,

    #[error("MOQT request rejected ({code:?})")]
    RequestRejected {
        code: RequestErrorCode,
        /// Minimum delay from REQUEST_ERROR. None advises against retrying.
        retry_after: Option<Duration>,
    },

    #[error("MoQ publisher ended the subscription ({status_code:?})")]
    PublishDone { status_code: PublishDoneCode },

    #[error("MoQ media stream reset before FIN ({0:?})")]
    MediaInterrupted(StreamResetErrorCode),

    #[error("MoQ operation timed out during {}", .0.label())]
    Timeout(TimeoutStage),

    #[error("MoQ publish failed: {0}")]
    PublishFailed(#[from] PublishFailure),

    #[error("MoQ connection closed ({0:?})")]
    ConnectionClosed(ConnectionClose),
}

impl From<client_utils::errors::NetworkError> for MoqClientError {
    #[track_caller]
    fn from(error: client_utils::errors::NetworkError) -> Self {
        Self::ClientUtils(error.into())
    }
}

impl From<moq_proto::errors::MoqProtoError> for MoqClientError {
    fn from(error: moq_proto::errors::MoqProtoError) -> Self {
        Self::Proto(Arc::new(error))
    }
}

impl Diagnostic for MoqClientError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Object(e) => e.diagnostic_or("moq.invalid_object"),
            Self::InvalidCredential => reason!("moq.invalid_credential"),
            Self::InvalidUrl(_) | Self::ParseTarget(_) => reason!("moq.invalid_url"),
            Self::DnsResolution(_) => reason!("moq.dns"),
            Self::NoAddresses => reason!("moq.no_addresses"),
            Self::Socket(_) => reason!("moq.socket"),
            Self::ShortDatagram { written, expected } => reason!(
                "moq.short_datagram",
                written = *written,
                expected = *expected
            ),
            Self::ClientUtils(error) => error.reason(),
            Self::Format(error) => return error.diagnostic(),
            Self::Adapter(error) => error.reason(),
            Self::Proto(error) => return error.diagnostic(),
            Self::ControlQueueFull => reason!("moq.control_queue_full"),
            Self::RequestRejected { code, retry_after } => match retry_after {
                Some(delay) => reason!(
                    "moq.request_rejected",
                    status = code.to_code(),
                    retry_after_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX)
                ),
                None => reason!("moq.request_rejected", status = code.to_code()),
            },
            Self::PublishDone { status_code } => {
                reason!("moq.publish_done", status = status_code.to_code())
            }
            Self::MediaInterrupted(code) => {
                reason!("moq.media_interrupted", status = code.to_code())
            }
            Self::Timeout(stage) => reason!("client.timeout", stage = stage.label()),
            Self::PublishFailed(error) => match error {
                PublishFailure::Encoding(error) | PublishFailure::Request(error) => {
                    return error.diagnostic();
                }
                PublishFailure::StreamStopped { code, .. } => {
                    reason!("moq.publish_stopped", status = code.to_code())
                }
                PublishFailure::QueueFull => reason!("moq.publish_queue_full"),
                PublishFailure::InputClosed => reason!("moq.publish_input_closed"),
                PublishFailure::RequestUnavailable => reason!("moq.publish_request_unavailable"),
                PublishFailure::ObjectUnavailable => reason!("moq.publish_object_unavailable"),
            },
            Self::ConnectionClosed(close) => close.reason(),
        })
    }
}

pub type MoqClientResult<T> = Result<T, MoqClientError>;
