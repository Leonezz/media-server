use std::time::Instant;

use codec_common::video::VideoCodecCommon;
use media_core::{
    MediaFrame,
    delivery::interleave::{AvInterleave, Lane},
};
use mpegts_adapter::{
    CcDiscontinuityPolicy, DemuxTraceEvent, MpegTsDemuxConfig, MpegTsStreamDemuxEngine,
    MpegTsStreamInfo,
};
use mpegts_formats::TS_PACKET_LEN;
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncSeekExt},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use super::pacing::{LoopPacer, LoopSpan, shift_frame_timestamp};
use crate::{
    cli::PaceMode,
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SourceReport},
};

pub(super) fn spawn_ts_source(
    input: String,
    loop_input: bool,
    pace: PaceMode,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    if input == "-" && loop_input {
        return Err(ClientError::InvalidArgument(
            "--loop cannot be used with stdin ('-') MPEG-TS input".into(),
        ));
    }
    // A single packet can complete a multi-megabyte PES. Keep only one
    // accepted frame in flight in addition to the bounded decoder batch.
    let (tx, rx) = mpsc::channel(1);
    let stop = cancel.child_token();
    let mut source = TsSource {
        tx,
        stop: stop.clone(),
        pace,
        pacer: LoopPacer::new(),
        total_bytes: 0,
    };
    let task = tokio::spawn(async move {
        let started = Instant::now();
        if input == "-" {
            source.read_stdin().await?;
        } else {
            let metadata = tokio::fs::metadata(&input)
                .await
                .ctx(ClientError::TsInput, |e| {
                    frame!("mpegts.stat_input").with_reason(e.diagnostic())
                })?;
            if !metadata.is_file() {
                return Err(ClientError::InvalidArgument(
                    "MPEG-TS input must be a regular file or stdin ('-')".into(),
                ));
            }
            let mut file = File::open(&input).await.ctx(ClientError::TsInput, |e| {
                frame!("mpegts.open_input").with_reason(e.diagnostic())
            })?;
            let mut offset = loop_input.then_some(0);
            while let Some(next) = source.read_pass(&mut file, offset).await? {
                file.rewind().await.ctx(ClientError::TsInput, |e| {
                    frame!("mpegts.rewind_input").with_reason(e.diagnostic())
                })?;
                offset = Some(next);
            }
        }
        Ok(SourceReport {
            kind: "ts".into(),
            target: Some(input),
            frames_emitted: source.pacer.frames_emitted(),
            bytes_received: Some(source.total_bytes),
            elapsed_ms: started.elapsed().as_millis() as u64,
            detail: None,
        })
    });

    Ok(MediaSourceHandle {
        stop,
        rx,
        task,
        // PMT updates can add another track later in the stream.
        capabilities: Default::default(),
    })
}

struct TsSource {
    tx: mpsc::Sender<MediaFrame>,
    stop: CancellationToken,
    pace: PaceMode,
    pacer: LoopPacer,
    total_bytes: u64,
}

impl TsSource {
    async fn read_stdin(&mut self) -> ClientResult<()> {
        #[cfg(unix)]
        {
            use std::os::unix::{fs::FileTypeExt, io::AsFd};
            // A blocking stdin read can hold runtime shutdown open after
            // cancellation. On macOS opening /dev/stdin duplicates the file
            // description and ignores O_NONBLOCK. Configure it on the pipe.
            let stdin = std::io::stdin();
            let fd = stdin.as_fd().try_clone_to_owned()?;
            let file = std::fs::File::from(fd);
            let kind = file.metadata()?.file_type();
            if kind.is_file() {
                self.read_pass(&mut File::from_std(file), None).await?;
                return Ok(());
            }
            if kind.is_fifo() {
                let mut pipe = tokio::net::unix::pipe::Receiver::from_file(file)?;
                let result = self.read_pass(&mut pipe, None).await;
                let restored = pipe.into_blocking_fd();
                result?;
                restored?;
                return Ok(());
            }
            Err(ClientError::InvalidArgument(
                "MPEG-TS stdin requires a pipe or redirected regular file".into(),
            ))
        }
        #[cfg(not(unix))]
        {
            self.read_pass(&mut tokio::io::stdin(), None).await?;
            Ok(())
        }
    }

