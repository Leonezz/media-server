//! Optional reconstruction evidence belongs to the selected frame. Providers
//! supply the time intervals, labels and units. The UI never infers their
//! meaning from a codec name or an FFT bin.
use std::{collections::BTreeMap, ops::Range, sync::Arc};

use analyzer_app::{AnalysisView, AppCommand, AudioScope, StageDataKind};
use analyzer_core::{FrameId, SourceId};
use analyzer_playback::{
    AudioAnalysis, AudioOrigin, AudioProbe, AudioSampleCode, AudioSynthesis, AudioWindow,
    AudioWindowKind, IntegerSample,
};
use gpui::{
    App, Div, ElementId, InteractiveElement, IntoElement, ParentElement, RenderOnce,
    StatefulInteractiveElement as _, Styled, Window, div, prelude::FluentBuilder as _,
};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use rust_i18n::t;

use super::series::SeriesChart;
use crate::{
    components::{
        action, choice,
        data::action_row,
        heading, readout,
        slots::{StageSlotContribution, stage_shell::StageSlotLocation},
    },
    design::{colors, layout::InspectorLayout, metrics},
    presenters::{contributor::StageContributor, registry::StageRenderContext},
    stores::AppServices,
    widgets::inspector::{disclosure, facts, group, note, stack},
};

pub(crate) struct AudioEvidenceContributor;

struct Evidence {
    source: SourceId,
    frame: FrameId,
    probe: Arc<AudioProbe>,
    channel: usize,
    visible: Vec<usize>,
    selected: Vec<usize>,
    sample_codes: BTreeMap<usize, AudioSampleCode>,
    partial: bool,
    synthesis: Option<AudioSynthesis>,
    window: Option<AudioWindow<f64>>,
    integer: Option<IntegerSample>,
    sample: Option<usize>,
    ranges: Vec<Range<usize>>,
    samples: usize,
}

impl Evidence {
    fn new(
        source: SourceId,
        frame: FrameId,
        analysis: &AudioAnalysis,
        channel: usize,
        sample: Option<usize>,
    ) -> Option<Self> {
        let probe = analysis.probe.as_ref()?.clone();
        let count = analysis.samples_per_channel;
        if count == 0
            || sample.is_some_and(|n| n >= count)
            || channel >= analysis.layout.len()
            || analysis.layout.len() != analysis.channels.len()
        {
            return None;
        }
        // Multiple channels and coupling can describe the very same interval.
        // Give the time axis one stop per interval, preserving all details below.
        let limit = probe.regions.len().max(1);
        let mut page = analysis.region_page(Some(channel), None, 0, limit);
        let visible = std::mem::take(&mut page.indices);
        let mut ranges: Vec<_> = visible
            .iter()
            .map(|&i| probe.regions[i].samples.clone())
            .collect();
        if probe.regions.is_empty()
            && probe.fields.is_empty()
            && physical_sources(&probe.sources).next().is_none()
        {
            return None;
        }
        ranges.sort_unstable_by_key(|r| (r.start, r.end));
        ranges.dedup();
        if sample.is_some() {
            page = analysis.region_page(Some(channel), sample, 0, limit);
        } else {
            page.indices = visible
                .iter()
                .copied()
                .filter(|&i| ranges.first() == Some(&probe.regions[i].samples))
                .collect();
        }
        Some(Self {
            integer: sample.and_then(|i| analysis.integer_sample(channel, i)),
            channel,
            visible,
            selected: page.indices,
            sample_codes: page.sample_codes,
            partial: page.partial,
            synthesis: page.synthesis,
            window: page.window,
            source,
            frame,
            probe,
            sample,
            ranges,
            samples: count,
        })
    }

    fn active(services: &AppServices, cx: &App) -> Option<Self> {
        let store = services.engine.read(cx);
        let tab = store.engine.try_active_tab()?;
        let StageDataKind::Audio { frame_id, .. } = tab.stage_data else {
            return None;
        };
        if tab.analysis_view != AnalysisView::Audio
            || tab.media_gap()
            || store.engine.secondary_tab().is_some()
        {
            return None;
        }
        let analysis = store.active_audio_analysis()?.ok()?;
        let sample = match tab.audio_focus.scope {
            AudioScope::Frame => tab.audio_focus.frame_sample(analysis.samples_per_channel),
            AudioScope::Context => {
                let plot = services.audio_context.read(cx).visible_plot(cx);
                if plot.is_some_and(|p| p.gap_selection().is_some()) {
                    return None;
                }
                match plot.and_then(|p| p.probe.map(|(at, _)| (&p.data, at))) {
                    Some((data, at)) => {
                        Some(super::context::local_sample(data, frame_id, at, analysis)?)
                    }
                    None => None,
                }
            }
        };
        let channel = super::frame::channel_index(services, tab, analysis, cx);
        Self::new(tab.session.source_id, frame_id, analysis, channel, sample)
    }

    /// An unpinned frame previews its first time unit. Never substitute a
    /// neighboring region for a selected sample that lacks evidence.
    fn matches(&self, range: &Range<usize>) -> bool {
        self.selected
            .iter()
            .any(|&i| &self.probe.regions[i].samples == range)
    }

    fn empty_message(&self) -> Option<String> {
        if !self.selected.is_empty() {
            None
        } else if self.sample.is_some() {
            Some(t!("audio_no_region").into_owned())
        } else if !self.probe.regions.is_empty() {
            Some(t!("audio_no_channel_region").into_owned())
        } else {
            None
        }
    }

    // Projection can route hundreds of regions to one time unit. Keep
    // the accessible name short; the picker still exposes every region.
    fn unit_labels(&self, range: &Range<usize>) -> String {
        const MAX_LABELS: usize = 4;
        let mut labels = self
            .visible
            .iter()
            .map(|&i| &self.probe.regions[i])
            .filter(|r| &r.samples == range)
            .map(|r| r.label.as_str());
        let prefix = labels
            .by_ref()
            .take(MAX_LABELS)
            .collect::<Vec<_>>()
            .join(" · ");
        match labels.count() {
            0 => prefix,
            more => format!("{prefix} … (+{more})"),
        }
    }

    fn same_selection(&self, other: &Self) -> bool {
        self.source == other.source
            && self.frame == other.frame
            && self.channel == other.channel
            && self.sample == other.sample
            && Arc::ptr_eq(&self.probe, &other.probe)
    }

