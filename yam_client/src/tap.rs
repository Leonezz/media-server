//! CLI capture. The supervisor owns completion and publication. Protocol
//! workers can only enqueue fixed-size summaries and never touch the file.

mod summary;

use std::{
    io::{self, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use client_utils::tap::{ManifestKind, NoopTap, TapEvent, WireTap};
use serde::Serialize;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use self::summary::Summary;
use crate::{
    errors::{ClientError, ClientResult},
    pipeline::sinks::recording::{PreparedRecording, StagedRecording},
};

const QUEUE_RECORDS: usize = 4096;

#[derive(Debug, Serialize)]
struct TapRecord {
    unix_ms: u64,
    elapsed_ms: u64,
    #[serde(flatten)]
    summary: Summary,
}

// A single sender shared by all producers lets the supervisor close the queue
// without waiting for the last clone. The lock covers only a nonblocking send
// or a state transition. File I/O and serialization are exclusively off-thread.
enum State {
    Open(SyncSender<TapRecord>),
    Draining,
    Failed(ClientError),
    Abandoned,
}

struct Queue {
    state: Mutex<State>,
    failed: CancellationToken,
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn send_locked(&self, mut state: std::sync::MutexGuard<'_, State>, record: TapRecord) {
        let State::Open(tx) = &*state else { return };
        let error = match tx.try_send(record) {
            Ok(()) => return,
            Err(TrySendError::Full(_)) => ClientError::TapOverflow,
            Err(TrySendError::Disconnected(_)) => ClientError::TapWriterStopped,
        };
        // Seal before releasing the lock so no later event can cross a gap.
        *state = State::Failed(error);
        drop(state);
        self.failed.cancel();
    }

    fn fail(&self, error: ClientError) {
        let mut state = self.lock();
        if matches!(*state, State::Open(_) | State::Draining) {
            *state = State::Failed(error);
        }
        drop(state);
        self.failed.cancel();
    }

    fn take_failure(&self) -> Option<ClientError> {
        let mut state = self.lock();
        if !matches!(*state, State::Failed(_)) {
            return None;
        }
        let State::Failed(error) = std::mem::replace(&mut *state, State::Abandoned) else {
            unreachable!()
        };
        Some(error)
    }
}

#[derive(Clone)]
pub struct JsonlTap {
    start: Instant,
    queue: Arc<Queue>,
}

impl JsonlTap {
    fn record(&self, now: Instant, summary: Summary) -> TapRecord {
        TapRecord {
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            elapsed_ms: now.saturating_duration_since(self.start).as_millis() as u64,
            summary,
        }
    }

    fn send(&self, now: Instant, summary: Summary) {
        let record = self.record(now, summary);
        self.queue.send_locked(self.queue.lock(), record);
    }
}

impl WireTap for JsonlTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        self.send(now, event.into());
    }

    fn try_on_flush_cancelled(&mut self, now: Instant, frame_seq: u64, submission: u64) {
        if let Ok(state) = self.queue.state.try_lock() {
            let event = TapEvent::flush_cancelled(frame_seq, submission);
            self.queue
                .send_locked(state, self.record(now, event.into()));
        }
    }

    fn on_manifest(&mut self, now: Instant, kind: ManifestKind, body: Bytes) {
        self.send(now, Summary::manifest(kind, body.len()));
    }
}

/// Dispatch once at the protocol boundary. Deliberately has no WireTap impl.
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

struct Writer {
    tap: JsonlTap,
    done: oneshot::Receiver<Option<PreparedRecording>>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Cancelling setup or a pending finish must revoke all outstanding
        // producers. Only the supervisor can install the staged file.
        *self.tap.queue.lock() = State::Abandoned;
        self.tap.queue.failed.cancel();
    }
}

#[derive(Default)]
pub(crate) struct TapRecording(Option<Writer>);

// Keep the temporary file here while source and sink construction can
// still fail. A CLI returning an error may exit without waiting for threads.
struct PendingWriter {
    tap: JsonlTap,
    records: Receiver<TapRecord>,
    file: StagedRecording,
}

#[must_use]
#[derive(Default)]
pub(crate) struct PreparedTap(Option<PendingWriter>);