    /// Only physical EOF drains the last PES and VVC pictures. A cancelled
    /// read or closed consumer never flushes a partial input as a complete file.
    async fn read_pass(
        &mut self,
        reader: &mut (impl AsyncRead + Unpin),
        loop_offset: Option<u64>,
    ) -> ClientResult<Option<u64>> {
        let config = MpegTsDemuxConfig {
            cc_policy: CcDiscontinuityPolicy::Fail,
            resync_on_sync_loss: false,
            strict_eof: true,
            ..Default::default()
        };
        let mut order = TsOrder::default();
        let max_bytes = config.max_total_buffered_bytes;
        let mut demux = MpegTsStreamDemuxEngine::new(config);
        let mut buf = vec![0; 16 * 1024];
        let mut batch = Vec::new();
        let mut span = LoopSpan::default();
        let before = self.pacer.frames_emitted();
        // A file has no packet arrival clock. Count time spent waiting on
        // input across reads, excluding our own pacing and consumer backpressure.
        // Neither a short read nor an unrelated packet renews the oldest wait.
        let mut now = tokio::time::Instant::now().into_std();
        loop {
            let remaining = order
                .queue
                .poll_timeout()
                .map(|t| t.saturating_duration_since(now));
            let started = tokio::time::Instant::now();
            let read = tokio::select! {
                biased;
                _ = self.stop.cancelled() => return Ok(None),
                _ = self.tx.closed() => return Ok(None),
                _ = async { tokio::time::sleep(remaining.unwrap()).await }, if remaining.is_some() => None,
                n = reader.read(&mut buf) => Some(n.ctx(ClientError::TsInput, |e| {
                    frame!("mpegts.read_input", bytes_read = self.total_bytes).with_reason(e.diagnostic())
                })),
            };
            now += started.elapsed();
            let eof = matches!(read, Some(Ok(0)));
            order.queue.expire(now, |_, frame, ()| batch.push(frame));
            let decoded = match read {
                None => Ok(()),
                Some(Err(e)) => Err(e),
                Some(Ok(n)) => {
                    self.total_bytes += n as u64;
                    order.decode(&mut demux, &buf[..n], now, max_bytes, &mut batch)
                }
            };
            if eof || decoded.is_err() {
                order.queue.finish(|_, frame, ()| batch.push(frame));
            }
            // Preserve committed frames even when a later packet in this read fails.
            for mut frame in batch.drain(..) {
                if let Some(offset) = loop_offset {
                    span.observe(&frame)?;
                    if offset != 0 {
                        shift_frame_timestamp(&mut frame, offset);
                    }
                }
                if !self
                    .pacer
                    .send(frame, self.pace, &self.stop, &self.tx)
                    .await
                {
                    decoded?;
                    return Ok(None);
                }
            }
            decoded?;
            if eof {
                if self.pacer.frames_emitted() == before {
                    return Err(ClientError::InvalidArgument(
                        "MPEG-TS input contained no supported media samples".into(),
                    ));
                }
                return loop_offset
                    .map(|offset| span.next_offset(offset))
                    .transpose();
            }
        }
    }
}

/// A VVC AU can finish several audio PESs after its DTS, especially when
/// temporal subsets use distinct PIDs. Merge only a confirmed VVC/audio pair.
#[derive(Default)]
struct TsOrder {
    pair: Option<MpegTsStreamInfo>,
    queue: AvInterleave<()>,
}

impl TsOrder {
    fn offer(&mut self, now: Instant, frame: MediaFrame, batch: &mut Vec<MediaFrame>) {
        if self.pair.is_none() {
            batch.push(frame);
            return;
        }
        let lane = if frame.is_video() {
            Lane::Video
        } else {
            Lane::Audio
        };
        self.queue
            .offer(now, lane, frame, (), 0, &mut |_, f, ()| batch.push(f));
    }

