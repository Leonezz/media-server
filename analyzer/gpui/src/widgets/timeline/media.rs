use std::sync::Arc;

use super::{Timeline, TimelineLayout};
use crate::stores::engine_store::render_image;
use crate::stores::previews::Visible;
use analyzer_app::{TimelineDimension, TimelineItemCategory};
use analyzer_core::FrameId;
use analyzer_runtime::waveforms::{self, Envelope};
use gpui::{Context, RenderImage, Window};
use rust_i18n::t;

pub(super) type Audio = Visible<Envelope, 1024>;
pub(super) type Video = Visible<Arc<RenderImage>, 256>;
impl Audio {
    pub(super) fn hint(&self, id: FrameId) -> String {
        match self.cache.get(&id) {
            None => t!("timeline_analyzing").into(),
            Some(None) => t!("timeline_no_samples").into(),
            Some(Some(peaks)) => {
                if peaks.iter().any(Option::is_none) {
                    return t!("timeline_partial").into();
                }
                let peak = peaks.iter().flatten().copied().fold(0., f32::max);
                if peak == 0. {
                    t!("timeline_silent").into()
                } else {
                    t!("timeline_peak_value", peak = 20. * peak.log10() : {:.1}).into_owned()
                }
            }
        }
    }
}

impl Timeline {
    pub(super) fn request_media(
        &mut self,
        layout: &TimelineLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.services.engine.read(cx).active_tab();
        let mut audio = Vec::new();
        let mut pictures = Vec::new();
        for row in layout.viewport_rows(self.services.viewport.read(cx)) {
            let Some(item) = layout.item(tab, row) else {
                continue;
            };
            let Some(id) = item.frame_id else {
                continue;
            };
            match item.category {
                TimelineItemCategory::Audio
                    if tab.timeline_dimension == TimelineDimension::Frames =>
                {
                    audio.push(id)
                }
                TimelineItemCategory::Video => pictures.push(id),
                _ => {}
            }
        }
        // Packet fragmentation can repeat the same picture many times.
        pictures.sort_unstable();
        pictures.dedup();
        self.schedule_media(&audio, &pictures, window, cx);
    }

    pub(super) fn schedule_media(
        &mut self,
        audio: &[FrameId],
        pictures: &[FrameId],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = self.services.engine.read(cx).active_tab();
        let program = tab.audio_focus.program;
        if self.waveform_program != program {
            self.waveform_program = program;
            self.waveforms.invalidate();
        }
        let audio = self.waveforms.missing(tab, audio, drop);
        let session = tab.session.clone();
        let mut evicted = Vec::new();
        let video = self
            .pictures
            .missing(tab, pictures, |image| evicted.push(image));
        for image in evicted {
            cx.drop_image(image, Some(window));
        }
        if let Some(ids) = audio {
            let stop = self.waveforms.start(&ids);
            let session = session.clone();
            cx.spawn(async move |this, cx| {
                let results = cx
                    .background_executor()
                    .spawn(async move {
                        waveforms::measure(crate::playback(), &session, program, &ids, &stop)
                    })
                    .await;
                let _ = this.update(cx, |timeline, cx| {
                    timeline.waveforms.finish(results);
                    cx.notify();
                });
            })
            .detach();
        }
        if let Some(ids) = video {
            let stop = self.pictures.start(&ids);
            cx.spawn(async move |this, cx| {
                let results = cx
                    .background_executor()
                    .spawn(async move {
                        analyzer_runtime::thumbnails::build(
                            crate::playback(),
                            &session,
                            &ids,
                            &stop,
                        )
                    })
                    .await;
                let _ = this.update(cx, |timeline, cx| {
                    timeline.pictures.finish(
                        results
                            .into_iter()
                            .map(|(id, img)| (id, img.map(render_image))),
                    );
                    cx.notify();
                });
            })
            .detach();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::{SessionId, SessionState};
    use analyzer_inputs::demo;
    use std::sync::atomic::Ordering;
    #[test]
    fn cache_separates_missing_silent_and_cancelled_and_invalidates_on_source_change() {
        let fresh = || {
            SessionState::new(
                SessionId(1),
                "demo".into(),
                None,
                false,
                analyzer_inputs::Inputs::from_bytes("a.flv", demo::build_demo_flv_bytes(), None)
                    .unwrap(),
            )
            .0
        };
        let a = fresh();
        let mut audio = Audio::default();
        let ids = [FrameId(4), FrameId(6)];
        assert_eq!(audio.missing(&a, &ids, drop).unwrap(), ids);
        audio.cache.insert(ids[0], None);
        audio
            .cache
            .insert(ids[1], Some([Some(0.); waveforms::BINS]));
        assert!(audio.missing(&a, &ids, drop).is_none());
        assert!(audio.hint(ids[0]).contains("No decoded samples"));
        assert!(audio.hint(ids[1]).contains("Silence"));
        let mut partial = [Some(0.); waveforms::BINS];
        partial[0] = None;
        audio.cache.insert(ids[1], Some(partial));
        assert!(audio.hint(ids[1]).contains("Partial"));
        let stale = audio.start(&ids);
        audio.invalidate();
        assert!(stale.load(Ordering::Relaxed));
        assert!(audio.missing(&a, &ids, drop).is_none());
        audio.finish([(ids[0], Some([Some(1.); waveforms::BINS]))]);
        assert!(audio.cache.is_empty());
        assert_eq!(audio.missing(&a, &ids, drop).unwrap(), ids);
        let stop = audio.start(&ids);
        let b = fresh();
        assert!(audio.missing(&b, &ids, drop).is_none());
        assert!(stop.load(Ordering::Relaxed) && audio.cache.is_empty());
        audio.finish([]);
        assert_eq!(audio.missing(&b, &ids, drop).unwrap(), ids);
    }
}
