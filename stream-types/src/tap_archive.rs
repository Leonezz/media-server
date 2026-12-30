//! Versioned, redacted JSONL events. Session IDs are local to one immutable
//! archive. Even when timestamps match, different sessions have independent
//! frame, unit and submission counters. Unversioned rows cannot establish this
//! scope. Importers must bound each line before deserializing and must not echo
//! untrusted input or the underlying decoder's error message.

use std::{fmt, num::NonZeroU64};

use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, SeqAccess, Visitor},
};

use crate::delivery::LiveQueueDecision;
pub use crate::{
    delivery::DeliveryStep,
    rtp::{
        MediaKind, RtpAdmission, RtpMapSource, RtpNegotiationId, RtpPayload, RtpRtx,
        RtpTrackConfig, RtxSkip,
    },
};

pub const TAP_VERSION: u16 = 1;
pub const MAX_UNIT_IDS: usize = 4096;
/// Allows a full row with 4096 decimal u64 identifiers and envelope fields.
pub const MAX_LINE_BYTES: usize = 96 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TapRecord {
    #[serde(deserialize_with = "read_version")]
    pub tap_version: u16,
    /// Archive-wide enqueue order, starting at one. This is not a causal link.
    pub event_seq: NonZeroU64,
    pub session_id: NonZeroU64,
    pub session_role: SessionRole,
    pub unix_ms: u64,
    pub elapsed_ms: u64,
    #[serde(flatten, deserialize_with = "read_summary")]
    pub summary: TapSummary,
}

/// The operation to which this tap was bound, independent of packet direction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    Pull,
    Push,
}

/// Availability of the unit IDs supplied by the producer. Recorded does not
/// guarantee receipt, successful decoding or exhaustive parameter provenance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnitStatus {
    Recorded,
    Unknown,
    Partial,
    BudgetExceeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Tx,
    Rx,
}

// Existing nested MoQ records use lowercase direction labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoqDirection {
    Tx,
    Rx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoqDelivery {
    Subgroup,
    Datagram,
    Fetch,
    Fill,
}

