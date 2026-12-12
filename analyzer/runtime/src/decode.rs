use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use analyzer_app::{DecodeGen, DecodeSummary, SessionId};
use analyzer_core::{AnalysisSession, FrameId, SourceId};
use analyzer_decode::{ChannelView, DecodeState, HybridVideoDecoder, YuvHistogram};
use image::RgbaImage;

// Keep one worker available for the primary and one for the comparison tab.
// The queue coalesces seeks and channel changes to one pending request per open session.
const MAX_IN_FLIGHT: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeKey {
    pub session_id: SessionId,
    pub frame_id: FrameId,
    pub decode_gen: DecodeGen,
    pub channel: ChannelView,
}

#[derive(Clone)]
pub struct DecodedPicture {
    source: SourceId,
    decoded_for: DecodeKey,
    pub state: Arc<DecodeState>,
    pub histogram: Option<Arc<YuvHistogram>>,
}

pub struct RenderedPicture {
    pub key: DecodeKey,
    pub picture: DecodedPicture,
    /// Four byte lanes in BGRA order, ready for the GPUI sprite atlas.
    pub bgra: Option<RgbaImage>,
}

impl RenderedPicture {
    pub fn summary(&self) -> DecodeSummary {
        let frame = self.picture.state.frame();
        DecodeSummary {
            session_id: self.key.session_id,
            frame_id: self.key.frame_id,
            decode_gen: self.key.decode_gen,
            width: frame.map_or(0, |f| f.width),
            height: frame.map_or(0, |f| f.height),
            corrupted: !matches!(&*self.picture.state, DecodeState::Ready(_)),
            error: match &*self.picture.state {
                DecodeState::Undecodable { missing_prereq, .. } => Some(missing_prereq.clone()),
                _ => None,
            },
        }
    }
}

struct Request {
    key: DecodeKey,
    session: Arc<AnalysisSession>,
    cached: Option<DecodedPicture>,
}

pub struct DecodeJob {
    request: Request,
    decoder: HybridVideoDecoder,
    cancelled: Arc<AtomicBool>,
}

pub struct Completion {
    session_id: SessionId,
    decoder: HybridVideoDecoder,
    result: Option<RenderedPicture>,
}

impl DecodeJob {
    /// Runs on a background executor. No workspace or GUI locks are held during GOP replay.
    pub fn run(mut self) -> Completion {
        let Request {
            key,
            session,
            cached,
        } = self.request;
        let cancelled = || self.cancelled.load(Ordering::Relaxed);
        let result = (|| {
            if cancelled() {
                return None;
            }
            let picture = if let Some(picture) = cached {
                picture
            } else {
                let state = self
                    .decoder
                    .decode_cancellable(&session, key.frame_id, cancelled);
                if cancelled() {
                    return None;
                }
                let histogram = state.frame().map(|frame| Arc::new(frame.yuv_histogram()));
                DecodedPicture {
                    source: session.source_id,
                    decoded_for: key,
                    state: Arc::new(state),
                    histogram,
                }
            };
            if cancelled() {
                return None;
            }
            let bgra = picture.state.frame().and_then(|frame| {
                RgbaImage::from_raw(frame.width, frame.height, frame.to_bgra(key.channel))
            });
            Some(RenderedPicture { key, picture, bgra })
        })();
        Completion {
            session_id: key.session_id,
            decoder: self.decoder,
            result,
        }
    }
}

/// The scheduling side stays on the owning thread. Only a job, its cancellation
/// flag and the immutable session cross into the worker pool.
#[derive(Default)]
pub struct DecodeQueue {
    pending: VecDeque<Request>,
    running: HashMap<SessionId, (DecodeKey, Arc<AtomicBool>)>,
    idle: HashMap<SessionId, HybridVideoDecoder>,
}

impl DecodeQueue {
    pub fn enqueue(
        &mut self,
        key: DecodeKey,
        session: Arc<AnalysisSession>,
        cached: Option<DecodedPicture>,
    ) {
        self.pending.retain(|r| r.key.session_id != key.session_id);
        if let Some((_, flag)) = self.running.get(&key.session_id) {
            flag.store(true, Ordering::Relaxed);
        }
        // A channel switch can reuse the planes, but never a different source,
        // tab, seek generation or frame (including coincident frame numbers).
        let cached = cached.filter(|picture| {
            picture.source == session.source_id
                && picture.decoded_for.session_id == key.session_id
                && picture.decoded_for.decode_gen == key.decode_gen
                && picture.decoded_for.frame_id == key.frame_id
        });
        self.pending.push_back(Request {
            key,
            session,
            cached,
        });
    }

