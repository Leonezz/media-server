//! Decoding is demand-driven. One foreground picture or audio record is
//! retained. A pending selection is read back from the engine after all
//! navigation effects have been reduced, so a hidden view never decodes.
use std::thread::{self, JoinHandle};

use analyzer_app::{
    AnalysisView, AppEvent, SessionId, SessionState, StageDataKind, WorkspaceEngine,
};
use analyzer_core::SourceId;
use analyzer_playback::{ChannelView, Playback};
use analyzer_runtime::decode::{
    AnalyzedAudio, Completion, DecodeKey, DecodeMode, DecodeOutput, DecodeQueue, DecodedPicture,
};

use crate::Error;

#[derive(Clone, Copy)]
struct Request {
    key: DecodeKey,
    source: SourceId,
    revision: u64,
}

impl Request {
    fn wanted(tab: &SessionState) -> Option<Self> {
        let (mode, frame_id) = match (&tab.stage_data, tab.analysis_view) {
            (StageDataKind::Video { frame_id, .. }, AnalysisView::Video) => {
                (DecodeMode::Video(ChannelView::LumaY), *frame_id)
            }
            (StageDataKind::Audio { frame_id, .. }, AnalysisView::Audio) => {
                (DecodeMode::Audio(tab.decode_program), *frame_id)
            }
            _ => return None,
        };
        Some(Self {
            key: DecodeKey {
                action: tab.decode_action,
                session_id: tab.id,
                frame_id,
                decode_gen: tab.decode_gen,
                mode,
            },
            source: tab.session.source_id,
            revision: tab.session.revision,
        })
    }

    fn current(self, tab: &SessionState) -> bool {
        Self::wanted(tab).is_some_and(|next| {
            next.key == self.key
                && self.source == next.source
                && (self.revision == next.revision || tab.session.extends_revision(self.revision))
        })
    }
}

pub(super) struct Media {
    queue: DecodeQueue,
    session: Option<SessionId>,
    running: Option<(Request, JoinHandle<Completion>)>,
    ready: Option<(Request, Box<DecodeOutput>)>,
}

impl Media {
    pub fn new(playback: Playback) -> Self {
        Self {
            queue: DecodeQueue::new(playback),
            session: None,
            running: None,
            ready: None,
        }
    }

    pub fn busy(&self) -> bool {
        self.running.is_some()
    }

    pub fn picture(&self, tab: &SessionState) -> Option<&DecodedPicture> {
        let (request, output) = self.ready.as_ref()?;
        let DecodeOutput::Video(picture) = &**output else {
            return None;
        };
        request.current(tab).then_some(&picture.picture)
    }

    pub fn audio(&self, tab: &SessionState) -> Option<&AnalyzedAudio> {
        let (request, output) = self.ready.as_ref()?;
        let DecodeOutput::Audio(audio) = &**output else {
            return None;
        };
        request.current(tab).then_some(audio)
    }

    pub fn poll(&mut self, engine: &mut WorkspaceEngine) -> Result<bool, Error> {
        let tab = engine.try_active_tab();
        let session = tab.map(|t| t.id);
        let mut retired = false;
        if session != self.session {
            if let Some(old) = self.session {
                self.queue.close(old);
            }
            self.session = session;
        }
        if let Some((request, worker)) = &self.running {
            if !tab.is_some_and(|tab| request.current(tab)) {
                self.queue.retain(|_| false);
            }
            if !worker.is_finished() {
                return Ok(false);
            }
            let (request, worker) = self.running.take().expect("finished worker");
            retired = true;
            let completion = worker.join().map_err(|_| Error::Worker)?;
            if let Some(output) = self.queue.finish(completion)
                && tab.is_some_and(|tab| request.current(tab))
            {
                let event = match &output {
                    DecodeOutput::Video(picture) => AppEvent::FrameDecoded(picture.summary()),
                    DecodeOutput::Audio(audio) => AppEvent::AudioDecoded {
                        session_id: audio.key.session_id,
                        frame_id: audio.key.frame_id,
                        decode_gen: audio.key.decode_gen,
                    },
                };
                self.ready = Some((request, Box::new(output)));
                let effects = engine.apply_event(event);
                debug_assert!(
                    effects.is_empty(),
                    "decode completion has no follow-up effects"
                );
                return Ok(true);
            }
        }
        if self
            .ready
            .as_ref()
            .is_some_and(|(request, _)| tab.is_some_and(|tab| request.current(tab)))
        {
            return Ok(false);
        }
        retired |= self.ready.take().is_some();
        let Some(tab) = tab else { return Ok(retired) };
        let Some(request) = Request::wanted(tab) else {
            return Ok(retired);
        };
        self.queue.enqueue(request.key, tab.session.clone(), None);
        let job = self
            .queue
            .next_job(tab.id)
            .expect("one foreground request, no running worker");
        let thread = thread::Builder::new()
            .name("analyzer-decode".into())
            .spawn(move || job.run_analysis())
            .map_err(Error::StartWorker)?;
        self.running = Some((request, thread));
        Ok(true)
    }

    pub fn close(&mut self) -> Result<(), Error> {
        self.queue.retain(|_| false);
        if let Some((_, thread)) = self.running.take() {
            thread.join().map_err(|_| Error::Worker)?;
        }
        Ok(())
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        if self.close().is_err() {
            tracing::error!("decode worker panicked during teardown");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use analyzer_app::AppCommand;
    use analyzer_core::{EntityAnchor, FrameId};
    use analyzer_inputs::{Inputs, demo};

    use super::*;

    fn fixture() -> (Media, WorkspaceEngine) {
        let playback = analyzer_decode::playback();
        let session = Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let other = Inputs::from_bytes("other.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let (engine, _) = WorkspaceEngine::new(vec![
            ("first".into(), None, session),
            ("second".into(), None, other),
        ]);
        (Media::new(playback), engine.with_playback(playback))
    }

    fn open_audio(engine: &mut WorkspaceEngine) {
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Audio,
            anchor: EntityAnchor::Frame(FrameId(8)),
        });
    }

    fn settle(media: &mut Media, engine: &mut WorkspaceEngine) {
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            assert!(Instant::now() < until);
            media.poll(engine).unwrap();
            if !media.busy() {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn cancellation_retires_the_busy_state_without_publishing_to_a_hidden_view() {
        let (mut media, mut engine) = fixture();
        assert!(!media.poll(&mut engine).unwrap());
        open_audio(&mut engine);
        assert!(media.poll(&mut engine).unwrap());
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
        settle(&mut media, &mut engine);
        assert!(media.ready.is_none());
        assert!(media.audio(engine.active_tab()).is_none());
        assert!(!media.poll(&mut engine).unwrap());
    }

    #[test]
    fn another_tab_with_the_same_record_id_does_not_reuse_pcm_or_a_late_completion() {
        let (mut media, mut engine) = fixture();
        open_audio(&mut engine);
        let first = engine.active_tab().id;
        let second = engine.tabs.iter().find(|t| t.id != first).unwrap().id;
        assert!(media.poll(&mut engine).unwrap());
        engine.reduce(AppCommand::SwitchTab(second));
        open_audio(&mut engine);
        settle(&mut media, &mut engine);
        let audio = media.audio(engine.active_tab()).unwrap();
        assert_eq!(audio.key.session_id, second);
        assert!(audio.analysis.is_ok());
        assert!(!media.poll(&mut engine).unwrap());
        engine.reduce(AppCommand::SwitchTab(first));
        assert!(media.audio(engine.active_tab()).is_none());
        assert!(media.poll(&mut engine).unwrap());
        media.close().unwrap();
        assert!(!media.busy());
    }
}
