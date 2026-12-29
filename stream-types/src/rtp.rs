//! Payload-free decisions about selected RTP tracks and receive windows.
//! All identities and positions come from the selecting session.

use serde::{Deserialize, Serialize};

/// One negotiation in a session. Unassociated reports carry None, not a
/// guessed ID based on the packet order, SSRC, payload type or timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RtpNegotiationId(pub u64);

/// Source of the selected mapping within the original media section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "index", rename_all = "snake_case")]
pub enum RtpMapSource {
    /// Zero-based index among all media-level attributes, including extensions.
    Attribute(usize),
    /// The applicable RTP profile supplied the mapping. No attribute exists.
    Static,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtpPayload {
    pub payload_type: u8,
    /// Zero-based index in the original m= format list before selection.
    pub format_index: usize,
    pub rtpmap: RtpMapSource,
    /// Selected fmtp among all media-level attributes, if used.
    pub fmtp_index: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtpRtx {
    pub payload: RtpPayload,
    pub apt: u8,
    pub rtx_time_ms: Option<u32>,
}

/// The selected track and optional retransmission binding. The codec
/// projection is chosen by the consumer without re-running negotiation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtpTrackConfig<C> {
    pub negotiation: RtpNegotiationId,
    pub track_key: u64,
    /// Zero-based position in the unfiltered list of media sections.
    pub media_index: usize,
    pub primary: RtpPayload,
    pub codec: C,
    pub clock_rate: u32,
    pub channels: Option<u8>,
    pub initial_config: bool,
    pub rtx: Option<RtpRtx>,
}

impl<C> RtpTrackConfig<C> {
    pub fn map_codec<U>(self, f: impl FnOnce(C) -> U) -> RtpTrackConfig<U> {
        RtpTrackConfig {
            negotiation: self.negotiation,
            track_key: self.track_key,
            media_index: self.media_index,
            primary: self.primary,
            codec: f(self.codec),
            clock_rate: self.clock_rate,
            channels: self.channels,
            initial_config: self.initial_config,
            rtx: self.rtx,
        }
    }
}

/// The archive discloses only the class of an admitted codec.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Audio,
    Video,
}

/// A decision at the shared receive window, before payload processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtpAdmission {
    Accepted,
    Resynchronized,
    AlreadyBuffered,
    BehindWindow,
    RetiredSource,
    UnexpectedPayloadType,
    /// The auxiliary packet was not bound to the active source.
    AuxiliaryRejected,
    IngestFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RtxSkip {
    PaddingProbe,
    Malformed,
}