    fn is_current(&self, services: &AppServices, cx: &App) -> bool {
        Self::active(services, cx).is_some_and(|active| self.same_selection(&active))
    }

    fn strip(self: &Arc<Self>, services: &AppServices) -> impl gpui::IntoElement + use<> {
        let title = t!("audio_evidence_axis", title = self.probe.title).into_owned();
        let mut row = div()
            .id("audio-time-units")
            .w_full()
            .flex_none()
            .overflow_x_scroll()
            .flex()
            .items_center()
            .whitespace_nowrap()
            .gap_1()
            .px_2()
            .py_1()
            .border_t_1()
            .border_color(colors::border())
            .bg(colors::bg_panel())
            .text_size(metrics().small)
            .text_color(colors::text_secondary())
            .child(
                readout("audio-evidence-title", title.clone())
                    .flex_none()
                    .child(title),
            );
        for (i, range) in self.ranges.iter().enumerate() {
            let start = range.start;
            let last = range.end - 1;
            let svc = services.clone();
            let evidence = self.clone();
            let labels = self.unit_labels(range);
            let caption = format!(
                "{labels} · {}",
                t!("audio_jump_samples", first = start, last = last)
            );
            row = row.child(
                choice(("audio-unit", i), self.matches(range))
                    .label(format!("{start}–{last}"))
                    .tooltip(caption.clone())
                    .accessibility_label(caption)
                    .on_click(move |_, w, cx| {
                        if !evidence.is_current(&svc, cx) {
                            return;
                        }
                        svc.dispatch(AppCommand::SetAudioScope(AudioScope::Frame), Some(w), cx);
                        svc.dispatch(
                            AppCommand::SetAudioPlot(analyzer_app::AudioPlot::Waveform),
                            Some(w),
                            cx,
                        );
                        svc.dispatch(AppCommand::SetAudioSample(Some(start)), Some(w), cx);
                    }),
            );
        }
        row.when_some(self.sample, |el, n| {
            el.child(t!("audio_sample_n", sample = n).into_owned())
        })
    }

    fn source_actions(self: &Arc<Self>, services: &AppServices, sources: &[AudioOrigin]) -> Div {
        let mut list = div().flex_none().flex().flex_col().w_full();
        // Fragment order is meaningful. Adjacent physical addresses can also
        // have different owners, so keep each source as an independent action.
        let count = physical_sources(sources).count();
        for (index, src) in physical_sources(sources).enumerate() {
            let mut caption = t!(
                "audio_origin",
                frame = src.frame_id.0,
                start = src.bits.start,
                end = src.bits.end
            )
            .into_owned();
            if count > 1 {
                caption = format!("{}/{} · {caption}", index + 1, count);
            }
            let svc = services.clone();
            let evidence = self.clone();
            list = list.child(
                action_row(("audio-source", index), caption.clone())
                    .py_1()
                    .px_0()
                    .justify_start()
                    .text_size(metrics().small)
                    .text_color(colors::accent())
                    .child(
                        gpui_kit::component::Icon::new(gpui::assets::IconName::ArrowUpRight)
                            .size(metrics().small),
                    )
                    .child(div().min_w_0().flex_1().child(caption))
                    .on_click(move |_, w, cx| {
                        if evidence.is_current(&svc, cx) {
                            svc.dispatch(AppCommand::RevealAudioSource(src.clone()), Some(w), cx);
                        }
                    }),
            );
        }
        list
    }

    fn sources(self: &Arc<Self>, services: &AppServices, group: SourceGroup) -> Div {
        let rows = SourceRows {
            evidence: self.clone(),
            services: services.clone(),
            group,
        };
        match rows.group.folded_count(&self.probe) {
            Some(count) => stack().child(disclosure(
                rows.group.id(),
                t!("audio_source_ranges"),
                count.to_string(),
                rows,
            )),
            None => stack().child(rows),
        }
    }

    fn details(self: &Arc<Self>, services: &AppServices, layout: InspectorLayout) -> Div {
        let mut panel = stack();
        let mut summary = stack().child(heading(self.probe.title));
        // Use a proportional strip only for disjoint ranges. Shared and
        // overlapping channel evidence remains listed under its own name.
        if self.ranges.len() > 1
            && self
                .ranges
                .windows(2)
                .all(|pair| pair[0].end <= pair[1].start)
        {
            let mut strip = div()
                .relative()
                .w_full()
                .h(metrics().small)
                .bg(colors::bg_canvas());
            for range in &self.ranges {
                let ink = if self.matches(range) {
                    colors::accent()
                } else {
                    colors::border_bright()
                };
                strip = strip.child(
                    div()
                        .absolute()
                        .h_full()
                        .left(gpui::relative(range.start as f32 / self.samples as f32))
                        .w(gpui::relative(range.len() as f32 / self.samples as f32))
                        .border_r_1()
                        .border_color(colors::bg_panel())
                        .bg(ink),
                );
            }
            summary = summary.child(strip);
        }
        if let Some(pcm) = self.integer {
            summary = summary.child(note(t!(
                "audio_integer_pcm",
                value = pcm.value,
                bits = pcm.bits_per_sample,
                index = pcm.native_index
            )));
        }
        if let Some(message) = self.empty_message() {
            summary = summary.child(note(message));
        }
        if self.partial {
            summary = summary.child(note(t!("audio_partial_attribution")));
        }
        if let Some(synthesis) = self.synthesis {
            summary = summary
                .child(note(synthesis.transform))
                .child(note(synthesis.history));
        }
        if let Some(window) = &self.window {
            use super::waveform::pcm_level;
            let value = pcm_level(window.current.value);
            let current = match window.kind {
                AudioWindowKind::OverlapAdd => t!("audio_window_current", value = value),
                AudioWindowKind::TimeScaling => t!("audio_window_original", value = value),
            };
            summary = summary.child(
                stack()
                    .id("audio-window-current")
                    .child(note(current.into_owned()))
                    .child(self.sources(
                        services,
                        SourceGroup::Current(window.current.sources.clone()),
                    )),
            );
            summary = match &window.previous {
                Some(term) => {
                    let value = pcm_level(term.value);
                    let previous = match window.kind {
                        AudioWindowKind::OverlapAdd => t!("audio_window_previous", value = value),
                        AudioWindowKind::TimeScaling => t!("audio_window_delayed", value = value),
                    };
                    summary.child(
                        stack()
                            .id("audio-window-previous")
                            .child(note(previous.into_owned()))
                            .child(
                                self.sources(services, SourceGroup::Previous(term.sources.clone())),
                            ),
                    )
                }
                None => summary.child(note(t!("audio_window_reset"))),
            };
        }
        panel = panel.child(summary);
        let (summaries, measured) = self.regions();
        let has_region = !summaries.is_empty() || !measured.is_empty();
        for i in summaries {
            panel = panel.child(self.region(services, i, layout, false));
        }
        if !measured.is_empty() {
            panel = panel.child(RegionPicker {
                evidence: self.clone(),
                services: services.clone(),
                measured,
                layout,
            });
        }
        // The region explains the selected sample. Whole-frame metadata
        // remains accessible without pushing the matching block off screen.
        if !self.probe.fields.is_empty() || physical_sources(&self.probe.sources).next().is_some() {
            let frame = stack()
                .when(!self.probe.fields.is_empty(), |el| {
                    el.child(facts(layout, self.probe.fields.iter().cloned()))
                })
                .child(self.sources(services, SourceGroup::Frame));
            if has_region {
                panel = panel.child(disclosure(
                    "audio-frame-fields",
                    t!("inspector_frame_fields"),
                    format!("#{}", self.frame.0),
                    frame,
                ));
            } else {
                panel = panel.child(frame);
            }
        }
        panel
    }

