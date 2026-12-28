//! Two active CMAF responses can remain open until the next segment boundary.
//! Keep one read future per response, polling them in turn on the session task.

use std::{future::poll_fn, task::Poll};

use super::*;

const LANES: [HttpResponseLane; 2] = [HttpResponseLane::Primary, HttpResponseLane::Companion];

// Restore the serial capture context on EOF, error, stop or future cancellation.
struct PairedTap<T: WireTap>(Arc<Mutex<T>>);

impl<T: WireTap> Drop for PairedTap<T> {
    fn drop(&mut self) {
        if T::ENABLED {
            self.0.on_http_lane(HttpResponseLane::Serial);
        }
    }
}

enum Reader<F, B> {
    Opening(F),
    Streaming(B),
    Buffered(B, Bytes),
}

enum ReadEvent<R> {
    Opened(R),
    Piece {
        next: R,
        bytes: Bytes,
        new_chunk: Option<usize>,
    },
    Eof,
    Missing,
}

impl<F, B> Reader<F, B>
where
    F: Future<Output = ClientUtilsResult<ResourceResponse<B>>> + Send,
    B: ResourceBody,
{
    // Own the in-progress read across polls of the other track, including its
    // timeout. A fragment, or even a single MP4 box, may span several reads.
    async fn next(self, idle: Duration) -> HttpFmp4ClientResult<ReadEvent<Self>> {
        let (body, mut bytes, new_chunk) = match self {
            Self::Opening(request) => {
                let response = timeout(idle, request)
                    .await
                    .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))??;
                if matches!(response, ResourceResponse::Rejected(404)) {
                    return Ok(ReadEvent::Missing);
                }
                let (_, body) = response.into_complete()?;
                return Ok(ReadEvent::Opened(Self::Streaming(body)));
            }
            Self::Streaming(mut body) => {
                let next = timeout(idle, async {
                    loop {
                        match body.next_chunk().await? {
                            Some(bytes) if bytes.is_empty() => tokio::task::yield_now().await,
                            result => return ClientUtilsResult::Ok(result),
                        }
                    }
                })
                .await
                .map_err(|_| HttpFmp4ClientError::ReadIdleTimeout(idle))??;
                let Some(bytes) = next else {
                    return Ok(ReadEvent::Eof);
                };
                let len = bytes.len();
                (body, bytes, Some(len))
            }
            Self::Buffered(body, bytes) => (body, bytes, None),
        };
        let piece = bytes.split_to(bytes.len().min(DEMUX_CHUNK_STEP_BYTES));
        let next = if bytes.is_empty() {
            Self::Streaming(body)
        } else {
            Self::Buffered(body, bytes)
        };
        Ok(ReadEvent::Piece {
            next,
            bytes: piece,
            new_chunk,
        })
    }
}

impl<R: SegmentSource<T>, T: WireTap, S: FrameSink> SegmentedDriver<'_, '_, R, T, S> {
    /// Drive an active primary/companion pair. Layer probes, byte ranges and
    /// closed segments continue to use the ordinary single-resource path.
    pub async fn paired_media<'i>(
        &mut self,
        urls: [&Url; 2],
        primary: TrackInput<'i>,
        companion: TrackResponse<'i>,
    ) -> HttpFmp4ClientResult<[SegmentStreamOutcome; 2]> {
        let TrackInput {
            track,
            sequencer,
            mut chunk_counter,
        } = primary;
        let mut tracks = [track, companion];
        debug_assert!(tracks[0].primary && !tracks[1].primary);
        debug_assert!(tracks.iter().all(|track| track.continuation.active()));
        let (source, mut output) = self.segment_output();
        if *tracks[0].awaiting_video_keyframe {
            output.delivery.require_video_keyframe();
        }
        let evidence = tracks.each_ref().map(SegmentEvidence::snapshot);
        let mut totals = [0; 2];
        let mut outcomes = [None, None];
        let idle = output.config.idle_timeout;
        let mut tap = PairedTap(output.tap.clone());
        let mut reads = urls.map(|url| {
            let request = source.fetch(
                ResourceRequest {
                    url,
                    kind: ResourceKind::Segment { range: None },
                    accept: output.config.segment_accept,
                    extra_headers: output.config.extra_headers,
                },
                output.tap.clone(),
            );
            Box::pin(Reader::Opening(request).next(idle))
        });
        let mut turn = 0usize;
        while outcomes.iter().any(Option::is_none) {
            let read = poll_fn(|cx| {
                for index in [turn, 1 - turn] {
                    if outcomes[index].is_some() {
                        continue;
                    }
                    if T::ENABLED {
                        tap.0.on_http_lane(LANES[index]);
                    }
                    if let Poll::Ready(event) = reads[index].as_mut().poll(cx) {
                        return Poll::Ready((index, event));
                    }
                }
                Poll::Pending
            });
            let Wait::Done((index, event)) = wait_with_delivery(
                read,
                false,
                output.delivery,
                output.config.session,
                output.controls,
                output.state,
            )
            .await?
            else {
                break;
            };
            turn = 1 - index;
            let next = match event? {
                ReadEvent::Opened(next) => {
                    if T::ENABLED && T::HTTP_BODY {
                        output.tap.on_http_media(0..usize::MAX);
                    }
                    next
                }
                ReadEvent::Piece {
                    next,
                    bytes,
                    new_chunk,
                } => {
                    if let Some(len) = new_chunk {
                        if let Some(counter) = chunk_counter.as_deref_mut() {
                            *counter = counter.saturating_add(1);
                        }
                        charge_chunk(&mut totals[index], len, output.config.max_segment_bytes)?;
                    }
                    match output
                        .decode(&mut tracks[index], sequencer, DemuxStep::Bytes(&bytes))
                        .await
                    {
                        Ok(None) => {}
                        Ok(Some(outcome)) => {
                            outcomes[index] = Some(outcome);
                            break;
                        }
                        Err(SegmentFailure::Response(err) | SegmentFailure::Session(err)) => {
                            return Err(err);
                        }
                    }
                    next
                }
                ReadEvent::Eof => {
                    outcomes[index] =
                        Some(evidence[index].finish(&mut tracks[index], SegmentKind::Media)?);
                    continue;
                }
                ReadEvent::Missing => {
                    outcomes[index] = Some(SegmentStreamOutcome::Missing);
                    continue;
                }
            };
            // Reuse both allocations; the losing future has never been dropped.
            reads[index].set(next.next(idle));
        }
        Ok(outcomes.map(|outcome| outcome.unwrap_or(SegmentStreamOutcome::Stopped)))
    }
}