impl PreparedTap {
    pub(crate) fn stage(path: Option<&Path>) -> ClientResult<Self> {
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let file = StagedRecording::open(path.to_owned()).ctx(ClientError::TapOpen, |e| {
            frame!("tap.stage").with_reason(e.diagnostic())
        })?;
        Ok(Self::with_file(file))
    }

    fn with_file(file: StagedRecording) -> Self {
        let (tx, records) = mpsc::sync_channel(QUEUE_RECORDS);
        let tap = JsonlTap {
            start: Instant::now(),
            queue: Arc::new(Queue {
                state: Mutex::new(State::Open(tx)),
                failed: CancellationToken::new(),
            }),
        };
        Self(Some(PendingWriter { tap, records, file }))
    }

    pub(crate) fn producer(&self) -> ClientTap {
        self.0
            .as_ref()
            .map(|writer| ClientTap::Jsonl(writer.tap.clone()))
            .unwrap_or_default()
    }

    pub(crate) fn start(self) -> ClientResult<TapRecording> {
        let Some(PendingWriter { tap, records, file }) = self.0 else {
            return Ok(TapRecording::default());
        };
        let (finished, done) = oneshot::channel();
        let queue = tap.queue.clone();
        // A permanent blocking_recv task would occupy the only blocking
        // thread on small runtimes, preventing file sinks from completing.
        std::thread::Builder::new()
            .name("yams-tap".into())
            .spawn(move || {
                // A panic must also wake an otherwise idle supervisor.
                let _wake = queue.failed.clone().drop_guard();
                let output = match write_records(file, &records, &queue.failed) {
                    Ok(output) => output,
                    Err(error) => {
                        queue.fail(error);
                        None
                    }
                };
                let _ = finished.send(output);
            })
            .ctx(ClientError::TapOpen, |e| {
                frame!("tap.spawn").with_reason(e.diagnostic())
            })?;
        Ok(TapRecording(Some(Writer { tap, done })))
    }
}

