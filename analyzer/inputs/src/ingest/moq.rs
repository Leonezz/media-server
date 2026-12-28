//! Project the opt-in MOQT wire tap into safe control records and exact
//! object properties. Media packets have their own source byte domain.
use moq_formats::{
    msf::MsfCatalogDocument,
    transport::messages::{ControlStreamMessage, RequestStreamMessage},
};
use tokio_util::bytes::Bytes;
use wire_codec::{BitCoding, SyntaxTree, WireDecode, WireInspect};

use crate::{
    InspectTarget, PacketId, SignalingEvent, SignalingEvidence, SignalingId, TransportEvent,
    TransportId, WireDirection, WireLayout, WirePart, WireRecord, ingest::IngestDraft,
};

/// Only the masked projection reaches the capture queue.
pub struct MoqSignaling {
    protocol: &'static str,
    target: InspectTarget,
    summary: String,
    evidence: SignalingEvidence,
}

impl MoqSignaling {
    pub fn capture(stream_id: u64, raw: Bytes) -> Self {
        // RFC 9000 §2.1. GOAWAY is valid on both kinds of stream, so a
        // display label cannot select the grammar.
        const UNIDIRECTIONAL: u64 = 0x02;
        let (target, inspected) = if stream_id & UNIDIRECTIONAL != 0 {
            (crate::targets::MOQT_CONTROL, Self::control(raw))
        } else {
            (crate::targets::MOQT_REQUEST, Self::request(raw))
        };
        let (summary, redacted) = match inspected {
            Some((name, bytes)) => (
                format!("MOQT {name} (stream {stream_id}, redacted)"),
                Some(bytes),
            ),
            None => (format!("MOQT (stream {stream_id}, withheld)"), None),
        };
        Self {
            protocol: "MOQT",
            target,
            summary,
            evidence: redacted.map_or(
                SignalingEvidence::Withheld,
                SignalingEvidence::RedactedFrame,
            ),
        }
    }

    /// The adapter supplies an allowlisted, decompressed snapshot after
    /// applying updates. Neither the namespace nor a raw update belongs here.
    pub fn catalog(snapshot: Bytes) -> Self {
        let text = std::str::from_utf8(&snapshot).ok().filter(|_| {
            matches!(
                MsfCatalogDocument::from_json_slice(&snapshot),
                Ok(MsfCatalogDocument::Snapshot(_))
            )
        });
        Self {
            protocol: "MSF",
            target: crate::targets::MSF_CATALOG,
            summary: if text.is_some() {
                format!("MSF Catalog ({} B, redacted snapshot)", snapshot.len())
            } else {
                "MSF Catalog (withheld)".to_owned()
            },
            evidence: text.map_or(SignalingEvidence::Withheld, |text| {
                SignalingEvidence::Redacted(text.to_owned())
            }),
        }
    }

    pub fn retained_bytes(&self) -> usize {
        match &self.evidence {
            SignalingEvidence::Redacted(text) => text.len(),
            SignalingEvidence::RedactedFrame(bytes) => bytes.len(),
            SignalingEvidence::Withheld | SignalingEvidence::Metadata => 0,
        }
    }

    pub fn into_event(
        self,
        index: usize,
        timestamp_us: i64,
        direction: WireDirection,
    ) -> SignalingEvent {
        SignalingEvent {
            id: SignalingId(index as u32),
            index,
            timestamp_us,
            direction: format!("{direction:?}"),
            protocol: self.protocol.to_owned(),
            summary: self.summary,
            byte_range: 0..0,
            frame_id: None,
            inspect_target: self.target,
            evidence: self.evidence,
        }
    }

    fn control(raw: Bytes) -> Option<(String, Bytes)> {
        let report = ControlStreamMessage::inspect_bytes(raw.clone());
        let message = report.parsed.ok()?;
        let path = matches!(&message, ControlStreamMessage::Setup(setup) if setup.path().is_some_and(|path| !path.is_empty()));
        let bytes = masked_frame(&raw, &report.tree, path)?;
        ControlStreamMessage::decode_exact(bytes.clone()).ok()?;
        Some((message.message_name().to_owned(), bytes))
    }

    fn request(raw: Bytes) -> Option<(String, Bytes)> {
        let report = RequestStreamMessage::inspect_bytes(raw.clone());
        let message = report.parsed.ok()?;
        let bytes = masked_frame(&raw, &report.tree, false)?;
        RequestStreamMessage::decode_exact(bytes.clone()).ok()?;
        let mut name = message.message_name().to_owned();
        if let Some(id) = message.request_id() {
            name.push_str(&format!(" request={}", id.0));
        }
        let alias = match message {
            RequestStreamMessage::SubscribeOk(ok) => Some(ok.track_alias),
            RequestStreamMessage::Publish(publish) => Some(publish.track_alias),
            _ => None,
        };
        if let Some(alias) = alias {
            name.push_str(&format!(" alias={}", alias.0));
        }
        Some((name, bytes))
    }
}

/// Copy only fixed-width numeric fields and the original vi64 encodings.
/// Names, URIs, tokens, reason phrases and opaque extensions start masked.
/// A malformed, incomplete or unparseable projection is withheld entirely.
fn masked_frame(raw: &[u8], tree: &SyntaxTree, mut path: bool) -> Option<Bytes> {
    if tree.is_partial() {
        return None;
    }
    let mut safe = vec![b'x'; raw.len()];
    for node in &tree.nodes {
        let span = node.span.byte_range();
        match node.coding {
            BitCoding::Vi64 | BitCoding::BytesBe(1) | BitCoding::BytesLe(1) => {
                safe.get_mut(span.clone())?.copy_from_slice(raw.get(span)?);
            }
            // PATH is SETUP's first odd option (§9.1.2). Supply a new
            // path-abempty of the same size, without retaining the URI.
            BitCoding::Blob if path => {
                if let Some(first) = safe.get_mut(span)?.first_mut() {
                    *first = b'/';
                }
                path = false;
            }
            _ => {}
        }
    }
    Some(Bytes::from(safe))
}

// The property block and media payload are two distinct wire extents.
// In particular, a FETCH object carries a length field between them.
// Preserve the exact property body in local coordinates, without
// fabricating a record prefix or including it in the exported media.
pub fn record_properties(
    draft: &mut IngestDraft,
    packet: PacketId,
    timestamp_us: i64,
    direction: WireDirection,
    bytes: Bytes,
    object: &str,
) {
    const RX: WirePart = WirePart {
        protocol: "LOC",
        label: "LOC properties",
        target: crate::targets::LOC_PROPERTIES,
        direction: WireDirection::Rx,
        layout: WireLayout::Payload,
    };
    const TX: WirePart = WirePart {
        direction: WireDirection::Tx,
        ..RX
    };
    let index = draft.transport.len();
    let id = TransportId(index as u32);
    draft.container_configs.loc_packets.insert(id, packet);
    draft.transport.push(TransportEvent {
        id,
        index,
        timestamp_us,
        direction: format!("{direction:?}"),
        protocol: "LOC".to_owned(),
        summary: format!("{object} · LOC ({} B)", bytes.len()),
        byte_range: 0..0,
        inspect_target: crate::targets::LOC_PROPERTIES,
        wire: Some(WireRecord {
            kind: if direction == WireDirection::Rx {
                &RX
            } else {
                &TX
            },
            chunk_number: None,
            data_range: 0..bytes.len(),
            bytes,
            media: Vec::new(),
        }),
    });
}