#[cfg(test)]
mod tests {
    use std::{future::pending, time::Instant};

    use client_utils::tap::{TapEvent, TapUnitId};

    use super::*;
    use crate::engine::HttpFmp4DemuxEngine;

    const IDLE: Duration = Duration::from_millis(250);
    const STYP: &[u8] = b"\x00\x00\x00\x10stypmsdh\x00\x00\x00\x00";

    #[derive(Default, Debug)]
    struct Trace {
        lane: HttpResponseLane,
        windows: Vec<HttpResponseLane>,
        boxes: Vec<(HttpResponseLane, TapUnitId)>,
        closed: usize,
    }

    impl WireTap for Trace {
        const ENABLED: bool = true;
        const HTTP_BODY: bool = true;
        fn on_http_lane(&mut self, lane: HttpResponseLane) {
            self.lane = lane;
        }
        fn on_http_media(&mut self, _: std::ops::Range<usize>) {
            self.windows.push(self.lane);
        }
        fn on_event(&mut self, _: Instant, event: TapEvent) {
            if let TapEvent::TransportUnit { id, .. } = event {
                self.boxes.push((self.lane, id));
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Reply {
        NoHeaders,
        Rejected(u16),
        Body(&'static [Step]),
    }

    enum Step {
        Chunk(&'static [u8]),
        Pause,
        Stall,
    }

    struct Script([Reply; 2]);
    struct Body(&'static [Step], Arc<Mutex<Trace>>);

    impl SegmentSource<Trace> for Script {
        type Body = Body;
        async fn fetch(
            &self,
            request: ResourceRequest<'_>,
            tap: Arc<Mutex<Trace>>,
        ) -> ClientUtilsResult<ResourceResponse<Body>> {
            let index = usize::from(request.url.path() == "/audio");
            Ok(match self.0[index] {
                Reply::NoHeaders => pending().await,
                Reply::Rejected(status) => ResourceResponse::Rejected(status),
                Reply::Body(steps) => ResourceResponse::Complete {
                    final_url: request.url.clone(),
                    body: Body(steps, tap),
                },
            })
        }
    }

    impl ResourceBody for Body {
        async fn next_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
            while let Some((step, rest)) = self.0.split_first() {
                self.0 = rest;
                match step {
                    Step::Chunk(bytes) => return Ok(Some(Bytes::from_static(bytes))),
                    Step::Pause => tokio::time::sleep(Duration::from_millis(75)).await,
                    Step::Stall => pending().await,
                }
            }
            Ok(None)
        }
    }

    impl Drop for Body {
        fn drop(&mut self) {
            self.1.lock().unwrap().closed += 1;
        }
    }

    async fn run(
        replies: [Reply; 2],
        max_segment_bytes: usize,
        session: &SessionOptions,
    ) -> (HttpFmp4ClientResult<[SegmentStreamOutcome; 2]>, u64, Trace) {
        let config = SegmentedConfig {
            session,
            extra_headers: &[],
            manifest: ManifestKind::DashMpd,
            segment_accept: "",
            idle_timeout: IDLE,
            max_manifest_bytes: 1024,
            max_segment_bytes,
        };
        let (mut sink, _rx) = client_utils::sink::frame_channel(4);
        let mut driver =
            SegmentedDriver::new(config, Script(replies), Trace::default(), &mut sink, None)
                .unwrap();
        let trace = driver.tap.clone();
        let mut chunks = 0;
        let mut video = HttpFmp4DemuxEngine::new(Default::default());
        let mut audio = HttpFmp4DemuxEngine::new(Default::default());
        let primary = TrackInput {
            track: TrackResponse {
                primary: true,
                require_complete: true,
                continuation: SegmentContinuation::default(),
                demux: &mut video,
                awaiting_video_keyframe: &mut false,
            },
            sequencer: &mut TapSequencer::new(),
            chunk_counter: Some(&mut chunks),
        };
        let companion = TrackResponse {
            primary: false,
            require_complete: true,
            continuation: SegmentContinuation::default(),
            demux: &mut audio,
            awaiting_video_keyframe: &mut false,
        };
        let urls = ["https://example.org/video", "https://example.org/audio"]
            .map(|url| Url::parse(url).unwrap());
        let result = driver
            .paired_media(urls.each_ref(), primary, companion)
            .await;
        drop(driver);
        let trace = Arc::try_unwrap(trace)
            .expect("all pending reads dropped")
            .into_inner()
            .unwrap();
        assert_eq!(trace.lane, HttpResponseLane::Serial);
        (result, chunks, trace)
    }

    #[tokio::test(start_paused = true)]
    async fn paired_responses_charge_independent_limits_and_share_one_tap_sequence() {
        use Step::Chunk;
        let session = SessionOptions::ordered();
        let (outcome, chunks, trace) = run(
            [
                Reply::Body(&[
                    Chunk(b"\x00\x00\x00\x10styp"),
                    Chunk(b"msdh\x00\x00\x00\x00"),
                ]),
                Reply::Body(&[Chunk(STYP)]),
            ],
            STYP.len(),
            &session,
        )
        .await;
        assert!(matches!(
            outcome.unwrap(),
            [SegmentStreamOutcome::Missing, SegmentStreamOutcome::Missing]
        ));
        assert_eq!(chunks, 3);
        assert_eq!(trace.windows, LANES);
        assert_eq!(
            trace.boxes,
            [(LANES[1], TapUnitId(0)), (LANES[0], TapUnitId(1))]
        );
        assert_eq!(trace.closed, 2);

        let (outcome, _, trace) = run(
            [
                Reply::Body(&[Step::Stall]),
                Reply::Body(&[Chunk(STYP), Chunk(b"x")]),
            ],
            STYP.len(),
            &session,
        )
        .await;
        assert!(matches!(outcome, Err(HttpFmp4ClientError::ClientUtils(
            ClientUtilsError::HttpProtocol(HttpProtocolError::BodyLimit { limit })
        )) if limit == STYP.len()));
        assert_eq!(trace.closed, 2);
    }

    #[tokio::test(start_paused = true)]
    async fn companion_progress_does_not_restart_a_stalled_header_or_body_timeout() {
        use Step::{Chunk, Pause, Stall};
        let session = SessionOptions::ordered();
        for stalled in [Reply::NoHeaders, Reply::Body(&[Stall])] {
            let started = tokio::time::Instant::now();
            let (outcome, chunks, trace) = run(
                [
                    stalled,
                    Reply::Body(&[
                        Pause,
                        Chunk(STYP),
                        Pause,
                        Chunk(STYP),
                        Pause,
                        Chunk(STYP),
                        Stall,
                    ]),
                ],
                1024,
                &session,
            )
            .await;
            assert!(
                matches!(outcome, Err(HttpFmp4ClientError::ReadIdleTimeout(limit)) if limit == IDLE)
            );
            assert_eq!(chunks, 3);
            assert!(started.elapsed() < Duration::from_millis(300));
            assert!(trace.boxes.iter().all(|(lane, _)| *lane == LANES[1]));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_or_rejecting_one_open_read_drops_its_peer() {
        let session = SessionOptions::ordered();
        let stalled = Reply::Body(&[Step::Stall]);
        let (outcome, _, trace) = run([stalled, Reply::Rejected(403)], 1024, &session).await;
        assert!(matches!(
            outcome,
            Err(HttpFmp4ClientError::UnexpectedHttpStatus { status: 403 })
        ));
        assert_eq!(trace.closed, 1);
        let ((outcome, _, trace), ()) = tokio::join!(run([stalled; 2], 1024, &session), async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            session.cancellation.cancel();
        });
        assert!(matches!(
            outcome,
            Err(HttpFmp4ClientError::ClientUtils(
                ClientUtilsError::Cancelled
            ))
        ));
        assert_eq!(trace.closed, 2);
    }
}
