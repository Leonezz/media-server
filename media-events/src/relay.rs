//! Public relay identity and state. Configuration, targets, and credentials stay with the worker.
use serde::Deserialize;
use stream_types::{PublicationId, StreamIdentifier};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Pull,
    Push,
}

impl Direction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pull => "pull",
            Self::Push => "push",
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Rtmp,
    Rtsp,
    HttpFlv,
    HttpFmp4,
    Hls,
    Dash,
    Cmaf,
    Whep,
    Whip,
    #[serde(rename = "moq-quic")]
    MoqQuic,
    #[serde(rename = "moq-wt")]
    MoqWt,
    Srt,
    Rist,
}

impl Protocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Rtmp => "rtmp",
            Self::Rtsp => "rtsp",
            Self::HttpFlv => "httpflv",
            Self::HttpFmp4 => "httpfmp4",
            Self::Hls => "hls",
            Self::Dash => "dash",
            Self::Cmaf => "cmaf",
            Self::Whep => "whep",
            Self::Whip => "whip",
            Self::MoqQuic => "moq-quic",
            Self::MoqWt => "moq-wt",
            Self::Srt => "srt",
            Self::Rist => "rist",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JobPhase {
    #[default]
    Pending,
    Dormant,
    Waiting,
    Connecting,
    Delivering,
    Releasing,
    Backoff,
    Failed,
    Stopped,
}

impl JobPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Dormant => "dormant",
            Self::Waiting => "waiting",
            Self::Connecting => "connecting",
            Self::Delivering => "delivering",
            Self::Releasing => "releasing",
            Self::Backoff => "backoff",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }
}

/// One client attempt, also attached to its local publication or subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Session {
    pub id: Uuid,
    /// Stable across retries of a supervised job, including claims that are
    /// cancelled before connecting. Standalone transfers have no job.
    pub job_revision: Option<Uuid>,
    pub protocol: Protocol,
}

/// The ID is public. A restart or recreation allocates a new revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    /// The registry position at which this incarnation was installed.
    /// Configured jobs are present in the initial directory at zero.
    pub admitted_at: crate::StateRevision,
    pub id: String,
    pub revision: Uuid,
    pub local: StreamIdentifier,
    pub direction: Direction,
    pub protocol: Protocol,
}

/// A binding change is observable even if the phase stays Connecting.
/// The publication ID is scoped to the job's local stream. Only stable
/// diagnostic codes may cross this boundary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct State {
    pub phase: JobPhase,
    pub session_id: Option<Uuid>,
    pub publication: Option<PublicationId>,
    pub last_error: Option<&'static str>,
}
