//! Evidence fixed at capture admission, before transport data is transformed.
//! No raw input, free text, request identifiers or error details are retained.
use serde::Serialize;

/// Stop at a limit rather than recycling IDs still selected in a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CaptureLimits {
    pub max_bytes: usize,
    pub max_records: usize,
}

impl Default for CaptureLimits {
    fn default() -> Self {
        Self {
            max_bytes: 64 * 1024 * 1024,
            max_records: 200_000,
        }
    }
}

/// Charged bytes and records include metadata, fragments and setup costs.
/// Neither counter is a measurement of transport throughput.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CaptureUsage {
    pub bytes: usize,
    pub records: usize,
    #[serde(flatten)]
    pub limits: CaptureLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureInput {
    Transport,
    Signaling,
    Handshake,
    Qos,
    Manifest,
    Frame,
    HttpBody,
    ChunkSize,
    ChunkData,
    ChunkDelimiter,
    Trailers,
    IncompleteChunk,
    MediaWindow,
    Box,
    TsPacket,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureLimit {
    Bytes,
    Records,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CaptureRejection {
    pub input: CaptureInput,
    pub exceeded: CaptureLimit,
    /// Cost of the first uncommitted admission, excluded from usage.
    pub bytes: usize,
    /// None if the attempted expansion exceeds the platform's counter.
    pub records: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureEnd {
    Completed,
    StopRequested,
    ForcedStop,
    Limit,
    Failed,
}

/// A rejection closes admission immediately. The worker can still be
/// cleaning up, so the eventual end and its observation are separate facts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CaptureBoundary {
    pub usage: CaptureUsage,
    /// Also the zero-based index of the first rejected input, if present.
    /// One accepted input can consume several budget records.
    pub accepted_inputs: usize,
    pub first_rejected: Option<CaptureRejection>,
    pub end: Option<CaptureEnd>,
}
