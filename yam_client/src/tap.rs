//! CLI capture. The supervisor owns completion and publication. Protocol
//! workers can only enqueue bounded summaries and never touch the file.

mod summary;

use std::{
    io::{self, Write},
    num::NonZeroU64,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender, TrySendError},
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use client_utils::tap::{ManifestKind, NoopTap, TapEvent, WireTap};
use stream_types::tap_archive::{SessionRole, TAP_VERSION, TapRecord, TapSummary as Summary};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use self::summary::summarize;
use crate::{
    errors::{ClientError, ClientResult},
    pipeline::sinks::recording::{PreparedRecording, StagedRecording},
};

const QUEUE_RECORDS: usize = 4096;

// The record bound covers inline metadata. Charge the only variable-length
// field separately, including the row currently being serialized (1 MiB).
const QUEUE_UNIT_IDS: usize = 128 * 1024;

struct QueuedRecord {
    record: TapRecord,
    _units: Option<OwnedSemaphorePermit>,
}

// A single sender shared by all producers lets the supervisor close the queue
// without waiting for the last clone. The lock covers only a nonblocking send
// or a state transition. File I/O and serialization are exclusively off-thread.
enum State {
    Open {
        tx: SyncSender<QueuedRecord>,
        events: u64,
    },
    Draining,
    Failed(ClientError),
    Abandoned,
}

struct Queue {
    start: Instant,
    sessions: AtomicU64,
    unit_budget: Arc<Semaphore>,
    state: Mutex<State>,
    failed: CancellationToken,
}

impl Queue {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn new(capacity: usize) -> (Arc<Self>, Receiver<QueuedRecord>) {
        let (tx, rx) = mpsc::sync_channel(capacity);
        let queue = Arc::new(Self {
            start: Instant::now(),
            sessions: AtomicU64::new(0),
            unit_budget: Arc::new(Semaphore::new(QUEUE_UNIT_IDS)),
            state: Mutex::new(State::Open { tx, events: 0 }),
            failed: CancellationToken::new(),
        });
        (queue, rx)
    }

    // Allocate exactly once when dispatching a protocol client. Each clone
    // used by its handshake, traffic and delivery driver keeps this scope.
    fn bind(self: &Arc<Self>, session_role: SessionRole) -> ClientResult<JsonlTap> {
        let previous = self
            .sessions
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| ClientError::TapSequenceExhausted)?;
        Ok(JsonlTap {
            session_id: NonZeroU64::new(previous + 1).expect("checked session increment"),
            session_role,
            queue: self.clone(),
        })
    }

    fn fail(&self, error: ClientError) {
        let mut state = self.lock();
        if matches!(*state, State::Open { .. } | State::Draining) {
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
    session_id: NonZeroU64,
    session_role: SessionRole,
    queue: Arc<Queue>,
}

impl JsonlTap {
    fn enqueue(
        &self,
        tx: &SyncSender<QueuedRecord>,
        events: &mut u64,
        now: Instant,
        summary: Summary,
    ) -> ClientResult<()> {
        let event_seq = events
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or(ClientError::TapSequenceExhausted)?;
        let units = match &summary {
            Summary::FrameLineage { unit_ids, .. } if !unit_ids.is_empty() => {
                let permits = self
                    .queue
                    .unit_budget
                    .clone()
                    .try_acquire_many_owned(unit_ids.len() as u32)
                    .map_err(|_| ClientError::TapUnitOverflow {
                        queued_limit: QUEUE_UNIT_IDS,
                        requested: unit_ids.len(),
                    })?;
                Some(permits)
            }
            _ => None,
        };
        let record = TapRecord {
            tap_version: TAP_VERSION,
            event_seq,
            session_id: self.session_id,
            session_role: self.session_role,
            unix_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() as u64),
            elapsed_ms: now.saturating_duration_since(self.queue.start).as_millis() as u64,
            summary,
        };
        tx.try_send(QueuedRecord {
            record,
            _units: units,
        })
        .map_err(|error| match error {
            TrySendError::Full(_) => ClientError::TapOverflow,
            TrySendError::Disconnected(_) => ClientError::TapWriterStopped,
        })?;
        *events = event_seq.get();
        Ok(())
    }

    fn send_locked(
        &self,
        mut state: std::sync::MutexGuard<'_, State>,
        now: Instant,
        summary: Summary,
    ) {
        let State::Open { tx, events } = &mut *state else {
            return;
        };
        if let Err(error) = self.enqueue(tx, events, now, summary) {
            // Seal before releasing the lock so no later event can cross a gap.
            *state = State::Failed(error);
            drop(state);
            self.queue.failed.cancel();
        }
    }

    fn send(&self, now: Instant, summary: Summary) {
        self.send_locked(self.queue.lock(), now, summary);
    }
}