/// Only the closed set of v1 archive labels may cross the disclosure boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MoqMessage {
    Setup,
    Goaway,
    Subscribe,
    SubscribeOk,
    PublishNamespace,
    SubscribeNamespace,
    SubscribeTracks,
    Namespace,
    NamespaceDone,
    PublishSkipped,
    Publish,
    PublishDone,
    PublishStateNotify,
    Fetch,
    TrackStatus,
    RequestUpdate,
    RequestOk,
    RequestError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoqControl {
    pub direction: MoqDirection,
    pub stream_id: u64,
    pub message: Option<MoqMessage>,
    pub wire_bytes: usize,
    pub request_id: Option<u64>,
    pub fill: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoqCatalog {
    pub direction: MoqDirection,
    pub snapshot_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MoqObject {
    pub direction: MoqDirection,
    pub unit_id: u64,
    pub delivery: MoqDelivery,
    pub subscription_id: Option<u64>,
    pub request_id: u64,
    pub track_alias: Option<u64>,
    pub group_id: u64,
    pub subgroup_id: Option<u64>,
    pub object_id: u64,
    pub status: u8,
    pub property_bytes: usize,
    pub payload_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RtpSource {
    pub unit: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub negotiation: Option<RtpNegotiationId>,
    pub track_key: u64,
    pub media_ssrc: Option<u32>,
    pub generation: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event")]
pub enum TapSummary {
    TcpConnected {
        duration_ms: u64,
    },
    TlsEstablished {
        certificates: usize,
    },
    StunTransaction {
        direction: Direction,
        bytes: usize,
        is_retransmit: bool,
    },
    TurnLifecycle,
    RtmpHandshake {
        direction: Direction,
        bytes: usize,
    },
    IcePairCheck {
        direction: Direction,
        nominated: bool,
    },
    DtlsEstablished {
        peer_cert_len: Option<usize>,
    },
    QuicEstablished,
    SrtEstablished {
        socket_id: u32,
        peer_socket_id: u32,
        latency_ms: u16,
        encrypted: bool,
    },
    SipControl {
        direction: Direction,
        status_code: Option<u16>,
        bytes: usize,
    },
    HttpRawHead {
        direction: Direction,
        status_code: Option<u16>,
        bytes: usize,
    },
    Sdp {
        #[serde(skip_serializing_if = "Option::is_none")]
        negotiation: Option<RtpNegotiationId>,
        direction: Direction,
        bytes: usize,
    },
    RtspControl {
        direction: Direction,
        bytes: usize,
    },
    RtmpAmfCommand {
        direction: Direction,
        csid: u32,
        msid: u32,
        bytes: usize,
    },
    MoqtControl {
        moq: MoqControl,
    },
    MsfCatalog {
        moq: MoqCatalog,
    },
    MoqObject {
        moq: MoqObject,
    },
    TransportUnit {
        id: u64,
        direction: Direction,
        bytes: usize,
        #[serde(flatten)]
        packet: PacketSummary,
    },
    RtpTrackConfigured(RtpTrackConfig<MediaKind>),
    SequenceGap {
        #[serde(flatten)]
        source: RtpSource,
        expected_seq: u16,
        actual_seq: u16,
    },
    Feedback {
        direction: Direction,
    },
    RtpAdmission {
        #[serde(flatten)]
        source: RtpSource,
        seq: u16,
        decision: RtpAdmission,
    },
    RtxRecovered {
        #[serde(flatten)]
        source: RtpSource,
        rtx_ssrc: u32,
        rtx_seq: u16,
        recovered_seq: u16,
        repaired_gap: bool,
    },
    RtxSkipped {
        #[serde(flatten)]
        source: RtpSource,
        rtx_ssrc: u32,
        rtx_seq: u16,
        reason: RtxSkip,
    },
    LiveQueue(LiveQueueDecision),
    FrameDelivery {
        frame_seq: u64,
        submission: Option<u64>,
        step: DeliveryStep,
    },
    FrameLineage {
        frame_seq: u64,
        /// Original TapUnitId count, including any suffix omitted by the archive.
        units: usize,
        /// Ordered contributions in this session. Repeated IDs and zero are valid.
        #[serde(deserialize_with = "read_unit_ids")]
        unit_ids: Box<[u64]>,
        unit_status: UnitStatus,
        missing_fragments: u16,
        is_keyframe: bool,
    },
    HlsPlaylist {
        bytes: usize,
    },
    DashMpd {
        bytes: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum PacketSummary {
    FlvTag {
        tag_type: u8,
        timestamp_ms: u32,
        stream_id: u32,
    },
    MpegTsPacket {
        pid: u16,
        continuity_counter: u8,
        discontinuity: bool,
    },
    RtmpChunk {
        csid: u32,
        msid: u32,
        msg_type_id: u8,
    },
    Rtp {
        ssrc: u32,
        payload_type: u8,
        seq: u16,
        timestamp: u32,
        marker: bool,
        is_rtx: bool,
    },
    Rtcp,
    TurnData {
        channel_number: Option<u16>,
    },
    IsobmffBox,
    SrtPacket {
        is_control: bool,
        seq_or_type: u32,
        timestamp_us: u32,
        dst_socket_id: u32,
    },
    RistGre {
        protocol_type: u16,
    },
    Sctp,
    WebSocketFrame {
        opcode: u8,
        fin: bool,
    },
}

fn read_version<'de, D: Deserializer<'de>>(decoder: D) -> Result<u16, D::Error> {
    match u16::deserialize(decoder)? {
        TAP_VERSION => Ok(TAP_VERSION),
        _ => Err(D::Error::custom("unsupported tap archive version")),
    }
}

fn read_summary<'de, D: Deserializer<'de>>(decoder: D) -> Result<TapSummary, D::Error> {
    let summary = TapSummary::deserialize(decoder)?;
    let valid = match &summary {
        TapSummary::RtpTrackConfigured(config) => config.is_consistent(),
        TapSummary::FrameLineage {
            units,
            unit_ids,
            unit_status,
            missing_fragments,
            ..
        } => match unit_status {
            UnitStatus::Unknown => *units == 0 && unit_ids.is_empty(),
            UnitStatus::Partial => !unit_ids.is_empty() && unit_ids.len() == *units,
            UnitStatus::Recorded => {
                !unit_ids.is_empty() && unit_ids.len() == *units && *missing_fragments == 0
            }
            UnitStatus::BudgetExceeded => *units > MAX_UNIT_IDS && unit_ids.len() == MAX_UNIT_IDS,
        },
        TapSummary::FrameDelivery {
            submission, step, ..
        } => match step {
            DeliveryStep::Offered | DeliveryStep::OfferRejected | DeliveryStep::SubmitFailed => {
                submission.is_none()
            }
            DeliveryStep::Submitted
            | DeliveryStep::Flushed
            | DeliveryStep::FlushFailed
            | DeliveryStep::FlushTimedOut
            | DeliveryStep::FlushCancelled => submission.is_some_and(|n| n != 0),
        },
        _ => true,
    };
    if !valid {
        return Err(D::Error::custom(
            "inconsistent tap event identity or coverage",
        ));
    }
    Ok(summary)
}

fn read_unit_ids<'de, D: Deserializer<'de>>(decoder: D) -> Result<Box<[u64]>, D::Error> {
    struct UnitIds;
    impl<'de> Visitor<'de> for UnitIds {
        type Value = Box<[u64]>;

        fn expecting(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt.write_str("a bounded list of session-local transport unit IDs")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut items: A) -> Result<Self::Value, A::Error> {
            let mut ids = Vec::with_capacity(items.size_hint().unwrap_or(0).min(MAX_UNIT_IDS));
            while let Some(id) = items.next_element()? {
                if ids.len() == MAX_UNIT_IDS {
                    return Err(A::Error::custom("tap unit ID budget exceeded"));
                }
                ids.push(id);
            }
            Ok(ids.into_boxed_slice())
        }
    }
    decoder.deserialize_seq(UnitIds)
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn envelope(event: Value) -> Value {
        let mut row = json!({
            "tap_version": 1, "session_id": 1, "session_role": "pull", "event_seq": 1,
            "unix_ms": 123, "elapsed_ms": 0
        });
        row.as_object_mut()
            .unwrap()
            .extend(event.as_object().unwrap().clone());
        row
    }

    #[test]
    fn archive_round_trip_preserves_wire_names_and_exact_unsigned_ids() {
        for event in [
            json!({"event":"Sdp", "direction":"Tx", "bytes":34}),
            json!({"event":"Sdp", "direction":"Rx", "negotiation":u64::MAX, "bytes":63}),
            json!({"event":"RtpTrackConfigured", "negotiation":u64::MAX, "track_key":0,
                    "media_index":2, "codec":"audio", "clock_rate":8000, "channels":1,
                    "initial_config":false, "rtx":null, "primary":{"payload_type":0,
                    "format_index":4, "rtpmap":{"kind":"static"}, "fmtp_index":null}}),
            json!({"event":"SequenceGap", "unit":0, "negotiation":0, "track_key":4,
                    "media_ssrc":15, "generation":0, "expected_seq":65535, "actual_seq":1}),
            json!({"event":"TransportUnit", "kind":"Rtp", "direction":"Rx", "id":0, "bytes":12,
                    "ssrc":15, "payload_type":96, "seq":23, "timestamp":51, "marker":true, "is_rtx":false}),
            json!({"event":"RtpAdmission", "unit":0, "track_key":4, "media_ssrc":15, "generation":0,
                    "seq":23, "decision":"accepted"}),
            json!({"event":"FrameLineage", "frame_seq":0, "unit_ids":[0, u64::MAX, 0],
                    "unit_status":"recorded", "units":3, "missing_fragments":0, "is_keyframe":true}),
            json!({"event":"LiveQueue", "trigger":{"kind":"offer", "frame_seq":u64::MAX},
                    "effect":{"kind":"frame", "frame":0, "action":{"kind":"trimmed", "cause":"age_limit"}}}),
            json!({"event":"FrameDelivery", "frame_seq":0, "submission":1, "step":"flush_cancelled"}),
            json!({"event":"MoqtControl", "moq":{"direction":"tx", "stream_id":u64::MAX,
                    "request_id":null, "message":"REQUEST_UPDATE", "wire_bytes":10, "fill":false}}),
            json!({"event":"QuicEstablished"}),
        ] {
            let expected = envelope(event);
            let record: TapRecord = serde_json::from_value(expected.clone()).unwrap();
            assert_eq!(serde_json::to_value(&record).unwrap(), expected);
            assert_eq!(
                serde_json::from_slice::<TapRecord>(&serde_json::to_vec(&expected).unwrap())
                    .unwrap(),
                record
            );
        }
    }

    #[test]
    fn selected_track_preserves_positions_and_checks_the_retransmission_binding() {
        let original = envelope(json!({
            "event":"RtpTrackConfigured", "negotiation":0, "track_key":u64::MAX,
            "media_index":3, "codec":"video", "clock_rate":90000, "channels":null,
            "initial_config":true,
            "primary":{"payload_type":96, "format_index":1,
                "rtpmap":{"kind":"attribute","index":6}, "fmtp_index":5},
            "rtx":{"payload":{"payload_type":97, "format_index":0,
                "rtpmap":{"kind":"attribute","index":0}, "fmtp_index":4},
                "apt":96, "rtx_time_ms":0}
        }));
        let decoded: TapRecord = serde_json::from_value(original.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), original);
        for (pointer, value) in [
            ("/codec", json!("PRIVATE_CODEC")),
            ("/clock_rate", json!(0)),
            ("/channels", json!(1)),
            ("/primary/payload_type", json!(128)),
            ("/primary/rtpmap/index", json!(-1)),
            ("/primary/rtpmap/kind", json!("PRIVATE_ATTRIBUTE")),
            ("/primary/fmtp_index", json!(6)),
            ("/rtx/payload/format_index", json!(1)),
            ("/rtx/payload/payload_type", json!(128)),
            ("/rtx/payload/payload_type", json!(96)),
            ("/rtx/payload/rtpmap/index", json!(6)),
            ("/rtx/payload/rtpmap/index", json!(5)),
            ("/rtx/payload/fmtp_index", json!(6)),
            ("/rtx/payload/fmtp_index", json!(5)),
            ("/rtx/payload/fmtp_index", json!(0)),
            ("/rtx/apt", json!(98)),
        ] {
            let mut invalid = original.clone();
            *invalid.pointer_mut(pointer).unwrap() = value;
            assert!(
                serde_json::from_value::<TapRecord>(invalid).is_err(),
                "{pointer}"
            );
        }

        // The m= format list has its own index space. An implicit primary
        // has no attribute index, and its optional fmtp may still be explicit.
        let mut implicit = original;
        implicit["codec"] = json!("audio");
        implicit["clock_rate"] = json!(8000);
        implicit["rtx"] = json!(null);
        implicit["primary"]["payload_type"] = json!(0);
        implicit["primary"]["rtpmap"] = json!({"kind":"static"});
        implicit["primary"]["fmtp_index"] = json!(1);
        assert!(serde_json::from_value::<TapRecord>(implicit).is_ok());
    }

    #[test]
    fn archive_rejects_invalid_scope_budget_counts_and_submission_ids() {
        let original = envelope(json!({
            "event":"FrameLineage", "frame_seq":0, "unit_ids":[0], "units":1,
            "unit_status":"recorded", "missing_fragments":0, "is_keyframe":true
        }));
        let bytes = serde_json::to_vec(&original).unwrap();
        for end in 0..bytes.len() {
            assert!(
                serde_json::from_slice::<TapRecord>(&bytes[..end]).is_err(),
                "accepted prefix {end}"
            );
        }
        for (key, value) in [
            ("tap_version", json!(2)),
            ("session_id", json!(0)),
            ("session_role", json!("PRIVATE_ROLE")),
            ("event_seq", json!(0)),
            ("units", json!(2)),
            ("unit_ids", json!(vec![0; MAX_UNIT_IDS + 1])),
            ("unit_status", json!("unknown")),
            ("unit_status", json!("budget_exceeded")),
            ("missing_fragments", json!(1)),
        ] {
            let mut bad = original.clone();
            bad[key] = value;
            assert!(serde_json::from_value::<TapRecord>(bad).is_err(), "{key}");
        }
        for key in [
            "tap_version",
            "session_id",
            "session_role",
            "event_seq",
            "unit_ids",
            "unit_status",
        ] {
            let mut bad = original.clone();
            bad.as_object_mut().unwrap().remove(key);
            assert!(serde_json::from_value::<TapRecord>(bad).is_err(), "{key}");
        }
        for (step, submission) in [
            ("offered", Some(1)),
            ("submitted", None),
            ("flushed", Some(0)),
        ] {
            let invalid = envelope(json!({
                "event":"FrameDelivery", "frame_seq":0, "submission":submission, "step":step
            }));
            assert!(serde_json::from_value::<TapRecord>(invalid).is_err());
        }
        let unsafe_label = envelope(json!({"event":"MoqtControl", "moq":{
            "direction":"tx", "stream_id":0, "request_id":null,
            "message":"PRIVATE_SENTINEL", "wire_bytes":10, "fill":false
        }}));
        assert!(serde_json::from_value::<TapRecord>(unsafe_label).is_err());
    }
}
