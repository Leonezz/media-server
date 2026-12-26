use std::{
    io::{self, Write},
    path::Path,
    sync::{Arc, Mutex},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use client_utils::tap::{
    HttpBodyKind, NoopTap, TapDir, TapEvent, TapMoqDelivery, TapSignalingEvent, TapTransportKind,
    WireTap,
};
use moq_formats::transport::{messages::RequestStreamMessage, params::MessageParameter};
use serde::Serialize;
use tokio_util::sync::CancellationToken;
use wire_codec::WireDecode;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{ClientError, ClientResult},
    pipeline::sinks::recording::{PreparedRecording, StagedRecording},
};

#[derive(Debug, Serialize)]
struct TapRecord {
    unix_ms: u64,
    elapsed_ms: u64,
    event: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    moq: Option<serde_json::Value>,
}

fn direction_name(direction: TapDir) -> &'static str {
    match direction {
        TapDir::Tx => "tx",
        TapDir::Rx => "rx",
    }
}

impl TapRecord {
    /// The in-process tap can inspect original bytes. A persistent diagnostic
    /// log only needs routing and delivery facts, never tokens or media.
    fn new(unix_ms: u64, elapsed_ms: u64, event: TapEvent) -> Self {
        let (name, fields) = match event {
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction,
                stream_id,
                msg_kind,
                raw_bytes,
            }) => {
                // Parse the exact frame, including non-minimal vi64 widths.
                // Failed parsing must never fall back to Debug of the raw bytes.
                let message = RequestStreamMessage::decode_exact(raw_bytes.clone()).ok();
                let request_id = message
                    .as_ref()
                    .and_then(|msg| msg.request_id())
                    .map(|id| id.0);
                let fill = message.as_ref().is_some_and(|msg| {
                    msg.parameters()
                        .iter()
                        .any(|p| matches!(p, MessageParameter::FillParameters(_)))
                });
                (
                    "MoqtControl",
                    serde_json::json!({
                        "direction": direction_name(direction), "stream_id": stream_id,
                        "message": msg_kind, "wire_bytes": raw_bytes.len(),
                        "request_id": request_id, "fill": fill,
                    }),
                )
            }
            TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                direction,
                raw_json,
                ..
            }) => (
                "MsfCatalog",
                serde_json::json!({
                    "direction": direction_name(direction), "snapshot_bytes": raw_json.len(),
                }),
            ),
            TapEvent::TransportUnit {
                id,
                direction,
                payload,
                kind:
                    TapTransportKind::MoqObject {
                        request_id,
                        delivery,
                        group_id,
                        object_id,
                        status,
                        loc_header,
                    },
            } => {
                let (route, track_alias, subscription_id) = match delivery {
                    TapMoqDelivery::Subgroup { track_alias, .. } => {
                        ("subgroup", Some(track_alias), None)
                    }
                    TapMoqDelivery::Datagram { track_alias } => {
                        ("datagram", Some(track_alias), None)
                    }
                    TapMoqDelivery::Fetch { .. } => ("fetch", None, None),
                    TapMoqDelivery::Fill {
                        subscription_id, ..
                    } => ("fill", None, Some(subscription_id)),
                };
                (
                    "MoqObject",
                    serde_json::json!({
                        "direction": direction_name(direction), "unit_id": id.0,
                        "delivery": route, "subscription_id": subscription_id,
                        "request_id": request_id, "track_alias": track_alias, "group_id": group_id,
                        "subgroup_id": delivery.subgroup_id(), "object_id": object_id, "status": status,
                        "property_bytes": loc_header.len(), "payload_bytes": payload.len(),
                    }),
                )
            }
            event => {
                return Self {
                    unix_ms,
                    elapsed_ms,
                    event: format!("{event:?}"),
                    moq: None,
                };
            }
        };
        Self {
            unix_ms,
            elapsed_ms,
            event: name.into(),
            moq: Some(fields),
        }
    }
}

#[derive(Clone)]
pub struct JsonlTap {
    start: Instant,
    writer: Arc<Mutex<Option<Capture>>>,
    failed: CancellationToken,
}

struct Capture {
    file: StagedRecording,
    records: u64,
    error: Option<ClientError>,
}

impl WireTap for JsonlTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        let mut state = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(capture) = state.as_mut() else {
            return;
        };
        if capture.error.is_some() {
            return;
        }
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        let elapsed_ms = now.saturating_duration_since(self.start).as_millis() as u64;
        let rec = TapRecord::new(unix_ms, elapsed_ms, event);
        // serde_json's From conversion restores the original I/O error,
        // including its OS code, rather than wrapping it as ErrorKind::Other.
        let result = serde_json::to_writer(&mut capture.file.writer, &rec)
            .map_err(io::Error::from)
            .and_then(|()| capture.file.writer.write_all(b"\n"))
            .ctx(ClientError::TapWrite, |e| {
                frame!("tap.write", records_completed = capture.records).with_reason(e.diagnostic())
            });
        match result {
            Ok(()) => capture.records += 1,
            Err(error) => {
                capture.error = Some(error);
                self.failed.cancel();
            }
        }
    }

    fn on_http_body(&mut self, _now: Instant, _kind: HttpBodyKind, _raw: Bytes) {}
}

#[derive(Clone)]
pub enum ClientTap {
    Noop(NoopTap),
    Jsonl(JsonlTap),
}

impl Default for ClientTap {
    fn default() -> Self {
        Self::Noop(NoopTap)
    }
}