    // Fields and source fragments that describe the whole time unit remain
    // visible when inspecting an individual channel or a shared spectrum.
    fn regions(&self) -> (Vec<usize>, Vec<usize>) {
        // A projection matrix can route hundreds of summaries to one output.
        // Keep all of them addressable through the existing region selector.
        const MAX_INLINE_SUMMARIES: usize = 16;
        let (summaries, measured): (Vec<_>, Vec<_>) = self
            .selected
            .iter()
            .copied()
            .partition(|&i| self.probe.regions[i].series.is_empty());
        if summaries.len() > MAX_INLINE_SUMMARIES {
            (Vec::new(), self.selected.clone())
        } else {
            (summaries, measured)
        }
    }

    fn region(
        self: &Arc<Self>,
        services: &AppServices,
        i: usize,
        layout: InspectorLayout,
        picker: bool,
    ) -> gpui::Stateful<Div> {
        let region = &self.probe.regions[i];
        let mut section = stack()
            .pt_2()
            .border_t_1()
            .border_color(colors::border())
            .id(("audio-region", i))
            .when(!picker, |el| el.child(heading(region.label.clone())))
            .child(note(
                t!(
                    "audio_region_samples",
                    first = region.samples.start,
                    last = region.samples.end - 1
                )
                .into_owned(),
            ));
        if let Some(scope) = region.channels.scope_label() {
            section = section.child(note(scope));
        }
        if !region.fields.is_empty() {
            section = section.child(facts(layout, region.fields.iter().cloned()));
        }
        if let Some(code) = self.sample_codes.get(&i) {
            section = section
                .child(note(code.label()))
                .child(self.sources(services, SourceGroup::Sample(i, code.sources.clone())))
                .child(note(region.label.clone()));
        }
        section.child(self.sources(services, SourceGroup::Region(i)))
    }
}

/// Retain window slices or an index into the immutable probe. A collapsed
/// section never copies a reservoir or builds a navigation action per fragment.
enum SourceGroup {
    Current(Arc<[AudioOrigin]>),
    Previous(Arc<[AudioOrigin]>),
    Sample(usize, Arc<[AudioOrigin]>),
    Region(usize),
    Frame,
}

impl SourceGroup {
    fn id(&self) -> ElementId {
        match self {
            Self::Current(_) => "audio-current-sources".into(),
            Self::Previous(_) => "audio-history-sources".into(),
            Self::Sample(i, _) => ("audio-sample-sources", *i).into(),
            Self::Region(i) => ("audio-region-sources", *i).into(),
            Self::Frame => "audio-frame-sources".into(),
        }
    }

    fn origins<'a>(&'a self, probe: &'a AudioProbe) -> &'a [AudioOrigin] {
        match self {
            Self::Current(origins) | Self::Previous(origins) | Self::Sample(_, origins) => origins,
            Self::Region(i) => &probe.regions[*i].sources,
            Self::Frame => &probe.sources,
        }
    }

    fn folded_count(&self, probe: &AudioProbe) -> Option<usize> {
        const MAX_INLINE: usize = 8;
        let count = physical_sources(self.origins(probe)).count();
        (count > MAX_INLINE).then_some(count)
    }
}

#[derive(IntoElement)]
struct SourceRows {
    evidence: Arc<Evidence>,
    services: AppServices,
    group: SourceGroup,
}

impl RenderOnce for SourceRows {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.evidence
            .source_actions(&self.services, self.group.origins(&self.evidence.probe))
            .id(self.group.id())
    }
}

/// The active interval can have many simultaneous measurements. Select one
/// spectrum at a time without changing solo playback or the time cursor.
#[derive(IntoElement)]
struct RegionPicker {
    evidence: Arc<Evidence>,
    services: AppServices,
    measured: Vec<usize>,
    layout: InspectorLayout,
}

impl RenderOnce for RegionPicker {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let first = self.measured[0];
        let key = format!(
            "audio-region-{:p}-{}-{first}",
            Arc::as_ptr(&self.evidence.probe),
            self.evidence.channel
        );
        let selected = window.use_keyed_state(key, cx, |_, _| first);
        let current = *selected.read(cx);
        let current = if self.measured.contains(&current) {
            current
        } else {
            first
        };
        let mut panel = div().w_full().flex_none().flex().flex_col();
        let picker = self.measured.len() > 1;
        if picker {
            let labels = self
                .measured
                .into_iter()
                .map(|i| (i, self.evidence.probe.regions[i].label.clone()))
                .collect::<Vec<_>>();
            let title = self.evidence.probe.regions[current].label.clone();
            let options = action("audio-measurement")
                .max_w_full()
                .label(title.clone())
                .dropdown_caret(true)
                .accessibility_label(t!("audio_region_show", name = title).into_owned())
                .dropdown_menu_with_anchor(gpui::Anchor::TopLeft, move |mut menu, _, _| {
                    for (i, label) in labels.iter().cloned() {
                        let state = selected.clone();
                        menu = menu.item(PopupMenuItem::new(label).checked(current == i).on_click(
                            move |_, _, cx| {
                                state.update(cx, |v, cx| {
                                    *v = i;
                                    cx.notify()
                                })
                            },
                        ));
                    }
                    menu
                });
            panel = panel.child(div().w_full().py_1().child(options));
        }
        let charts =
            SeriesChart::for_region(&self.evidence.probe, current, self.layout, window, cx);
        panel.child(
            self.evidence
                .region(&self.services, current, self.layout, picker)
                .children(charts),
        )
    }
}