    fn decode(
        &mut self,
        demux: &mut MpegTsStreamDemuxEngine,
        mut input: &[u8],
        now: Instant,
        max_bytes: usize,
        batch: &mut Vec<MediaFrame>,
    ) -> ClientResult<()> {
        let mut retained = 0usize;
        let mut after_psi = Vec::new();
        loop {
            // At most one packet after stride detection. Queries below see
            // the committed selection, never a guessed PID or future PMT.
            let (step, rest) = input.split_at(input.len().min(TS_PACKET_LEN));
            let mut psi = false;
            let emit = |event: DemuxTraceEvent<'_>| match event {
                DemuxTraceEvent::Psi(_) => psi = true,
                DemuxTraceEvent::Frame(frame) => {
                    retained = retained.saturating_add(frame.frame.retained_bytes());
                    if retained <= max_bytes {
                        // PMT replacement may first release old pictures.
                        // Initial stride detection may then emit new ones.
                        if psi {
                            after_psi.push(frame.frame);
                        } else {
                            self.offer(now, frame.frame, batch);
                        }
                    }
                }
                DemuxTraceEvent::Packet(_) => {}
            };
            let decoded = if step.is_empty() {
                demux.finish_eof_traced(emit)
            } else {
                demux.push_bytes_traced(step, emit)
            };
            if psi {
                let selected = demux.stream_info().filter(|info| {
                    info.video_codec == Some(VideoCodecCommon::VVC) && info.audio_pid.is_some()
                });
                if self.pair.as_ref() != selected {
                    self.queue.finish(|_, frame, ()| batch.push(frame));
                    self.queue = AvInterleave::default();
                    self.pair = selected.cloned();
                }
                for frame in after_psi.drain(..) {
                    self.offer(now, frame, batch);
                }
            }
            decoded.ctx(ClientError::TsInput, |e| {
                frame!(
                    "mpegts.decode_input",
                    stream_offset = demux.input_offset(),
                    eof = step.is_empty()
                )
                .with_reason(e.diagnostic())
            })?;
            if retained > max_bytes {
                return Err(ClientError::InvalidArgument(
                    "MPEG-TS decoded batch exceeds the input memory budget".into(),
                ));
            }
            if rest.is_empty() {
                return Ok(());
            }
            input = rest;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mpegts_adapter::MpegTsAdapterError;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    // Both AAC samples in the first nine packets await the first VVC picture.
    const MIXED: &[u8] = include_bytes!("../../../tests/e2e/vvenc-b-aac.ts.bin");
    const PREFIX: usize = 9 * TS_PACKET_LEN;

    fn source(capacity: usize) -> (TsSource, mpsc::Receiver<MediaFrame>) {
        let (tx, rx) = mpsc::channel(capacity);
        (
            TsSource {
                tx,
                stop: CancellationToken::new(),
                pace: PaceMode::Asap,
                pacer: LoopPacer::new(),
                total_bytes: 0,
            },
            rx,
        )
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_input_expires_a_wait_without_flushing_incomplete_video() {
        let (mut source, mut rx) = source(8);
        let stop = source.stop.clone();
        let (mut writer, mut reader) = tokio::io::duplex(MIXED.len());
        writer.write_all(&MIXED[..PREFIX]).await.unwrap();
        let task = tokio::spawn(async move { source.read_pass(&mut reader, None).await });
        assert!(matches!(
            rx.recv().await,
            Some(MediaFrame::AudioConfig { .. })
        ));
        tokio::time::advance(Duration::from_millis(900)).await;
        assert!(rx.try_recv().is_err());
        // A partial next packet does not renew the oldest wait.
        writer.write_all(&MIXED[PREFIX..PREFIX + 1]).await.unwrap();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(101)).await;
        tokio::task::yield_now().await;
        for _ in 0..2 {
            assert!(matches!(rx.try_recv(), Ok(MediaFrame::Audio { .. })));
        }
        stop.cancel();
        assert!(task.await.unwrap().unwrap().is_none());
        assert!(rx.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_consumer_is_cancellable_and_does_not_expire_available_input() {
        for cancel in [false, true] {
            let (mut source, mut rx) = source(1);
            let stop = source.stop.clone();
            let full = source.tx.clone().reserve_owned().await.unwrap();
            let (mut writer, mut reader) = tokio::io::duplex(MIXED.len());
            writer.write_all(&MIXED[..PREFIX]).await.unwrap();
            let task = async move { source.read_pass(&mut reader, None).await };
            tokio::pin!(task);
            assert!(futures::poll!(&mut task).is_pending());
            writer.write_all(&MIXED[PREFIX..]).await.unwrap();
            writer.shutdown().await.unwrap();
            tokio::time::advance(Duration::from_secs(2)).await;
            if cancel {
                stop.cancel();
                assert!(task.await.unwrap().is_none());
                assert!(rx.try_recv().is_err());
                continue;
            }
            drop(full);
            let read = async move {
                let mut times = Vec::new();
                while let Some(frame) = rx.recv().await {
                    if !frame.is_sequence_header() {
                        times.push((frame.get_decode_timestamp_ns(), frame.is_audio()));
                    }
                }
                times
            };
            let (result, times) = tokio::join!(task, read);
            result.unwrap();
            assert_eq!(times.len(), 34);
            assert!(times.is_sorted());
        }
    }

    #[tokio::test]
    async fn continuity_failure_delivers_only_the_committed_prefix() {
        // Drop the second audio PES packet; the next audio CC skips a value.
        let mut damaged = MIXED.to_vec();
        damaged.drain(8 * TS_PACKET_LEN..PREFIX);
        let (mut source, mut rx) = source(64);
        let err = source
            .read_pass(&mut damaged.as_slice(), None)
            .await
            .unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<MpegTsAdapterError>(&err),
            Some(MpegTsAdapterError::ContinuityDiscontinuity { .. })
        ));
        assert!(matches!(rx.try_recv(), Ok(MediaFrame::AudioConfig { .. })));
        assert!(matches!(rx.try_recv(), Ok(MediaFrame::Audio { .. })));
        assert!(rx.try_recv().is_err());
        assert_eq!(source.pacer.frames_emitted(), 1);
    }

    #[test]
    fn decoded_batch_is_bounded_including_configuration_bytes() {
        let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        demux.push_bytes(&MIXED[..PREFIX], &mut frames).unwrap();
        let cost = frames[0].retained_bytes();
        for (budget, kept) in [(cost - 1, 0), (cost, 1)] {
            let mut order = TsOrder::default();
            let mut demux = MpegTsStreamDemuxEngine::new(Default::default());
            let mut frames = Vec::new();
            assert!(
                order
                    .decode(
                        &mut demux,
                        &MIXED[..PREFIX],
                        Instant::now(),
                        budget,
                        &mut frames
                    )
                    .is_err()
            );
            assert_eq!(frames.len(), kept);
        }
    }
}