impl WireTap for JsonlTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        self.send(now, summarize(event));
    }

    fn try_on_flush_cancelled(&mut self, now: Instant, frame_seq: u64, submission: u64) {
        if let Ok(state) = self.queue.state.try_lock() {
            let event = TapEvent::flush_cancelled(frame_seq, submission);
            self.send_locked(state, now, summarize(event));
        }
    }

    fn on_manifest(&mut self, now: Instant, kind: ManifestKind, body: Bytes) {
        self.send(now, summary::manifest(kind, body.len()));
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
    queue: Arc<Queue>,
    done: oneshot::Receiver<Option<PreparedRecording>>,
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Cancelling setup or a pending finish must revoke all outstanding
        // producers. Only the supervisor can install the staged file.
        *self.queue.lock() = State::Abandoned;
        self.queue.failed.cancel();
    }
}

#[derive(Default)]
pub(crate) struct TapRecording(Option<Writer>);

// Keep the temporary file here while source and sink construction can
// still fail. A CLI returning an error may exit without waiting for threads.
struct PendingWriter {
    queue: Arc<Queue>,
    records: Receiver<QueuedRecord>,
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
        let (queue, records) = Queue::new(QUEUE_RECORDS);
        Self(Some(PendingWriter {
            queue,
            records,
            file,
        }))
    }

    pub(crate) fn producer(&self, role: SessionRole) -> ClientResult<ClientTap> {
        match &self.0 {
            Some(writer) => Ok(ClientTap::Jsonl(writer.queue.bind(role)?)),
            None => Ok(ClientTap::default()),
        }
    }

    pub(crate) fn start(self) -> ClientResult<TapRecording> {
        let Some(PendingWriter {
            queue,
            records,
            file,
        }) = self.0
        else {
            return Ok(TapRecording::default());
        };
        let (finished, done) = oneshot::channel();
        let owner = queue.clone();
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
        Ok(TapRecording(Some(Writer { queue: owner, done })))
    }
}