impl TapRecording {
    #[cfg(test)]
    pub(crate) fn producer(&self) -> ClientTap {
        match &self.0 {
            Some(writer) => ClientTap::Jsonl(writer.tap.clone()),
            None => ClientTap::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn read_only(path: &Path, capacity: usize) -> Self {
        let mut file = StagedRecording::open(path.to_owned()).unwrap();
        file.make_read_only(capacity);
        PreparedTap::with_file(file).start().unwrap()
    }

    pub(crate) async fn write_failure(&self) -> ClientError {
        let Some(writer) = &self.0 else {
            return std::future::pending().await;
        };
        let queue = &writer.tap.queue;
        queue.failed.cancelled().await;
        // The wake guard also fires if the writer unwinds without setting
        // a failure. Seal the queue before handing the error to the driver.
        queue.fail(ClientError::TapWriterStopped);
        queue
            .take_failure()
            .unwrap_or(ClientError::TapWriterStopped)
    }

    pub(crate) async fn finish(self) -> ClientResult<Option<PreparedRecording>> {
        let Some(mut writer) = self.0 else {
            return Ok(None);
        };
        let queue = &writer.tap.queue;
        {
            let mut state = queue.lock();
            if matches!(*state, State::Open(_)) {
                *state = State::Draining;
            }
        }
        let output = (&mut writer.done).await;
        if let Some(error) = queue.take_failure() {
            return Err(error);
        }
        match output {
            Ok(output) => Ok(output),
            // A failed writer can also drop the result channel. When the
            // driver already received its error, do not report it twice.
            Err(_) if matches!(*queue.lock(), State::Abandoned) => Ok(None),
            Err(_) => Err(ClientError::TapWriterStopped),
        }
    }
}

fn write_record(mut writer: impl Write, record: &TapRecord) -> io::Result<()> {
    serde_json::to_writer(&mut writer, record)?;
    writer.write_all(b"\n")
}

fn write_records(
    mut file: StagedRecording,
    records: &Receiver<TapRecord>,
    abort: &CancellationToken,
) -> ClientResult<Option<PreparedRecording>> {
    let mut written = 0u64;
    for record in records {
        if abort.is_cancelled() {
            file.discard();
            return Ok(None);
        }
        // Recover the original OS error from serde_json before attaching
        // context. Do not retry a failed buffered write on Drop.
        if let Err(error) = write_record(&mut file.writer, &record)
            .ctx(ClientError::TapWrite, |e| {
                frame!("tap.write", records_completed = written).with_reason(e.diagnostic())
            })
        {
            file.discard();
            return Err(error);
        }
        written += 1;
    }
    if abort.is_cancelled() {
        file.discard();
        return Ok(None);
    }
    file.finish()
        .ctx(ClientError::TapFinish, |e| {
            frame!("tap.finish", records = written).with_reason(e.reason())
        })
        .map(Some)
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use super::*;
    use crate::pipeline::sinks::recording::publish_recordings;
    use client_utils::tap::{
        TapDir, TapHandshakeEvent, TapMoqDelivery, TapQosEvent, TapSignalingEvent as Signal,
        TapTransportKind, TapUnitId,
    };

    #[test]
    fn live_queue_json_preserves_the_trigger_and_removed_frame() {
        use media_core::delivery::{
            LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger, RecoveryCause,
        };
        let event = TapEvent::Qos(TapQosEvent::LiveQueue(LiveQueueDecision {
            trigger: QueueTrigger::Offer { frame_seq: 22 },
            effect: QueueEffect::Frame {
                frame: 11,
                action: QueueFrameAction::Trimmed {
                    cause: RecoveryCause::FrameLimit,
                },
            },
        }));
        let row = serde_json::to_value(Summary::from(event)).unwrap();
        assert_eq!(row["event"], "LiveQueue");
        assert_eq!(row["trigger"]["frame_seq"], 22);
        assert_eq!(row["effect"]["frame"], 11);
        assert_eq!(row["effect"]["action"]["kind"], "trimmed");
        assert_eq!(row["effect"]["action"]["cause"], "frame_limit");
        assert!(row.get("submission").is_none());
    }

    #[test]
    fn rejected_auxiliary_rtp_keeps_its_wire_unit_and_reason_in_the_cli() {
        use client_utils::tap::{TapRtpAdmission, TapRtpSource};

        let source = TapRtpSource {
            unit: TapUnitId(41),
            track_key: 2,
            media_ssrc: Some(123),
            generation: None,
        };
        for (decision, label) in [
            (TapRtpAdmission::RetiredSource, "retired_source"),
            (TapRtpAdmission::AuxiliaryRejected, "auxiliary_rejected"),
            (TapRtpAdmission::IngestFailed, "ingest_failed"),
        ] {
            let event = TapEvent::Qos(TapQosEvent::RtpAdmission {
                source,
                seq: 15,
                decision,
            });
            let row = serde_json::to_value(Summary::from(event)).unwrap();
            assert_eq!(row["event"], "RtpAdmission");
            assert_eq!(row["unit"], 41);
            assert_eq!(row["media_ssrc"], 123);
            assert_eq!(row.get("generation"), Some(&serde_json::Value::Null));
            assert_eq!(row["decision"], label);
        }
    }

    #[test]
    fn dropping_setup_removes_the_stage_before_returning_even_with_a_producer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.jsonl");
        fs::write(&path, b"prior capture").unwrap();
        let setup = PreparedTap::stage(Some(&path)).unwrap();
        let producer = setup.producer();
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        drop(setup);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert_eq!(fs::read(&path).unwrap(), b"prior capture");
        drop(producer);
    }

    #[tokio::test]
    async fn cli_capture_contains_fixed_metadata_only_and_seals_all_producers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let recording = PreparedTap::stage(Some(&path)).unwrap().start().unwrap();
        let ClientTap::Jsonl(mut a) = recording.producer() else {
            panic!()
        };
        let mut b = a.clone();
        assert!(!a.wants_keylog());
        let now = Instant::now();
        let secret = "PRIVATE_SENTINEL";
        let wire = Bytes::from(format!(
            "GET /?token={secret} HTTP/1.1\r\nAuthorization: Bearer {secret}\r\nCookie: sid={secret}\r\n\r\n"
        ));
        for signal in [
            Signal::HttpRawHead {
                direction: TapDir::Tx,
                status_code: None,
                raw_head: wire.clone(),
            },
            Signal::RtspControl {
                direction: TapDir::Rx,
                summary: secret.into(),
                raw_bytes: wire.clone(),
            },
            Signal::SipControl {
                direction: TapDir::Rx,
                status_code: Some(401),
                bytes: wire.len(),
            },
            Signal::Sdp {
                kind: secret,
                direction: TapDir::Tx,
                sdp_text: secret.into(),
            },
            Signal::RtmpAmfCommand {
                direction: TapDir::Tx,
                csid: 1,
                msid: 2,
                amf_version: 0,
                name: secret.into(),
                transaction_id: 1.0,
                raw_payload: wire.clone(),
            },
            Signal::MoqtControl {
                direction: TapDir::Tx,
                stream_id: 3,
                msg_kind: secret,
                raw_bytes: wire.clone(),
            },
            Signal::MsfCatalog {
                direction: TapDir::Rx,
                namespace: secret.into(),
                raw_json: wire.clone(),
            },
        ] {
            a.on_event(now, TapEvent::Signaling(signal));
        }
        b.on_event(
            now,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                protocol_version: secret,
                srtp_profile: secret.into(),
                peer_fingerprint: secret.into(),
                peer_cert_len: Some(9),
                srtp_keying_material: Some(wire.to_vec()),
            }),
        );
        b.on_event(
            now,
            TapEvent::TransportUnit {
                id: TapUnitId(17),
                direction: TapDir::Rx,
                kind: TapTransportKind::RtmpChunk {
                    csid: 3,
                    msid: 4,
                    msg_type_id: 18,
                    timestamp: 0,
                    fmt: 0,
                    raw_header: wire.clone(),
                },
                payload: wire.clone(),
            },
        );
        a.on_event(
            now,
            TapEvent::Qos(TapQosEvent::Feedback {
                kind: secret,
                direction: TapDir::Rx,
                detail: secret.into(),
            }),
        );
        b.on_manifest(now, ManifestKind::HlsPlaylist, wire.clone());
        let prepared = tokio::time::timeout(Duration::from_secs(5), recording.finish())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!path.exists());
        // Neither producer needs to be dropped to finish. A delayed callback
        // after the owner has sealed the stream cannot append another row.
        a.on_manifest(now, ManifestKind::DashMpd, wire.clone());
        publish_recordings(vec![prepared], &CancellationToken::new()).unwrap();
        let output = fs::read_to_string(&path).unwrap();
        assert!(!output.contains(secret));
        assert!(!output.contains("Authorization"));
        assert!(!output.contains("Cookie"));
        let rows: Vec<serde_json::Value> = output
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(rows.len(), 11);
        assert_eq!(rows[0]["event"], "HttpRawHead");
        assert_eq!(rows[0]["direction"], "Tx");
        assert_eq!(rows[0]["bytes"], wire.len());
        assert_eq!(rows[2]["status_code"], 401);
        assert_eq!(rows[8]["kind"], "RtmpChunk");
        assert_eq!(rows[8]["id"], 17);
        assert_eq!(rows[10]["event"], "HlsPlaylist");
        assert!(
            rows.iter()
                .all(|row| row["unix_ms"].is_u64() && row["elapsed_ms"].is_u64())
        );
    }

    #[tokio::test]
    async fn disconnected_writer_is_reported_once_even_when_idle() {
        for consume in [true, false] {
            let (sender, _rx) = mpsc::sync_channel(1);
            let queue = Arc::new(Queue {
                state: Mutex::new(State::Open(sender)),
                failed: CancellationToken::new(),
            });
            let (finished, done) = oneshot::channel();
            let recording = TapRecording(Some(Writer {
                tap: JsonlTap {
                    start: Instant::now(),
                    queue: queue.clone(),
                },
                done,
            }));
            drop(finished);
            queue.failed.cancel();
            if consume {
                assert!(matches!(
                    recording.write_failure().await,
                    ClientError::TapWriterStopped
                ));
                assert!(matches!(*queue.lock(), State::Abandoned));
                assert!(recording.finish().await.unwrap().is_none());
            } else {
                assert!(matches!(
                    recording.finish().await,
                    Err(ClientError::TapWriterStopped)
                ));
            }
        }
    }

    #[test]
    fn cancellation_skips_a_borrowed_writer_and_records_only_the_available_receipt() {
        let (tx, rx) = mpsc::sync_channel(1);
        let queue = Arc::new(Queue {
            state: Mutex::new(State::Open(tx)),
            failed: CancellationToken::new(),
        });
        let now = Instant::now();
        let mut tap = JsonlTap {
            start: now,
            queue: queue.clone(),
        };
        let held = queue.lock();
        let (done, ready) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            tap.try_on_flush_cancelled(now, 9, 1);
            done.send(tap).unwrap();
        });
        let result = ready.recv_timeout(Duration::from_secs(5));
        drop(held);
        worker.join().unwrap();
        let mut tap = result.expect("cancellation waited for the writer queue");
        tap.try_on_flush_cancelled(now, 9, 2);
        assert!(matches!(
            rx.try_recv().unwrap().summary,
            Summary::FrameDelivery {
                frame_seq: 9,
                submission: Some(2),
                step: "flush_cancelled",
            }
        ));
        assert!(!queue.failed.is_cancelled());
    }

    #[tokio::test]
    async fn first_overflow_seals_the_queue_and_fails_even_if_no_supervisor_polled_yet() {
        for consume in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("existing.jsonl");
            fs::write(&path, b"old").unwrap();
            let file = StagedRecording::open(path.clone()).unwrap();
            // Park the receiver until both producers have attempted a send.
            let (sender, receiver) = mpsc::sync_channel(1);
            let queue = Arc::new(Queue {
                state: Mutex::new(State::Open(sender)),
                failed: CancellationToken::new(),
            });
            let mut a = JsonlTap {
                start: Instant::now(),
                queue: queue.clone(),
            };
            let mut b = a.clone();
            let (finished, done) = oneshot::channel();
            let recording = TapRecording(Some(Writer {
                tap: a.clone(),
                done,
            }));
            let now = Instant::now();
            a.on_manifest(now, ManifestKind::HlsPlaylist, Bytes::new());
            assert!(!queue.failed.is_cancelled());
            b.on_manifest(now, ManifestKind::DashMpd, Bytes::new());
            assert!(queue.failed.is_cancelled());
            a.on_manifest(now, ManifestKind::HlsPlaylist, Bytes::new());
            if consume {
                assert!(matches!(
                    recording.write_failure().await,
                    ClientError::TapOverflow
                ));
            }
            let result = write_records(file, &receiver, &queue.failed).unwrap();
            assert!(result.is_none());
            assert!(finished.send(result).is_ok());
            let terminal = recording.finish().await;
            if consume {
                assert!(matches!(terminal, Ok(None)))
            } else {
                assert!(matches!(terminal, Err(ClientError::TapOverflow)))
            }
            assert_eq!(fs::read(&path).unwrap(), b"old");
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[tokio::test]
    async fn dropped_supervisor_seals_late_clones_without_installing_capture() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("existing.jsonl");
        fs::write(&path, b"old").unwrap();
        let mut recording = PreparedTap::stage(Some(&path)).unwrap().start().unwrap();
        let ClientTap::Jsonl(mut producer) = recording.producer() else {
            panic!()
        };
        producer.on_manifest(Instant::now(), ManifestKind::HlsPlaylist, Bytes::new());
        // Observe the real worker's terminal handoff without keeping the
        // publication owner alive.
        let (_, placeholder) = oneshot::channel();
        let done = std::mem::replace(&mut recording.0.as_mut().unwrap().done, placeholder);
        drop(recording);
        producer.on_manifest(Instant::now(), ManifestKind::DashMpd, Bytes::new());
        let result = tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .unwrap()
            .unwrap();
        drop(result);
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn moq_jsonl_keeps_ids_but_no_control_catalog_or_media_bytes() {
        let private = Bytes::from_static(b"PRIVATE_MOQ_WIRE");
        let events = [
            TapEvent::Signaling(Signal::MoqtControl {
                direction: TapDir::Tx,
                stream_id: 2,
                msg_kind: "SETUP",
                raw_bytes: private.clone(),
            }),
            TapEvent::Signaling(Signal::MsfCatalog {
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
            TapEvent::Signaling(Signal::MoqtControl {
                direction: TapDir::Rx,
                stream_id: 4,
                msg_kind: "REQUEST_UPDATE",
                raw_bytes: Bytes::from_static(&[2, 2, 6, 0]),
            }),
        ];
        let records = events.map(|event| {
            serde_json::to_value(TapRecord {
                unix_ms: 1,
                elapsed_ms: 2,
                summary: event.into(),
            })
            .unwrap()
        });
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
            let row = serde_json::to_value(Summary::from(event)).unwrap();
            assert_eq!(row["event"], "MoqObject");
            let record = &row["moq"];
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
