//! MPEG-DASH complete and LL-DASH chunked transfer-encoding (CTE) segment streams.

use std::{
    collections::VecDeque,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use futures::{Stream, stream};
use tokio::sync::watch;
use tokio_util::bytes::Bytes;

use server_utils::auth::Grant;

use super::{
    errors::{CmafPackagerError, CmafPackagerResult},
    handle::{CmafPackagerHandle, sleep_until_optional},
    window::CmafCursor,
};

pub struct DashChunkedSegmentStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>>,
}

impl Stream for DashChunkedSegmentStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.inner.as_mut().poll_next(cx)
    }
}

pub enum DashSegmentStream {
    Complete(Bytes),
    Chunked(DashChunkedSegmentStream),
}

impl CmafPackagerHandle {
    pub async fn open_dash_segment(
        self: &Arc<Self>,
        msn: u64,
        grant: &Grant,
    ) -> CmafPackagerResult<DashSegmentStream> {
        if grant.is_expired() {
            return Err(CmafPackagerError::Forbidden);
        }
        self.touch();
        self.wait_ready(grant).await?;

        let mut watch_rx = self.subscribe_cursor();
        let wait_deadline = tokio::time::Instant::now().checked_add(self.config().block_timeout());
        let mut waited_rollover = false;
        let styp = loop {
            let _ = watch_rx.borrow_and_update();
            let styp = {
                let win = self.window().read().unwrap_or_else(|e| e.into_inner());
                if grant.is_expired() {
                    return Err(CmafPackagerError::Forbidden);
                }
                if let Some(bytes) = win.get_segment_bytes(msn) {
                    drop(win);
                    if waited_rollover {
                        self.touch();
                    }
                    return Ok(DashSegmentStream::Complete(bytes));
                }
                let c = win.cursor;
                if c.failed {
                    return Err(self.terminal_or_default());
                }
                if c.ended
                    || c.closed
                    || msn < c.current_msn
                    || msn > c.current_msn.saturating_add(1)
                {
                    return Err(CmafPackagerError::NotFound);
                }
                (msn == c.current_msn).then(|| win.styp_bytes.clone())
            };
            if let Some(styp) = styp {
                break styp;
            }

            waited_rollover = true;
            tokio::select! {
                biased;
                _ = grant.expired() => return Err(CmafPackagerError::Forbidden),
                _ = sleep_until_optional(wait_deadline) => return Err(CmafPackagerError::BlockTimeout),
                changed = watch_rx.changed() => {
                    if changed.is_err() {
                        return Err(CmafPackagerError::NotFound);
                    }
                }
            }
        };

        if waited_rollover {
            self.touch();
        }
        let chunk_deadline = tokio::time::Instant::now().checked_add(self.config().block_timeout());

        struct ChunkedState {
            handle: Arc<CmafPackagerHandle>,
            watch_rx: watch::Receiver<CmafCursor>,
            grant: Grant,
            msn: u64,
            next_part_idx: u32,
            styp: Option<Bytes>,
            pending: VecDeque<Bytes>,
            deadline: Option<tokio::time::Instant>,
            done: bool,
        }

        let state = ChunkedState {
            handle: Arc::clone(self),
            watch_rx,
            grant: grant.clone(),
            msn,
            next_part_idx: 0,
            styp: (!styp.is_empty()).then_some(styp),
            pending: VecDeque::new(),
            deadline: chunk_deadline,
            done: false,
        };

        let chunk_stream = stream::unfold(state, |mut st| async move {
            if st.done {
                return None;
            }
            if st.grant.is_expired() {
                st.done = true;
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "playback grant expired",
                    )),
                    st,
                ));
            }
            if let Some(head) = st.styp.take() {
                return Some((Ok(head), st));
            }
            if let Some(chunk) = st.pending.pop_front() {
                return Some((Ok(chunk), st));
            }

            loop {
                let _ = st.watch_rx.borrow_and_update();
                let (cursor, finalized_parts) = {
                    let win = st.handle.window().read().unwrap_or_else(|e| e.into_inner());
                    while let Some(chunk) = win.get_part_raw_moof_mdat(st.msn, st.next_part_idx) {
                        st.pending.push_back(chunk);
                        st.next_part_idx += 1;
                    }
                    (win.cursor, win.finalized_part_count(st.msn))
                };

                if let Some(chunk) = st.pending.pop_front() {
                    st.handle.touch();
                    st.deadline =
                        tokio::time::Instant::now().checked_add(st.handle.config().block_timeout());
                    return Some((Ok(chunk), st));
                }

                if cursor.failed {
                    st.done = true;
                    return Some((Err(std::io::Error::other("CMAF packager failed")), st));
                }
                if cursor.current_msn > st.msn || cursor.ended || cursor.closed {
                    st.done = true;
                    if finalized_parts == Some(st.next_part_idx) && st.next_part_idx > 0 {
                        return None;
                    }
                    return Some((
                        Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "DASH CTE client lagged behind CMAF part window",
                        )),
                        st,
                    ));
                }

                tokio::select! {
                    biased;
                    _ = st.grant.expired() => {
                        st.done = true;
                        return Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::PermissionDenied,
                                "playback grant expired",
                            )),
                            st,
                        ));
                    }
                    _ = sleep_until_optional(st.deadline) => {
                        st.done = true;
                        return Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "DASH CTE segment timed out",
                            )),
                            st,
                        ));
                    }
                    changed = st.watch_rx.changed() => {
                        if changed.is_err() {
                            st.done = true;
                            return Some((
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::BrokenPipe,
                                    "CMAF packager channel closed",
                                )),
                                st,
                            ));
                        }
                    }
                }
            }
        });

        Ok(DashSegmentStream::Chunked(DashChunkedSegmentStream {
            inner: Box::pin(chunk_stream),
        }))
    }
}