impl TapRecording {
    #[cfg(test)]
    pub(crate) fn producer(&self) -> ClientTap {
        match &self.0 {
            Some(writer) => ClientTap::Jsonl(writer.queue.bind(SessionRole::Pull).unwrap()),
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
        let queue = &writer.queue;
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
        let queue = &writer.queue;
        {
            let mut state = queue.lock();
            if matches!(*state, State::Open { .. }) {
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
    records: &Receiver<QueuedRecord>,
    abort: &CancellationToken,
) -> ClientResult<Option<PreparedRecording>> {
    let mut written = 0u64;
    for queued in records {
        if abort.is_cancelled() {
            file.discard();
            return Ok(None);
        }
        // Recover the original OS error from serde_json before attaching
        // context. Do not retry a failed buffered write on Drop.
        if let Err(error) = write_record(&mut file.writer, &queued.record)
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
        TapDeliveryStep, TapDir, TapHandshakeEvent, TapMoqDelivery, TapQosEvent,
        TapRtpNegotiationId, TapSignalingEvent as Signal, TapTransportKind, TapUnitId,
    };
    use stream_types::tap_archive::{DeliveryStep, MAX_LINE_BYTES, MAX_UNIT_IDS, UnitStatus};

    fn lineage(ids: impl IntoIterator<Item = u64>, missing_fragments: u16) -> TapEvent {
        TapEvent::Qos(TapQosEvent::FrameLineage {
            frame_seq: 0,
            units: ids.into_iter().map(TapUnitId).collect(),
            source: None,
            missing_fragments,
            is_keyframe: true,
        })
    }

    fn row(summary: Summary) -> TapRecord {
        TapRecord {
            tap_version: TAP_VERSION,
            event_seq: NonZeroU64::MIN,
            session_id: NonZeroU64::MIN,
            session_role: SessionRole::Pull,
            unix_ms: 1,
            elapsed_ms: 2,
            summary,
        }
    }

    #[tokio::test]
    async fn interleaved_clients_keep_their_scope_across_clones_and_header_replay() {
        use media_core::delivery::{
            LiveQueueDecision, QueueEffect, QueueFrameAction, QueueTrigger,
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pipe.jsonl");
        let setup = PreparedTap::stage(Some(&path)).unwrap();
        let bind = |role| match setup.producer(role).unwrap() {
            ClientTap::Jsonl(tap) => tap,
            ClientTap::Noop(_) => panic!("tap not enabled"),
        };
        let mut pull = bind(SessionRole::Pull);
        let mut first = bind(SessionRole::Push);
        let mut second = bind(SessionRole::Push);
        let mut driver = pull.clone();
        let now = Instant::now();
        // Reverse dispatch order, identical times and identical frame numbers.
        second.on_event(now, lineage([7], 0));
        first.on_event(now, lineage([0, 3], 0));
        pull.on_event(now, lineage([0, 9, 0, u64::MAX], 0));
        for submission in [1, 2] {
            if submission == 2 {
                driver.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::LiveQueue(LiveQueueDecision {
                        trigger: QueueTrigger::Offer { frame_seq: 13 },
                        effect: QueueEffect::Frame {
                            frame: 0,
                            action: QueueFrameAction::HeaderScheduled,
                        },
                    })),
                );
            }
            for step in [TapDeliveryStep::Submitted, TapDeliveryStep::Flushed] {
                driver.on_event(
                    now,
                    TapEvent::Qos(TapQosEvent::FrameDelivery {
                        frame_seq: 0,
                        submission: Some(submission),
                        step,
                    }),
                );
            }
        }
        // Only the supervisor can publish. All producers remain live here.
        let recording = setup.start().unwrap();
        let output = recording.finish().await.unwrap().unwrap();
        publish_recordings(vec![output], &CancellationToken::new()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.ends_with('\n'));
        let rows = text
            .lines()
            .map(|line| serde_json::from_str::<TapRecord>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 8);
        for (index, record) in rows.iter().enumerate() {
            assert_eq!(record.tap_version, 1);
            assert_eq!(record.event_seq.get(), index as u64 + 1);
            assert_eq!(record.elapsed_ms, rows[0].elapsed_ms);
            assert_eq!(record.session_id.get(), [3, 2, 1, 1, 1, 1, 1, 1][index]);
            assert_eq!(
                record.session_role,
                if index < 2 {
                    SessionRole::Push
                } else {
                    SessionRole::Pull
                }
            );
        }
        for (record, expected) in rows
            .iter()
            .zip([vec![7], vec![0, 3], vec![0, 9, 0, u64::MAX]])
        {
            let Summary::FrameLineage {
                frame_seq: 0,
                units,
                unit_ids,
                unit_status: UnitStatus::Recorded,
                ..
            } = &record.summary
            else {
                panic!("missing contributions")
            };
            assert_eq!(*units, expected.len());
            assert_eq!(&**unit_ids, expected.as_slice());
        }
        let Summary::LiveQueue(queue) = rows[5].summary else {
            panic!("missing replay")
        };
        assert_eq!(queue.related_frames().collect::<Vec<_>>(), vec![13, 0]);
        for (index, submission, step) in [
            (3, 1, DeliveryStep::Submitted),
            (4, 1, DeliveryStep::Flushed),
            (6, 2, DeliveryStep::Submitted),
            (7, 2, DeliveryStep::Flushed),
        ] {
            assert_eq!(
                rows[index].summary,
                Summary::FrameDelivery {
                    frame_seq: 0,
                    submission: Some(submission),
                    step
                }
            );
        }
    }

    #[test]
    fn unit_budget_keeps_the_original_count_and_only_the_observed_prefix() {
        for (count, missing, status) in [
            (0, 0, UnitStatus::Unknown),
            (2, 1, UnitStatus::Partial),
            (MAX_UNIT_IDS, 0, UnitStatus::Recorded),
            (MAX_UNIT_IDS + 1, 0, UnitStatus::BudgetExceeded),
        ] {
            let ids = (0..count).map(|i| u64::MAX - i as u64).collect::<Vec<_>>();
            let record = row(summarize(lineage(ids.iter().copied(), missing)));
            let mut bytes = Vec::new();
            write_record(&mut bytes, &record).unwrap();
            assert!(bytes.len() <= MAX_LINE_BYTES);
            assert_eq!(serde_json::from_slice::<TapRecord>(&bytes).unwrap(), record);
            let Summary::FrameLineage {
                unit_ids,
                units,
                unit_status,
                missing_fragments,
                ..
            } = record.summary
            else {
                unreachable!()
            };
            assert_eq!(units, count);
            assert_eq!(unit_status, status);
            assert_eq!(missing_fragments, missing);
            assert_eq!(&*unit_ids, &ids[..count.min(MAX_UNIT_IDS)]);
        }
    }

    #[test]
    fn pending_unit_budget_is_released_by_the_writer_and_overflow_seals_capture() {
        let (queue, records) = Queue::new(QUEUE_RECORDS);
        let mut tap = queue.bind(SessionRole::Pull).unwrap();
        let now = Instant::now();
        let full = || lineage(0..MAX_UNIT_IDS as u64, 0);
        for _ in 0..QUEUE_UNIT_IDS / MAX_UNIT_IDS {
            tap.on_event(now, full());
        }
        assert_eq!(queue.unit_budget.available_permits(), 0);
        let writing = records.try_recv().unwrap();
        assert_eq!(queue.unit_budget.available_permits(), 0);
        drop(writing);
        assert_eq!(queue.unit_budget.available_permits(), MAX_UNIT_IDS);
        tap.on_event(now, full());
        assert!(!queue.failed.is_cancelled());
        tap.on_event(now, lineage([0], 0));
        assert!(queue.failed.is_cancelled());
        assert!(matches!(
            queue.take_failure(),
            Some(ClientError::TapUnitOverflow {
                queued_limit: QUEUE_UNIT_IDS,
                requested: 1
            })
        ));
        tap.on_event(now, lineage([], 0));
        assert_eq!(records.into_iter().count(), QUEUE_UNIT_IDS / MAX_UNIT_IDS);
        assert_eq!(queue.unit_budget.available_permits(), QUEUE_UNIT_IDS);
    }

    #[test]
    fn disabled_tap_never_creates_a_recording_or_producer_queue() {
        let setup = PreparedTap::stage(None).unwrap();
        for role in [SessionRole::Pull, SessionRole::Push, SessionRole::Push] {
            let ClientTap::Noop(_) = setup.producer(role).unwrap() else {
                panic!("capture unexpectedly enabled")
            };
        }
        assert!(setup.start().unwrap().0.is_none());
    }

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
        let row = serde_json::to_value(summarize(event)).unwrap();
        assert_eq!(row["event"], "LiveQueue");
        assert_eq!(row["trigger"]["frame_seq"], 22);
        assert_eq!(row["effect"]["frame"], 11);
        assert_eq!(row["effect"]["action"]["kind"], "trimmed");
        assert_eq!(row["effect"]["action"]["cause"], "frame_limit");
        assert!(row.get("submission").is_none());
    }

    #[test]
    fn partial_rtp_origins_keep_only_the_reported_contributors() {
        use client_utils::tap::{
            TapFrameSource, TapRtpParameter, TapRtpVideoRecord, TapRtpVideoSource,
        };

        for (incomplete, parameter, expected) in [
            (false, TapRtpParameter::Negotiated, UnitStatus::Recorded),
            (true, TapRtpParameter::Negotiated, UnitStatus::Partial),
            (false, TapRtpParameter::NoUniquePacket, UnitStatus::Partial),
            (false, TapRtpParameter::BeforeGap, UnitStatus::Partial),
            (false, TapRtpParameter::NotCaptured, UnitStatus::Partial),
        ] {
            let mut event = lineage([11, 3], 0);
            let TapEvent::Qos(TapQosEvent::FrameLineage { source, .. }) = &mut event else {
                unreachable!()
            };
            *source = Some(TapFrameSource::RtpVideo(Box::new(TapRtpVideoSource {
                table: TapUnitId(99),
                epoch: 2,
                revision: 3,
                binding: 1,
                commits: 2..2,
                selected_after: None,
                record: TapRtpVideoRecord::Picture {
                    inserted_prefix: 1,
                    incomplete,
                },
                changes: vec![],
                parameters: vec![(0, parameter)],
                omitted: false,
            })));
            let Summary::FrameLineage {
                unit_ids,
                unit_status,
                missing_fragments,
                ..
            } = summarize(event)
            else {
                unreachable!()
            };
            assert_eq!(&*unit_ids, &[11, 3]);
            assert_eq!(unit_status, expected);
            assert_eq!(missing_fragments, 0);
        }
    }

    #[test]
    fn negotiated_tracks_keep_selections_without_sdp_or_codec_text() {
        use client_utils::tap::{
            TapRtpCodec, TapRtpMapSource, TapRtpPayload, TapRtpRtx, TapRtpTrackConfig,
        };
        use stream_types::tap_archive::{Direction, MediaKind};

        let secret = "PRIVATE_SENTINEL";
        let sdp = format!("v=0\r\na=ice-pwd:{secret}\r\na=fmtp:96 {secret}\r\n");
        let negotiation = TapRtpNegotiationId(u64::MAX);
        let round_trip = |event| {
            let record = row(summarize(event));
            let mut bytes = Vec::new();
            write_record(&mut bytes, &record).unwrap();
            let text = std::str::from_utf8(&bytes).unwrap();
            for forbidden in [secret, "ice-pwd", "a=fmtp"] {
                assert!(!text.contains(forbidden));
            }
            serde_json::from_slice::<TapRecord>(&bytes).unwrap().summary
        };
        assert_eq!(
            round_trip(TapEvent::Signaling(Signal::Sdp {
                direction: TapDir::Rx,
                kind: secret,
                negotiation: Some(negotiation),
                sdp_text: sdp.clone().into(),
            })),
            Summary::Sdp {
                direction: Direction::Rx,
                negotiation: Some(negotiation),
                bytes: sdp.len(),
            }
        );

        let audio = TapRtpTrackConfig {
            negotiation,
            track_key: 0,
            media_index: 2,
            primary: TapRtpPayload {
                payload_type: 0,
                format_index: 1,
                rtpmap: TapRtpMapSource::Static,
                fmtp_index: None,
            },
            codec: TapRtpCodec::Audio(secret),
            clock_rate: 8_000,
            channels: Some(1),
            initial_config: false,
            rtx: None,
        };
        let video = TapRtpTrackConfig {
            negotiation,
            track_key: 1,
            media_index: 4,
            primary: TapRtpPayload {
                payload_type: 96,
                format_index: 3,
                rtpmap: TapRtpMapSource::Attribute(5),
                fmtp_index: Some(4),
            },
            codec: TapRtpCodec::Video(secret),
            clock_rate: 90_000,
            channels: None,
            initial_config: true,
            rtx: Some(TapRtpRtx {
                payload: TapRtpPayload {
                    payload_type: 97,
                    format_index: 0,
                    rtpmap: TapRtpMapSource::Attribute(1),
                    fmtp_index: Some(2),
                },
                apt: 96,
                rtx_time_ms: Some(0),
            }),
        };
        for (config, kind) in [(audio, MediaKind::Audio), (video, MediaKind::Video)] {
            let Summary::RtpTrackConfigured(actual) =
                round_trip(TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)))
            else {
                panic!("missing track configuration")
            };
            assert_eq!(actual.codec, kind);
            assert_eq!(actual.negotiation, negotiation);
            assert_eq!(actual.track_key, config.track_key);
            assert_eq!(actual.media_index, config.media_index);
            assert_eq!(actual.primary, config.primary);
            assert_eq!(actual.clock_rate, config.clock_rate);
            assert_eq!(actual.channels, config.channels);
            assert_eq!(actual.initial_config, config.initial_config);
            assert_eq!(actual.rtx, config.rtx);
        }
    }