fn physical_sources(sources: &[AudioOrigin]) -> impl Iterator<Item = AudioOrigin> + '_ {
    sources
        .iter()
        .filter(|source| !source.bits.is_empty())
        .cloned()
}

impl StageContributor for AudioEvidenceContributor {
    fn id(&self) -> &'static str {
        "audio.evidence"
    }

    fn contribute(
        &self,
        ctx: &StageRenderContext<'_>,
        _: &mut Window,
        cx: &mut App,
    ) -> Vec<StageSlotContribution> {
        if !matches!(ctx.stage, StageDataKind::Audio { .. }) {
            return Vec::new();
        }
        let Some(evidence) = Evidence::active(ctx.services, cx) else {
            return Vec::new();
        };
        // Frame-level metadata remains in Inspector. Only time-indexed
        // evidence needs a row of sample navigation controls on the stage.
        if evidence.ranges.is_empty() {
            return Vec::new();
        }
        vec![StageSlotContribution::new(
            StageSlotLocation::Footer,
            Arc::new(evidence).strip(ctx.services),
        )]
    }

    fn inspect(
        &self,
        ctx: &StageRenderContext<'_>,
        layout: InspectorLayout,
        cx: &App,
    ) -> Option<gpui::AnyElement> {
        let StageDataKind::Audio { .. } = ctx.stage else {
            return None;
        };
        let evidence = Arc::new(Evidence::active(ctx.services, cx)?);
        let summary = evidence
            .ranges
            .iter()
            .find(|range| evidence.matches(range))
            .map_or_else(
                || evidence.probe.title.to_string(),
                |r| t!("audio_region_samples", first = r.start, last = r.end - 1).into_owned(),
            );
        Some(
            group()
                .child(disclosure(
                    "audio-coded-source",
                    t!("inspector_encoded"),
                    summary,
                    evidence.details(ctx.services, layout),
                ))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_playback::{AudioRegion, ChannelLayout, DecodedAudioChunk};

    fn frame() -> AudioAnalysis {
        let region = |label: &str, samples| AudioRegion {
            sample_codes: None,
            channels: analyzer_playback::AudioChannels::Global,
            label: label.into(),
            samples,
            fields: Vec::new(),
            sources: Vec::new(),
            series: Vec::new(),
        };
        DecodedAudioChunk {
            gaps: Vec::new(),
            sample_rate: 48_000,
            layout: ChannelLayout::stereo(),
            samples: vec![0.; 2 * 1152],
            probe: Some(Arc::new(AudioProbe {
                integer_pcm: None,
                title: "Time measurements",
                truncated: false,
                synthesis: None,
                windows: Vec::new(),
                fields: Vec::new(),
                regions: vec![
                    region("second", 576..1152),
                    region("left", 0..576),
                    region("right", 0..576),
                    region("empty", 400..400),
                    region("invalid", 575..1153),
                ],
                sources: Vec::new(),
            })),
        }
        .analysis()
    }

    #[test]
    fn alac_keeps_the_frame_and_both_selected_code_ranges_in_the_same_record() {
        use analyzer_core::FrameKind;
        use analyzer_inputs::Inputs;
        use analyzer_playback::AudioDecoder;
        let bytes = include_bytes!("../../../../decode/tests/alac-stereo-24.m4a").as_slice();
        let s = Inputs::from_bytes("alac.m4a", bytes.into(), None).unwrap();
        let frame = s
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap();
        let id = frame.id;
        let a = crate::playback()
            .audio()
            .decode_audio(&s, id)
            .unwrap()
            .analysis();
        let plain = Evidence::new(s.source_id, id, &a, 0, None).unwrap();
        let sources = SourceGroup::Frame.origins(&plain.probe);
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].frame_id, id);
        assert_eq!(sources[0].bits.start, frame.payload_range.start as u64 * 8);
        let selected = Evidence::new(s.source_id, id, &a, 0, Some(4095)).unwrap();
        assert_eq!(
            selected.integer,
            Some(IntegerSample {
                value: 6_143_047,
                bits_per_sample: 24,
                native_index: 4095
            })
        );
        assert_eq!(selected.selected, [0, 1, 3]);
        for (index, bits) in [(1, 71_143..71_151), (3, 83_787..83_793)] {
            let group = SourceGroup::Sample(index, selected.sample_codes[&index].sources.clone());
            let input = group.origins(&selected.probe);
            assert_eq!(input.len(), 1);
            assert_eq!(input[0].bits, bits);
            assert!(sources[0].covers(&input[0]));
        }
    }

    #[test]
    fn flac_selection_keeps_the_integer_value_and_physical_source_channel() {
        use analyzer_core::FrameKind;
        use analyzer_inputs::Inputs;
        use analyzer_playback::AudioDecoder;

        let bytes = include_bytes!("../../../../decode/tests/flac-stereo-24.mp4").as_slice();
        let s = Inputs::from_bytes("stereo.mp4", bytes.into(), None).unwrap();
        let id = s
            .frames
            .iter()
            .rfind(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        let a = crate::playback()
            .audio()
            .decode_audio(&s, id)
            .unwrap()
            .analysis();
        for (channel, value, indices) in [(0, 7_000_450, vec![0]), (1, -7_050_449, vec![0, 1])] {
            let e = Evidence::new(s.source_id, id, &a, channel, Some(22)).unwrap();
            assert_eq!(
                e.integer,
                Some(IntegerSample {
                    value,
                    native_index: 150,
                    bits_per_sample: 24
                })
            );
            assert_eq!(e.selected, indices);
            assert_eq!(e.sample_codes.len(), indices.len());
            for &i in &indices {
                let code = &e.sample_codes[&i];
                assert_eq!(code.kind, analyzer_playback::AudioSampleKind::Verbatim);
                assert_eq!(code.samples, 22..23);
                let input = SourceGroup::Sample(i, code.sources.clone());
                let parent = SourceGroup::Region(i);
                assert_ne!(input.id(), parent.id());
                let parts = input.origins(&e.probe);
                assert_eq!(parts[0].frame_id, id);
                assert_eq!(parts[0].bits, [11_432..11_456, 12_014..12_039][i]);
                assert!(parent.origins(&e.probe)[0].covers(&parts[0]));
            }
            assert!(e.partial);
        }
        let frame = Evidence::new(s.source_id, id, &a, 0, None).unwrap();
        assert!(frame.integer.is_none());
        assert!(frame.sample_codes.is_empty());
    }

    #[test]
    fn switching_to_a_shorter_frame_keeps_its_evidence_without_the_old_cursor() {
        let focus = analyzer_app::AudioFocus {
            scope: AudioScope::Frame,
            sample: Some(1_200),
            ..Default::default()
        };
        let analysis = frame();
        let selected = focus.frame_sample(analysis.samples_per_channel);
        let evidence =
            Evidence::new(SourceId::allocate(), FrameId(4), &analysis, 0, selected).unwrap();
        assert_eq!(evidence.sample, None);
        assert!(evidence.matches(&(0..576)));
        assert_eq!(focus.frame_sample(1_920), Some(1_200));
    }

    #[test]
    fn time_units_group_channels_without_losing_overlaps_and_obey_half_open_boundaries() {
        let analysis = frame();
        for (sample, names) in [
            (None, vec!["left", "right"]),
            (Some(575), vec!["left", "right"]),
            (Some(576), vec!["second"]),
            (Some(1151), vec!["second"]),
        ] {
            let evidence =
                Evidence::new(SourceId::allocate(), FrameId(3), &analysis, 0, sample).unwrap();
            assert_eq!(evidence.ranges, [0..576, 576..1152]);
            let labels = evidence
                .probe
                .regions
                .iter()
                .filter(|r| evidence.matches(&r.samples))
                .map(|r| r.label.as_str())
                .collect::<Vec<_>>();
            assert_eq!(labels, names);
        }
    }

    #[test]
    fn switching_output_invalidates_source_actions_and_keeps_shared_rows() {
        use analyzer_playback::{AudioChannels, AudioSharing};
        let mut analysis = frame();
        let probe = Arc::make_mut(analysis.probe.as_mut().unwrap());
        let mut shared = probe.regions[1].clone();
        shared.channels = AudioChannels::routed([0, 1], AudioSharing::MidSide);
        probe.regions.truncate(3);
        probe.regions[1].channels = AudioChannels::Output(0);
        probe.regions[2].channels = AudioChannels::Output(1);
        probe.regions.push(shared);
        let source = SourceId::allocate();
        let left = Evidence::new(source, FrameId(4), &analysis, 0, Some(115)).unwrap();
        let right = Evidence::new(source, FrameId(4), &analysis, 1, Some(115)).unwrap();
        assert_eq!(left.regions().0, [1, 3]);
        assert_eq!(right.regions().0, [2, 3]);
        assert!(!left.same_selection(&right));
        assert!(!right.visible.contains(&1));
        assert!(Evidence::new(source, FrameId(4), &analysis, 2, Some(115)).is_none());
        analysis.gaps = std::iter::once(100..200).collect::<Vec<_>>().into();
        let gap = Evidence::new(source, FrameId(4), &analysis, 0, Some(115)).unwrap();
        assert!(gap.partial && gap.selected.is_empty());
        assert!(!gap.matches(&(0..576)));
    }

    #[test]
    fn stale_origin_actions_expire_on_sample_change_or_redecode_of_the_same_frame() {
        let analysis = frame();
        let source = SourceId::allocate();
        let select = |source, frame, analysis: &AudioAnalysis, sample| {
            Evidence::new(source, FrameId(frame), analysis, 0, Some(sample)).unwrap()
        };
        let before = select(source, 4, &analysis, 575);
        assert!(before.same_selection(&select(source, 4, &analysis, 575)));
        assert!(!before.same_selection(&select(source, 4, &analysis, 576)));
        assert!(!before.same_selection(&select(source, 4, &frame(), 575)));
        assert!(!before.same_selection(&select(source, 5, &analysis, 575)));
        assert!(!before.same_selection(&select(SourceId::allocate(), 4, &analysis, 575)));
    }

    #[test]
    fn time_unit_summary_and_seven_channel_or_coupling_regions_remain_addressable() {
        let mut analysis = frame();
        let probe = Arc::make_mut(analysis.probe.as_mut().unwrap());
        let mut header = probe.regions[1].clone();
        header.samples = 256..512;
        probe.regions = vec![header.clone()];
        for i in 0..7 {
            let mut measured = header.clone();
            measured.label = format!("plane {i}");
            measured.series.push(analyzer_playback::AudioSeries {
                axis: "Bin",
                first_index: 0,
                label: "Allocation".into(),
                unit: "bits",
                values: vec![0.; 256],
            });
            probe.regions.push(measured);
        }
        let evidence =
            Evidence::new(SourceId::allocate(), FrameId(10), &analysis, 0, Some(256)).unwrap();
        assert_eq!(evidence.ranges.len(), 1);
        assert_eq!(evidence.regions(), (vec![0], (1..=7).collect()));
        let next =
            Evidence::new(SourceId::allocate(), FrameId(10), &analysis, 0, Some(512)).unwrap();
        assert_eq!(next.regions(), (vec![], vec![]));
    }

    #[test]
    fn unmapped_output_and_large_projection_keep_the_inspector_available() {
        let mut analysis = frame();
        let probe = Arc::make_mut(analysis.probe.as_mut().unwrap());
        let mut region = probe.regions[1].clone();
        region.channels = analyzer_playback::AudioChannels::Output(0);
        probe.regions = vec![region; 255];
        let select = |channel, sample| {
            Evidence::new(SourceId::allocate(), FrameId(1), &analysis, channel, sample).unwrap()
        };
        for sample in [None, Some(1)] {
            let silent = select(1, sample);
            assert!(silent.selected.is_empty() && silent.ranges.is_empty());
            assert!(silent.empty_message().is_some());
            let active = select(0, sample);
            assert!(active.empty_message().is_none());
            assert_eq!(active.ranges.len(), 1);
            assert_eq!(active.regions(), (Vec::new(), (0..255).collect()));
            assert_eq!(
                active.unit_labels(&active.ranges[0]),
                "left · left · left · left … (+251)"
            );
        }
    }

    #[test]
    fn audio_gap_does_not_claim_synthesis_or_show_a_neighboring_region() {
        let mut analysis = frame();
        analysis.gaps = std::iter::once(1..2).collect();
        Arc::make_mut(analysis.probe.as_mut().unwrap()).synthesis = Some(AudioSynthesis {
            transform: "Transform",
            history: "Previous frame",
        });
        let select = |sample| {
            Evidence::new(SourceId::allocate(), FrameId(1), &analysis, 0, Some(sample)).unwrap()
        };
        let gap = select(1);
        assert!(gap.synthesis.is_none() && gap.empty_message().is_some());
        let zero = select(0);
        assert!(zero.synthesis.is_some() && zero.empty_message().is_none());
    }

    #[test]
    fn missing_data_never_selects_a_neighboring_interval() {
        let mut analysis = frame();
        Arc::make_mut(analysis.probe.as_mut().unwrap()).regions[0].samples = 600..1152;
        let id = SourceId::allocate();
        let evidence = Evidence::new(id, FrameId(7), &analysis, 0, Some(580)).unwrap();
        assert!(!evidence.ranges.iter().any(|r| evidence.matches(r)));
        assert!(Evidence::new(id, FrameId(7), &analysis, 0, Some(1152)).is_none());
        analysis.probe = None;
        assert!(Evidence::new(id, FrameId(7), &analysis, 0, None).is_none());
    }

    fn decoded_track(
        track_id: u32,
        pick: impl Fn(&AudioProbe) -> bool,
    ) -> (crate::stores::EngineStore, FrameId, AudioAnalysis) {
        use analyzer_app::PreparedSession;
        use analyzer_core::{EntityAnchor, FrameKind};
        use analyzer_inputs::Inputs;
        use analyzer_playback::AudioDecoder;

        let bytes = include_bytes!("../../../../decode/tests/audio.mp4").as_slice();
        let session = Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
        let track = session
            .tracks
            .iter()
            .find(|t| t.source_track_id == Some(track_id))
            .unwrap();
        let mut worker = crate::playback().audio();
        let (frame, analysis) = session
            .track_frames(track.id)
            .iter()
            .copied()
            .filter(|&id| session.frame(id).unwrap().kind == FrameKind::Audio)
            .find_map(|id| {
                let pcm = worker.decode_audio(&session, id).unwrap();
                pick(pcm.probe.as_ref().unwrap()).then(|| (id, pcm.analysis()))
            })
            .unwrap();
        let mut store = crate::stores::EngineStore::new(vec![(
            "audio".into(),
            None,
            PreparedSession::new(session),
        )]);
        store.engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Audio,
            anchor: EntityAnchor::Frame(frame),
        });
        store
            .engine
            .reduce(AppCommand::SetAudioScope(AudioScope::Frame));
        (store, frame, analysis)
    }

    #[test]
    fn each_fragment_opens_its_own_past_byte_and_back_restores_the_audio_cursor() {
        let (mut store, frame, analysis) = decoded_track(1, |probe| probe.sources.len() > 1);
        let evidence = Evidence::new(
            store.active_tab().session.source_id,
            frame,
            &analysis,
            0,
            Some(503),
        )
        .unwrap();
        let (summary, measured) = evidence.regions();
        assert_eq!(measured, [0]);
        assert!(
            summary
                .iter()
                .all(|&i| evidence.probe.regions[i].channels.sharing().is_some())
        );
        assert!(evidence.probe.sources.len() >= 2);
        assert!(evidence.probe.sources.iter().any(|p| p.frame_id < frame));
        store.engine.reduce(AppCommand::SetAudioSample(Some(503)));
        let window = evidence.window.as_ref().unwrap();
        let history = &window.previous.as_ref().unwrap().sources;
        assert_eq!(window.first_sample, 480);
        assert_eq!(window.current.sources[0].frame_id, frame);
        assert!(history[0].frame_id < frame);
        for part in physical_sources(&evidence.probe.sources)
            .chain(physical_sources(&window.current.sources))
            .chain(physical_sources(history))
        {
            let byte = (part.bits.start / 8) as usize;
            let owner = part.frame_id;
            store.engine.reduce(AppCommand::RevealAudioSource(part));
            if let Some(job) = store.active_tab().unit_job() {
                assert!(
                    store
                        .engine
                        .active_tab_mut()
                        .finish_unit(job.run().unwrap())
                );
            }
            let tab = store.active_tab();
            assert_eq!(tab.analysis_view, AnalysisView::Bitstream);
            assert_eq!(tab.selection.selected_frame, Some(owner));
            assert_eq!(tab.attachment_depth(), 0);
            let node = tab.selection.lineage_stack.active_node().unwrap();
            let expected = node.backing.local_byte(byte).unwrap();
            assert_eq!(tab.selection.selected_byte_offset, Some(expected));
            store.engine.reduce(AppCommand::NavigateBack);
            let tab = store.active_tab();
            assert_eq!(tab.analysis_view, AnalysisView::Audio);
            assert_eq!(tab.selection.selected_frame, Some(frame));
            assert_eq!(tab.audio_focus.sample, Some(503));
        }
    }

    #[test]
    fn back_cancels_pending_detail_for_an_earlier_main_data_fragment() {
        let (mut store, frame, analysis) = decoded_track(1, |p| p.sources.len() > 1);
        let origin = physical_sources(&analysis.probe.as_ref().unwrap().sources)
            .find(|p| p.frame_id < frame)
            .unwrap();
        let owner = origin.frame_id;
        store.engine.reduce(AppCommand::SetAudioSample(Some(503)));
        store.engine.reduce(AppCommand::RevealAudioSource(origin));
        assert_eq!(store.active_tab().selection.selected_frame, Some(owner));
        let job = store.active_tab().unit_job().unwrap();
        let late = store.active_tab().unit_job().unwrap().run().unwrap();
        store.engine.reduce(AppCommand::NavigateBack);
        assert!(job.cancelled());
        assert!(job.run().is_none());
        assert!(!store.engine.active_tab_mut().finish_unit(late));
        let tab = store.active_tab();
        assert_eq!(tab.analysis_view, AnalysisView::Audio);
        assert_eq!(tab.selection.selected_frame, Some(frame));
        assert_eq!(tab.audio_focus.sample, Some(503));
        assert!(tab.unit_job().is_none());
        assert_eq!(tab.attachment_depth(), 0);
    }

    #[test]
    fn main_data_disclosure_opens_local_hex_once_and_late_completion_cannot_reopen_it() {
        use analyzer_app::{ByteDomain, InspectorTab};
        use analyzer_core::EntityAnchor;

        let (mut store, frame, _) = decoded_track(1, |probe| probe.sources.len() > 1);
        store.engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::Frame(frame),
        });
        store
            .engine
            .reduce(AppCommand::SetInspectorTab(InspectorTab::SyntaxHex));
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let original = view.raw_bytes.clone();
        let branch = view
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "main_data")
            .unwrap()
            .id;
        assert!(!tab.visible_syntax_nodes().contains(&branch));
        store.engine.reduce(AppCommand::SelectSyntaxNode(branch));
        assert!(
            store
                .active_tab()
                .syntax_rows()
                .iter()
                .any(|r| r.id == branch && r.deferred)
        );
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        let result = store.active_tab().unit_job().unwrap().run().unwrap();
        let late = store.active_tab().unit_job().unwrap().run().unwrap();
        assert!(store.engine.active_tab_mut().finish_unit(result));
        let tab = store.active_tab();
        let child = tab.inspect_view.as_ref().unwrap();
        assert_eq!(tab.attachment_depth(), 1);
        assert_ne!(child.raw_bytes, original);
        assert_eq!(tab.byte_projection(child).domain, ByteDomain::Local);
        assert!(child.tree.nodes.len() > 10);
        store.engine.reduce(AppCommand::NavigateBack);
        assert!(!store.engine.active_tab_mut().finish_unit(late));
        let tab = store.active_tab();
        assert!(tab.unit_job().is_none());
        assert_eq!(tab.attachment_depth(), 0);
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.raw_bytes, original);
        assert_eq!(
            view.tree
                .attachments_for(tab.selection.selected_node_id.unwrap())
                .count(),
            1
        );
    }

    #[test]
    fn aac_eld_sample_keeps_only_the_history_still_in_the_window() {
        use analyzer_inputs::Inputs;
        use analyzer_playback::AudioDecoder;

        let bytes = include_bytes!("../../../../decode/tests/aac-eld-480.mp4").as_slice();
        let session = Inputs::from_bytes("aac-eld-480.mp4", bytes.into(), None).unwrap();
        let frame = FrameId(4);
        let analysis = crate::playback()
            .audio()
            .decode_audio(&session, frame)
            .unwrap()
            .analysis();
        for (sample, records) in [(359, &[3, 2, 1][..]), (360, &[3, 2][..])] {
            let evidence =
                Evidence::new(session.source_id, frame, &analysis, 1, Some(sample)).unwrap();
            let window = evidence.window.unwrap();
            assert_eq!(window.channel, 1);
            let tail = window.previous.unwrap();
            let mut ids = tail
                .sources
                .iter()
                .map(|source| source.frame_id.0)
                .collect::<Vec<_>>();
            ids.dedup();
            assert_eq!(ids, records);
        }
    }

    #[test]
    fn transient_window_preserves_its_stage_and_the_delayed_source() {
        use analyzer_inputs::Inputs;
        use analyzer_playback::AudioDecoder;
        let bytes = include_bytes!("../../../../decode/tests/transient.eac3").repeat(3);
        let session = Inputs::from_bytes("transient.eac3", bytes.into(), None).unwrap();
        let frame = FrameId(2);
        let analysis = crate::playback()
            .audio()
            .decode_audio(&session, frame)
            .unwrap()
            .analysis();
        let at = |sample| {
            Evidence::new(session.source_id, frame, &analysis, 0, Some(sample))
                .unwrap()
                .window
                .unwrap()
        };
        assert_eq!(at(151).kind, AudioWindowKind::OverlapAdd);
        let mixed = at(428);
        assert_eq!(mixed.kind, AudioWindowKind::TimeScaling);
        assert_eq!(mixed.current.value, 0.);
        assert_eq!(mixed.current.sources[0].bits, 727..746);
        let delayed = mixed.previous.unwrap();
        assert_eq!(delayed.sources[1].bits, 931..1184);
        assert!(delayed.sources.iter().all(|s| s.frame_id == FrameId(1)));
        assert_eq!(at(896).kind, AudioWindowKind::OverlapAdd);
    }

    #[test]
    fn block_navigation_exposes_native_channels_and_a_separate_block_source() {
        let (mut store, frame, analysis) = decoded_track(2, |_| true);
        assert_eq!(analysis.layout, ChannelLayout::surround_5_1());
        for block in 0..6 {
            let evidence = Evidence::new(
                store.active_tab().session.source_id,
                frame,
                &analysis,
                0,
                Some(block * 256),
            )
            .unwrap();
            let (summary, measured) = evidence.regions();
            assert_eq!(summary.len(), 1);
            let origin = evidence.probe.regions[summary[0]].sources[0].clone();
            assert_eq!(origin.frame_id, frame);
            let window = evidence.window.as_ref().unwrap();
            assert_eq!(
                window.current.sources.as_ref(),
                std::slice::from_ref(&origin)
            );
            assert_eq!(window.first_sample, block * 256);
            if block > 0 {
                let previous = window.previous.as_ref().unwrap();
                assert_eq!(previous.sources[0].bits.end, origin.bits.start);
                assert_eq!(previous.sources[0].frame_id, frame);
            }
            let byte = (origin.bits.start / 8) as usize;
            store
                .engine
                .reduce(AppCommand::SetAudioSample(Some(block * 256)));
            store.engine.reduce(AppCommand::RevealAudioSource(origin));
            if let Some(job) = store.active_tab().unit_job() {
                assert!(
                    store
                        .engine
                        .active_tab_mut()
                        .finish_unit(job.run().unwrap())
                );
            }
            let tab = store.active_tab();
            assert_eq!(tab.analysis_view, AnalysisView::Bitstream);
            let owner = tab.selection.lineage_stack.active_node().unwrap();
            assert_eq!(
                tab.selection.selected_byte_offset,
                Some(owner.backing.local_byte(byte).unwrap())
            );
            store.engine.reduce(AppCommand::NavigateBack);
            assert_eq!(store.active_tab().audio_focus.sample, Some(block * 256));
            assert!(!measured.is_empty());
            for i in 0..analysis.layout.len() {
                let channel_view = Evidence::new(
                    store.active_tab().session.source_id,
                    frame,
                    &analysis,
                    i,
                    Some(block * 256),
                )
                .unwrap();
                let window = channel_view.window.as_ref().unwrap();
                assert_eq!(window.channel, i);
                assert_eq!(
                    (window.current.value + window.previous.as_ref().map_or(0., |p| p.value))
                        as f32,
                    analysis.sample(i, block * 256).unwrap()
                );
                let (_, measured) = channel_view.regions();
                assert_eq!(
                    measured
                        .iter()
                        .filter(|&&n| matches!(
                            evidence.probe.regions[n].channels,
                            analyzer_playback::AudioChannels::Output(_)
                        ))
                        .count(),
                    1
                );
                let label = analysis.layout.label(i);
                let region = measured
                    .iter()
                    .map(|&n| &evidence.probe.regions[n])
                    .find(|r| r.label.ends_with(&label))
                    .unwrap();
                assert_eq!(region.samples, block * 256..(block + 1) * 256);
                assert_eq!(region.series[0].axis, region.series[1].axis);
                assert_eq!(region.series[0].values.len(), region.series[1].values.len());
            }
        }
    }

    #[test]
    fn existing_stereo_tracks_keep_pcm_analysis_without_an_empty_evidence_panel() {
        use analyzer_core::FrameKind;
        use analyzer_inputs::{Inputs, demo::DEMO_AAC_ADTS};
        use analyzer_playback::AudioDecoder;

        let opus = include_bytes!("../../../../decode/src/test_opus.flv").as_slice();
        for (name, bytes) in [("demo.aac", DEMO_AAC_ADTS), ("demo.flv", opus)] {
            let session = Inputs::from_bytes(name, bytes.into(), None).unwrap();
            let frame = session
                .frames
                .iter()
                .find(|f| f.kind == FrameKind::Audio)
                .unwrap()
                .id;
            let mut analysis = crate::playback()
                .audio()
                .decode_audio(&session, frame)
                .unwrap()
                .analysis();
            assert_eq!(analysis.layout, ChannelLayout::stereo());
            assert!(
                analysis
                    .channels
                    .iter()
                    .all(|c| !c.samples.is_empty() && !c.spectrum.magnitudes.is_empty())
            );
            if let Some(probe) = &analysis.probe {
                let evidence = Evidence::new(session.source_id, frame, &analysis, 0, None).unwrap();
                assert!(Arc::ptr_eq(probe, &evidence.probe));
                for region in &probe.regions {
                    assert!(evidence.ranges.contains(&region.samples));
                    let sample = region.samples.end - 1;
                    let selected =
                        Evidence::new(session.source_id, frame, &analysis, 0, Some(sample))
                            .unwrap();
                    assert!(selected.matches(&region.samples));
                }
            }
            analysis.probe = None;
            assert!(Evidence::new(session.source_id, frame, &analysis, 0, None).is_none());
        }
    }

    #[test]
    fn metadata_only_providers_get_inspector_fields_without_synthetic_time_units() {
        let mut audio = frame();
        let id = SourceId::allocate();
        let frame_id = FrameId(4);
        Arc::make_mut(audio.probe.as_mut().unwrap()).regions.clear();
        assert!(Evidence::new(id, frame_id, &audio, 0, None).is_none());
        Arc::make_mut(audio.probe.as_mut().unwrap())
            .fields
            .push(("Rate", "48000 Hz".into()));
        let summary = Evidence::new(id, frame_id, &audio, 0, None).unwrap();
        assert!(summary.ranges.is_empty());
        assert_eq!(summary.probe.fields[0].1, "48000 Hz");
    }

    #[test]
    fn split_sources_keep_original_owners_exact_bits_and_provider_order() {
        let part = |frame, bits| AudioOrigin {
            frame_id: FrameId(frame),
            bits,
        };
        let mut long: Vec<_> = (0..8).map(|n| part(n, 0..8)).collect();
        long.push(part(8, 20..20));
        let mut audio = frame();
        let probe = Arc::make_mut(audio.probe.as_mut().unwrap());
        probe.sources = long.clone();
        assert_eq!(SourceGroup::Frame.folded_count(probe), None);
        long.extend((9..130).map(|n| part(n, 24..32)));
        probe.sources = long.clone();
        probe.regions[0].sources = long.clone();
        probe.regions[1].sources = long.iter().rev().cloned().collect();
        let groups = [
            SourceGroup::Current(long.clone().into()),
            SourceGroup::Previous(long.clone().into()),
            SourceGroup::Sample(0, long.clone().into()),
            SourceGroup::Sample(1, long.clone().into()),
            SourceGroup::Region(0),
            SourceGroup::Region(1),
            SourceGroup::Frame,
        ];
        for (i, group) in groups.iter().enumerate() {
            assert!(groups[..i].iter().all(|other| group.id() != other.id()));
            assert_eq!(group.folded_count(probe), Some(129));
            let mut expected = long.clone();
            expected.remove(8);
            if matches!(group, SourceGroup::Region(1)) {
                expected.reverse();
            }
            assert_eq!(
                physical_sources(group.origins(probe)).collect::<Vec<_>>(),
                expected
            );
        }

        let fragments = [
            part(4, 157..173),
            part(4, 192..193),
            part(5, 300..300),
            part(5, 304..318),
        ];
        assert_eq!(
            physical_sources(&fragments).collect::<Vec<_>>(),
            [part(4, 157..173), part(4, 192..193), part(5, 304..318)]
        );
    }
}