impl ClientTap {
    pub(crate) fn stage(path: Option<&Path>) -> ClientResult<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let capture = Capture {
            file: StagedRecording::open(path.to_owned()).ctx(ClientError::TapOpen, |e| {
                frame!("tap.stage").with_reason(e.diagnostic())
            })?,
            records: 0,
            error: None,
        };
        Ok(Self::Jsonl(JsonlTap {
            start: Instant::now(),
            writer: Arc::new(Mutex::new(Some(capture))),
            failed: CancellationToken::new(),
        }))
    }

    #[cfg(test)]
    pub(crate) fn read_only(path: &Path, capacity: usize) -> Self {
        let tap = Self::stage(Some(path)).unwrap();
        if let Self::Jsonl(jsonl) = &tap {
            let mut guard = jsonl.writer.lock().unwrap();
            guard.as_mut().unwrap().file.make_read_only(capacity);
        }
        tap
    }

    /// Only the pipeline supervisor consumes this notification. Taking the
    /// capture also makes every outstanding clone inert during shutdown.
    pub(crate) async fn write_failure(&self) -> ClientError {
        let Self::Jsonl(tap) = self else {
            return std::future::pending().await;
        };
        tap.failed.cancelled().await;
        let mut capture = tap
            .writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .expect("supervisor consumes the failure once");
        // The staged file will be removed. Avoid retrying a failed write on Drop.
        capture.file.discard();
        capture
            .error
            .take()
            .expect("failure stored before notification")
    }

    pub(crate) fn finish(self) -> ClientResult<Option<PreparedRecording>> {
        let Self::Jsonl(tap) = self else {
            return Ok(None);
        };
        let Some(capture) = tap.writer.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return Ok(None);
        };
        if let Some(error) = capture.error {
            capture.file.discard();
            return Err(error);
        }
        capture
            .file
            .finish()
            .ctx(ClientError::TapFinish, |e| {
                frame!("tap.finish", records = capture.records).with_reason(e.reason())
            })
            .map(Some)
    }
}

impl WireTap for ClientTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if let Self::Jsonl(t) = self {
            t.on_event(now, event);
        }
    }

    fn on_http_body(&mut self, now: Instant, kind: HttpBodyKind, raw: Bytes) {
        if let Self::Jsonl(t) = self {
            t.on_http_body(now, kind, raw);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use client_utils::tap::TapUnitId;

    #[test]
    fn moq_jsonl_keeps_ids_but_no_control_catalog_or_media_bytes() {
        let private = Bytes::from_static(b"PRIVATE_MOQ_WIRE");
        let events = [
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction: TapDir::Tx,
                stream_id: 2,
                msg_kind: "SETUP",
                raw_bytes: private.clone(),
            }),
            TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                direction: TapDir::Rx,
                namespace: "PRIVATE_SCOPE".into(),
                raw_json: private.clone(),
            }),
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                id: TapUnitId(91),
                kind: TapTransportKind::MoqObject {
                    request_id: u64::MAX - 1,
                    delivery: TapMoqDelivery::Subgroup {
                        track_alias: 1 << 62,
                        subgroup_id: 3,
                    },
                    group_id: u64::MAX,
                    object_id: 88,
                    status: 0,
                    loc_header: private.clone(),
                },
                payload: private,
            },
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction: TapDir::Rx,
                stream_id: 4,
                msg_kind: "REQUEST_UPDATE",
                raw_bytes: Bytes::from_static(&[2, 2, 6, 0]),
            }),
        ];
        let records =
            events.map(|event| serde_json::to_value(TapRecord::new(1, 2, event)).unwrap());
        assert!(!serde_json::to_string(&records).unwrap().contains("PRIVATE"));
        assert_eq!(records[0]["moq"]["wire_bytes"], 16);
        assert_eq!(records[1]["moq"]["direction"], "rx");
        assert_eq!(records[2]["moq"]["request_id"], u64::MAX - 1);
        assert_eq!(records[2]["moq"]["delivery"], "subgroup");
        assert_eq!(records[2]["moq"]["track_alias"], 1_u64 << 62);
        assert_eq!(records[2]["moq"]["subgroup_id"], 3);
        assert_eq!(
            records[2]["moq"].get("subscription_id"),
            Some(&serde_json::Value::Null)
        );
        assert_eq!(records[2]["moq"]["group_id"], u64::MAX);
        assert_eq!(records[3]["moq"]["request_id"], 6);
    }

    #[test]
    fn moq_jsonl_distinguishes_datagram_fetch_and_update_fill_without_a_subgroup() {
        for (delivery, route, alias, owner) in [
            (
                TapMoqDelivery::Datagram { track_alias: 9 },
                "datagram",
                Some(9),
                None,
            ),
            (
                TapMoqDelivery::Fetch { subgroup_id: None },
                "fetch",
                None,
                None,
            ),
            (
                TapMoqDelivery::Fill {
                    subscription_id: 2,
                    subgroup_id: None,
                },
                "fill",
                None,
                Some(2),
            ),
        ] {
            let event = TapEvent::TransportUnit {
                id: TapUnitId(5),
                direction: TapDir::Tx,
                kind: TapTransportKind::MoqObject {
                    request_id: 6,
                    delivery,
                    group_id: 1,
                    object_id: 0,
                    status: 0,
                    loc_header: Bytes::new(),
                },
                payload: Bytes::new(),
            };
            let record = TapRecord::new(1, 2, event).moq.unwrap();
            assert_eq!(record["delivery"], route);
            assert_eq!(record["request_id"], 6);
            assert_eq!(record.get("track_alias"), Some(&serde_json::json!(alias)));
            assert_eq!(
                record.get("subscription_id"),
                Some(&serde_json::json!(owner))
            );
            assert_eq!(record.get("subgroup_id"), Some(&serde_json::Value::Null));
        }
    }
}