    #[test]
    fn rejected_auxiliary_rtp_keeps_its_wire_unit_and_reason_in_the_cli() {
        use client_utils::tap::{TapRtpAdmission, TapRtpSource};

        let source = TapRtpSource {
            negotiation: Some(TapRtpNegotiationId(9)),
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
            let row = serde_json::to_value(summarize(event)).unwrap();
            assert_eq!(row["event"], "RtpAdmission");
            assert_eq!(row["unit"], 41);
            assert_eq!(row["negotiation"], 9);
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
        let producer = setup.producer(SessionRole::Pull).unwrap();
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
                negotiation: None,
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
        assert_eq!(rows[3]["event"], "Sdp");
        assert!(rows[3].get("negotiation").is_none());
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
            let (queue, _rx) = Queue::new(1);
            let (finished, done) = oneshot::channel();
            let recording = TapRecording(Some(Writer {
                queue: queue.clone(),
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
        let (queue, rx) = Queue::new(1);
        let now = Instant::now();
        let mut tap = queue.bind(SessionRole::Pull).unwrap();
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
            rx.try_recv().unwrap().record.summary,
            Summary::FrameDelivery {
                frame_seq: 9,
                submission: Some(2),
                step: DeliveryStep::FlushCancelled,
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
            let (queue, receiver) = Queue::new(1);
            let mut a = queue.bind(SessionRole::Pull).unwrap();
            let mut b = a.clone();
            let (finished, done) = oneshot::channel();
            let recording = TapRecording(Some(Writer {
                queue: queue.clone(),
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
        let records = events.map(|event| serde_json::to_value(summarize(event)).unwrap());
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
            let row = serde_json::to_value(summarize(event)).unwrap();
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
