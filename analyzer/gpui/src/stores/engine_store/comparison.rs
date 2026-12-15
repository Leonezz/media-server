use super::*;

/// Exactly one auxiliary picture. A manual pin needs no prediction metadata
/// and remains valid while the current picture advances on the same track.
pub(super) struct FramePair {
    primary: DecodeKey,
    source: SourceId,
    revision: u64,
    pub(super) comparison: VideoComparison,
    target: FrameId,
    frame: Option<DisplayFrame>,
}

impl FramePair {
    fn current(&self, tab: &SessionState, channel: ChannelView) -> bool {
        self.primary.mode == DecodeMode::Video(channel)
            && match self.comparison {
                VideoComparison::Reference(_) => matches_target(tab, self.primary),
                VideoComparison::Pinned(_) => {
                    self.primary.session_id == tab.id
                        && tab.comparison_target(self.comparison) == Some(self.target)
                }
            }
            && self.source == tab.session.source_id
            && (self.revision == tab.session.revision
                || tab.session.extends_revision(self.revision))
    }

    fn key(&self) -> DecodeKey {
        DecodeKey {
            frame_id: self.target,
            ..self.primary
        }
    }
}

pub(crate) struct PairView<'a> {
    pub comparison: VideoComparison,
    pub target: FrameId,
    pub state: Option<&'a DecodeState>,
    pub image: Option<&'a Arc<RenderImage>>,
}

impl EngineStore {
    /// No selected pair, or the selected target with a pending/decoded preview.
    /// Repainting and moving the probe never schedule work.
    pub(crate) fn active_pair(&self) -> Option<PairView<'_>> {
        let pair = self.pair.as_ref()?;
        if self.engine.secondary_tab().is_some()
            || !pair.current(self.active_tab(), self.active_channel_view())
            || !matches!(self.active_decode_state(), Some(DecodeState::Ready(_)))
        {
            return None;
        }
        if matches!(pair.comparison, VideoComparison::Pinned(id) if Some(id) == self.active_tab().selection.selected_frame)
        {
            return None;
        }
        let frame = pair.frame.as_ref();
        Some(PairView {
            comparison: pair.comparison,
            target: pair.target,
            state: frame.map(|f| &*f.picture.state),
            image: frame.and_then(|f| f.image.as_ref()),
        })
    }

    pub fn compare_reference(&mut self, slot: ReferenceSlot, cx: &mut Context<Self>) {
        if matches!(self.active_decode_state(), Some(DecodeState::Ready(_))) {
            self.engine.reduce(AppCommand::SetVideoComparison(Some(
                VideoComparison::Reference(slot),
            )));
            self.reconcile_pair(cx);
            cx.notify();
        }
    }

    pub(super) fn take_pair(&mut self) -> Option<FramePair> {
        let pair = self.pair.take()?;
        self.pair_decode.close(pair.primary.session_id);
        Some(pair)
    }

    pub(super) fn pair_is_stale(&self) -> bool {
        self.pair.as_ref().is_some_and(|pair| {
            self.engine.secondary_tab().is_some()
                || !pair.current(self.active_tab(), self.active_channel_view())
        })
    }

    /// Back, switching tabs and delayed decodes can all change which target
    /// should be visible. Repaint and hover never enqueue a replay.
    pub(super) fn reconcile_pair(&mut self, cx: &mut Context<Self>) {
        let mode = self.active_tab().video_focus.comparison;
        if self.pair_is_stale() || (self.pair.is_some() && mode.is_none()) {
            self.release_pair(cx);
        }
        let Some(mode) = mode else { return };
        if self.engine.secondary_tab().is_some()
            || self
                .pair
                .as_ref()
                .is_some_and(|pair| pair.comparison == mode)
        {
            return;
        }
        // Don't keep a previous pin visible while the replacement is loading.
        let Some(primary) = self.frame_for(self.active_tab()) else {
            self.release_pair(cx);
            return;
        };
        if !matches!(&*primary.picture.state, DecodeState::Ready(_))
            || matches!(mode, VideoComparison::Pinned(id) if primary.key.frame_id == id)
            || self.active_tab().comparison_target(mode).is_none()
        {
            self.release_pair(cx);
            return;
        }
        self.request_pair(primary.key, mode, cx);
    }

    pub(super) fn release_pair(&mut self, cx: &mut Context<Self>) {
        if let Some(pair) = self.take_pair() {
            for image in pair.frame.into_iter().flat_map(DisplayFrame::images) {
                cx.drop_image(image, None);
            }
            cx.notify();
        }
    }

    pub(super) fn request_pair(
        &mut self,
        primary: DecodeKey,
        comparison: VideoComparison,
        cx: &mut Context<Self>,
    ) {
        for image in self
            .queue_pair(primary, comparison)
            .into_iter()
            .flat_map(DisplayFrame::images)
        {
            cx.drop_image(image, None);
        }
        self.start_pair(cx);
        cx.notify();
    }

    pub(super) fn queue_pair(
        &mut self,
        primary: DecodeKey,
        comparison: VideoComparison,
    ) -> Option<DisplayFrame> {
        if self.engine.secondary_tab().is_some() {
            return None;
        }
        let tab = self.engine.active_tab();
        let target = tab.comparison_target(comparison)?;
        let DecodeMode::Video(channel) = primary.mode else {
            return None;
        };
        if let Some(pair) = &mut self.pair
            && pair.current(tab, channel)
            && pair.target == target
        {
            pair.comparison = comparison;
            return None;
        }
        let pair = FramePair {
            primary,
            source: tab.session.source_id,
            revision: tab.session.revision,
            comparison,
            target,
            frame: None,
        };
        let old = self.pair.take().and_then(|pair| pair.frame);
        self.pair_decode.enqueue(
            pair.key(),
            tab.session.clone(),
            old.as_ref().map(|frame| frame.picture.clone()),
        );
        self.pair = Some(pair);
        old
    }

    fn start_pair(&mut self, cx: &mut Context<Self>) {
        let Some(job) = self.pair_decode.next_reference_job() else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let done = cx
                .background_executor()
                .spawn(async move { job.run() })
                .await;
            let _ = this.update(cx, |store, cx| {
                if let Some(DecodeOutput::Video(result)) = store.pair_decode.finish(done)
                    && store.publish_pair(result)
                {
                    cx.notify();
                }
                store.start_pair(cx);
            });
        })
        .detach();
    }

    pub(super) fn publish_pair(&mut self, result: RenderedPicture) -> bool {
        if self.engine.secondary_tab().is_some() {
            return false;
        }
        let channel = self.active_channel_view();
        let Some(pair) = &mut self.pair else {
            return false;
        };
        if pair.key() != result.key
            || !pair.current(self.engine.active_tab(), channel)
            || pair.frame.is_some()
        {
            return false;
        }
        // An auxiliary result must never acknowledge the primary decode or change selection.
        pair.frame = Some(DisplayFrame::new(result));
        true
    }
}