    pub fn next_job(&mut self, preferred: SessionId) -> Option<DecodeJob> {
        if self.running.len() >= MAX_IN_FLIGHT {
            return None;
        }
        let index = self
            .pending
            .iter()
            .enumerate()
            .filter(|(_, r)| !self.running.contains_key(&r.key.session_id))
            .min_by_key(|(_, r)| r.key.session_id != preferred)?
            .0;
        let request = self.pending.remove(index)?;
        let id = request.key.session_id;
        let cancelled = Arc::new(AtomicBool::new(false));
        self.running.insert(id, (request.key, cancelled.clone()));
        Some(DecodeJob {
            request,
            decoder: self.idle.remove(&id).unwrap_or_default(),
            cancelled,
        })
    }

    /// Recheck cancellation here too: the user may have moved while a worker's
    /// completion was waiting for the foreground executor.
    pub fn finish(&mut self, completion: Completion) -> Option<RenderedPicture> {
        let id = completion.session_id;
        let (_, flag) = self.running.remove(&id)?;
        if flag.load(Ordering::Relaxed) {
            return None;
        }
        self.idle.insert(id, completion.decoder);
        completion.result
    }

    pub fn retain(&mut self, mut current: impl FnMut(DecodeKey) -> bool) {
        self.pending.retain(|r| current(r.key));
        for (key, flag) in self.running.values() {
            if !current(*key) {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn close(&mut self, id: SessionId) {
        self.retain(|key| key.session_id != id);
        self.idle.remove(&id);
    }
}

impl Drop for DecodeQueue {
    fn drop(&mut self) {
        for (_, flag) in self.running.values() {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameKind;
    use analyzer_decode::build_decodable_demo_flv_bytes;

    fn fixture() -> (Arc<AnalysisSession>, DecodeKey) {
        let session =
            AnalysisSession::from_bytes("test.flv", build_decodable_demo_flv_bytes(), None)
                .unwrap();
        let frame_id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        (
            Arc::new(session),
            DecodeKey {
                session_id: SessionId(1),
                frame_id,
                decode_gen: DecodeGen(1),
                channel: ChannelView::Rgb,
            },
        )
    }

    #[test]
    fn stale_result_waiting_for_delivery_is_discarded_and_seeks_coalesce() {
        let (session, mut key) = fixture();
        let mut queue = DecodeQueue::default();
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        for generation in 2..=100 {
            key.decode_gen = DecodeGen(generation);
            queue.enqueue(key, session.clone(), None);
        }
        assert_eq!(queue.pending.len(), 1);
        assert!(queue.next_job(key.session_id).is_none());
        assert!(queue.finish(done).is_none());
        let done = queue.next_job(key.session_id).unwrap().run();
        let rendered = queue.finish(done).unwrap();
        assert_eq!(rendered.key, key);
        assert!(rendered.picture.histogram.is_some());
        assert!(rendered.bgra.is_some());
        key.channel = ChannelView::LumaY;
        queue.enqueue(key, session, Some(rendered.picture.clone()));
        let done = queue.next_job(key.session_id).unwrap().run();
        let gray = queue.finish(done).unwrap();
        assert!(Arc::ptr_eq(&rendered.picture.state, &gray.picture.state));
        assert_ne!(rendered.bgra, gray.bgra);
        queue.close(key.session_id);
        assert!(queue.idle.is_empty());
    }

    #[test]
    fn cached_planes_are_isolated_by_source_session_generation_and_frame() {
        let (session, key) = fixture();
        let mut queue = DecodeQueue::default();
        queue.enqueue(key, session.clone(), None);
        let done = queue.next_job(key.session_id).unwrap().run();
        let picture = queue.finish(done).unwrap().picture;
        let (other_source, _) = fixture();
        for (request, source) in [
            (key, other_source),
            (
                DecodeKey {
                    session_id: SessionId(2),
                    ..key
                },
                session.clone(),
            ),
            (
                DecodeKey {
                    decode_gen: DecodeGen(2),
                    ..key
                },
                session.clone(),
            ),
            (
                DecodeKey {
                    frame_id: FrameId(key.frame_id.0 + 1),
                    ..key
                },
                session.clone(),
            ),
        ] {
            queue.enqueue(request, source, Some(picture.clone()));
            let job = queue.next_job(request.session_id).unwrap();
            assert!(job.request.cached.is_none());
            queue.finish(job.run());
        }
    }

    #[test]
    fn global_limit_and_close_during_decode() {
        let (session, key) = fixture();
        let mut queue = DecodeQueue::default();
        for id in 1..=3 {
            queue.enqueue(
                DecodeKey {
                    session_id: SessionId(id),
                    ..key
                },
                session.clone(),
                None,
            );
        }
        let a = queue.next_job(SessionId(3)).unwrap();
        let b = queue.next_job(SessionId(2)).unwrap();
        assert!(queue.next_job(SessionId(1)).is_none());
        queue.close(SessionId(3));
        assert!(queue.finish(a.run()).is_none());
        assert_eq!(queue.finish(b.run()).unwrap().key.session_id, SessionId(2));
        assert!(queue.next_job(SessionId(1)).is_some());
    }
}
