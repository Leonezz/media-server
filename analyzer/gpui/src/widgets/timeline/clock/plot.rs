//! Cache the screen-independent evidence separately from the playhead and
//! drag preview. Video columns preserve byte totals by picture type.
use std::borrow::Cow;
use std::{collections::HashMap, rc::Rc};

use analyzer_app::{
    PresentationLanes, PresentationPoint, SessionState, VideoGroup, VideoHistogram,
};
use analyzer_core::{DiagnosticSeverity, FrameId, TrackId};
use analyzer_runtime::waveforms::Envelope;
use gpui::{App, Bounds, Hsla, Pixels, TextAlign, Window, fill, point, px, size};
use rust_i18n::t;

use super::axis::Span;
use crate::{design::colors, stores::ViewRevision};

const COLUMNS: usize = 1536;
const PCM_LIMIT: usize = 768;
const VIDEO_LIMIT: usize = 768;

pub(super) fn groups() -> [(VideoGroup, &'static str, Cow<'static, str>); 4] {
    [
        (VideoGroup::IntraOrKey, "I", t!("timeline_key")),
        (VideoGroup::Predicted, "P", "P".into()),
        (VideoGroup::Bidirectional, "B", "B".into()),
        (VideoGroup::Other, "Δ", t!("timeline_other")),
    ]
}

pub(super) fn interval_label(us: i64) -> String {
    if us >= 1_000_000 && us % 1_000_000 == 0 {
        format!("{} s", us / 1_000_000)
    } else if us >= 1_000 && us % 1_000 == 0 {
        format!("{} ms", us / 1_000)
    } else {
        format!("{us} μs")
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Key {
    revision: ViewRevision,
    video: Option<TrackId>,
    audio: Vec<TrackId>,
    span: Span,
}

#[derive(Clone, Copy)]
pub(super) struct AudioBar {
    pub point: PresentationPoint,
    pub peaks: Option<Envelope>,
    pub measured: bool,
}

pub(super) struct Plot {
    key: Key,
    pub(super) video: VideoHistogram,
    pub audio: Vec<PresentationPoint>,
    lanes: Vec<AudioLane>,
}

struct AudioLane {
    points: std::ops::Range<usize>,
    coverage: Vec<(f32, f32)>,
}

impl Plot {
    pub fn cached(
        cache: &mut Option<Rc<Self>>,
        tab: &SessionState,
        lanes: &PresentationLanes<'_>,
        span: Span,
    ) -> Rc<Self> {
        let key = Key {
            revision: ViewRevision::new(tab),
            audio: lanes.audio.iter().map(|t| t.id).collect(),
            video: lanes.video.map(|t| t.id),
            span,
        };
        if let Some(cached) = cache
            && cached.key == key
        {
            return cached.clone();
        }
        let video = lanes.video.map_or_else(VideoHistogram::default, |track| {
            VideoHistogram::visible(tab, track, span.start, span.end, VIDEO_LIMIT)
        });
        let mut audio = Vec::new();
        // Share one bounded PCM budget across tracks. A dense track can
        // show coverage while a sparse sibling still shows measured peaks.
        let budget = PCM_LIMIT / lanes.audio.len().max(1);
        let mut rows_by_track = Vec::with_capacity(lanes.audio.len());
        for track in &lanes.audio {
            let begin = audio.len();
            let mut coverage = Vec::new();
            let rows = track.visible(span.start..span.end);
            if rows.len() <= budget {
                audio.extend(rows.iter().filter(|p| tab.frame_visible(p.id)).copied());
            } else {
                // With thousands of frames per screen, show indexed coverage.
                // A coverage stripe has no amplitude semantics.
                let mut present = vec![false; COLUMNS];
                for p in rows.iter().filter(|p| tab.frame_visible(p.id)) {
                    let col = |us| ((span.fraction(us) * COLUMNS as f32) as usize).min(COLUMNS - 1);
                    let (l, r) = (col(p.at), col(p.end()));
                    present[l..=r].fill(true);
                }
                let mut start = None;
                for (i, on) in present.into_iter().chain([false]).enumerate() {
                    if on {
                        start.get_or_insert(i);
                    } else if let Some(begin) = start.take() {
                        coverage.push((begin as f32 / COLUMNS as f32, i as f32 / COLUMNS as f32));
                    }
                }
            }
            rows_by_track.push(AudioLane {
                points: begin..audio.len(),
                coverage,
            });
        }
        let plot = Rc::new(Self {
            key,
            video,
            audio,
            lanes: rows_by_track,
        });
        *cache = Some(plot.clone());
        plot
    }

    pub(super) fn column_summary(&self, time: i64) -> Option<String> {
        let step = self.video.interval_us?;
        let column = self.video.column_at(time)?;
        let elapsed = column
            .at
            .saturating_add(step)
            .min(self.key.span.end)
            .saturating_sub(column.at);
        let parts = groups()
            .into_iter()
            .filter_map(|(kind, _, label)| {
                let n = column.bytes(kind);
                (n > 0).then(|| format!("{label} {n} B"))
            })
            .collect::<Vec<_>>();
        Some(
            t!(
                "timeline_bin",
                interval = interval_label(elapsed),
                count = column.count,
                bytes = column.total(),
                details = parts.join(" · ")
            )
            .into_owned(),
        )
    }

    pub(super) fn description(&self) -> String {
        let mut label = t!("timeline_presentation").into_owned();
        if self.key.video.is_some() {
            if let Some(step) = self.video.interval_us {
                label.push_str(&t!(
                    "timeline_binned",
                    interval = interval_label(step),
                    peak = self.video.peak
                ));
            } else {
                label.push_str(&t!("timeline_by_time"));
            }
        }
        if !self.key.audio.is_empty() {
            label.push_str(&if self.audio_coverage() {
                t!("timeline_coverage_desc")
            } else {
                t!("timeline_peak_desc")
            });
        }
        label
    }

    pub fn audio_coverage(&self) -> bool {
        self.lanes.iter().any(|lane| !lane.coverage.is_empty())
    }

    pub fn audio_bars(&self, cache: &HashMap<FrameId, Option<Envelope>>) -> Vec<AudioBar> {
        self.audio
            .iter()
            .map(|&point| AudioBar {
                point,
                peaks: cache.get(&point.id).copied().flatten(),
                measured: cache.contains_key(&point.id),
            })
            .collect()
    }
}

pub(super) struct Overlay {
    pub playhead: Option<i64>,
    pub range: Option<(i64, i64)>,
    pub hover: Option<i64>,
    pub audio: Vec<AudioBar>,
    pub selected: Option<TrackId>,
}

fn rect(window: &mut Window, x: f32, y: f32, w: f32, h: f32, color: Hsla) {
    if w > 0. && h > 0. {
        window.paint_quad(fill(
            Bounds::new(point(px(x), px(y)), size(px(w), px(h))),
            color,
        ));
    }
}

fn text(window: &mut Window, cx: &mut App, x: f32, y: f32, s: &str, muted: bool) {
    let mut style = window.text_style();
    style.color = if muted {
        colors::text_secondary()
    } else {
        colors::text_primary()
    };
    let line = window.text_system().shape_line(
        s.to_owned().into(),
        px(11.),
        &[style.to_run(s.len())],
        None,
    );
    let _ = line.paint(
        point(px(x), px(y)),
        px(14.),
        TextAlign::Left,
        None,
        window,
        cx,
    );
}

pub(super) const LEGEND: f32 = 76.;
pub(super) const RIGHT: f32 = 13.;
pub(super) const RULER: f32 = 21.;
/// The same geometry drives painting and hit-testing for every row.
#[derive(Clone, Copy)]
pub(super) struct Rows {
    pub video: bool,
    pub audio: usize,
}

impl Rows {
    pub fn min_height(self) -> f32 {
        RULER + self.audio as f32 * 26. + if self.video { 34. } else { 0. }
    }

    pub fn video_end(self, height: f32) -> f32 {
        if !self.video {
            return RULER;
        }
        if self.audio == 0 {
            return height;
        }
        RULER + ((height - RULER) * 0.55).min((height - RULER - self.audio as f32 * 26.).max(0.))
    }

    pub fn audio_at(self, y: f32, height: f32) -> Option<usize> {
        let top = self.video_end(height);
        if self.audio == 0 || y < top || y >= height {
            return None;
        }
        Some((((y - top) / (height - top) * self.audio as f32) as usize).min(self.audio - 1))
    }
}

impl Plot {
    pub fn paint(&self, bounds: Bounds<Pixels>, overlay: &Overlay, w: &mut Window, cx: &mut App) {
        let left = f32::from(bounds.origin.x);
        let top = f32::from(bounds.origin.y);
        let x0 = left + LEGEND;
        let width = f32::from(bounds.size.width) - LEGEND - RIGHT;
        let h = f32::from(bounds.size.height);
        let span = self.key.span;
        if width <= 4. || h <= RULER + 5. {
            return;
        }
        let x = |time| x0 + span.fraction(time).clamp(0., 1.) * width;
        let rows = Rows {
            video: self.key.video.is_some(),
            audio: self.key.audio.len(),
        };
        let middle = top + rows.video_end(h);
        let bottom = top + h;
        let baseline = top + RULER;
        rect(w, x0, baseline, width, h - RULER, colors::bg_panel());
        text(w, cx, left + 10., top + 3., "PTS", true);
        for (frac, label) in span.ticks(width) {
            let at = x0 + frac * width;
            if at + label.len() as f32 * 6.5 < x0 + width + 4. {
                text(w, cx, at + 2., top + 3., &label, true);
            }
            rect(w, at, baseline - 4., 1., h - RULER + 4., colors::rule());
        }
        rect(w, left, baseline, width + LEGEND, 1., colors::border());
        if let Some(track) = self.key.video {
            let interval = self.video.interval_us.map(interval_label);
            if middle - baseline < 39. {
                text(
                    w,
                    cx,
                    left + 9.,
                    baseline + 5.,
                    &format!(
                        "V{} {}",
                        track.0,
                        interval.as_deref().unwrap_or(&t!("locate_bytes"))
                    ),
                    false,
                );
            } else {
                text(
                    w,
                    cx,
                    left + 10.,
                    baseline + 6.,
                    &t!("timeline_video", value = track.0),
                    false,
                );
                let caption = interval.map_or_else(
                    || t!("timeline_byte_count").into(),
                    |step| t!("timeline_total", size = step).into_owned(),
                );
                text(w, cx, left + 10., baseline + 21., &caption, true);
                if middle - baseline >= 57. && self.video.peak > 0 {
                    let peak = crate::components::bytes(self.video.peak as usize);
                    text(
                        w,
                        cx,
                        left + 10.,
                        baseline + 37.,
                        &format!("↑ {peak}"),
                        true,
                    );
                }
            }
            let bh = middle - baseline - 8.;
            let bars = &self.video.columns;
            let bar = (width * 0.68 / bars.len().max(1) as f32).clamp(1., 42.);
            let mut prior = x0;
            for (i, b) in bars.iter().enumerate() {
                let center = x(b.at);
                let (l, r) = if let Some(step) = self.video.interval_us {
                    // A bin covers an interval. Do not extend into an empty
                    // neighbour or align the column to its largest frame.
                    let end = x(b.at.saturating_add(step));
                    let gap = ((end - center) * 0.15).min(1.);
                    (center, end - gap)
                } else {
                    let next = bars.get(i + 1).map_or(x0 + width, |p| x(p.at));
                    let l = (center - bar / 2.)
                        .max((prior + center) * 0.5)
                        .min(x0 + width - 1.);
                    let r = (center + bar / 2.).min((next + center) * 0.5).max(l + 1.);
                    (l, r)
                };
                let issue = b.severity.map(|s| match s {
                    DiagnosticSeverity::Error => colors::danger(),
                    DiagnosticSeverity::Warning => colors::warning(),
                    DiagnosticSeverity::Info => colors::field(),
                });
                let total = b.total().max(1) as f32;
                let h = (bh * total / self.video.peak.max(1) as f32).max(2.);
                let base = middle - 3.;
                let mut bottom = base;
                let mut cumulative = 0;
                for (kind, badge, _) in groups() {
                    let bytes = b.bytes(kind);
                    if bytes == 0 {
                        continue;
                    }
                    cumulative += bytes;
                    let top = base - h * (cumulative as f32 / total);
                    rect(w, l, top, r - l, bottom - top, colors::picture(badge));
                    bottom = top;
                }
                if b.propagated {
                    rect(w, l, middle - 2., r - l, 2., colors::warning());
                }
                if let Some(col) = issue {
                    rect(w, l, baseline + 2., r - l, 2., col);
                }
                prior = center;
            }
        }
        for (row, (track, lane)) in self.key.audio.iter().zip(&self.lanes).enumerate() {
            let height = (bottom - middle) / rows.audio as f32;
            let start = middle + height * row as f32;
            let bottom = start + height;
            if overlay.selected == Some(*track) {
                rect(
                    w,
                    left,
                    start,
                    LEGEND,
                    height,
                    colors::accent().opacity(0.12),
                );
                rect(w, left, start, 2., height, colors::accent());
            }
            let amp = (bottom - start) * 0.5 - 4.;
            let mid = (start + bottom) * 0.5;
            rect(w, left, start, width + LEGEND, 1., colors::border());
            if bottom - start < 38. {
                let label = if !lane.coverage.is_empty() {
                    t!("timeline_coverage")
                } else {
                    "PCM".into()
                };
                text(
                    w,
                    cx,
                    left + 9.,
                    start + 5.,
                    &format!("T{} {label}", track.0),
                    false,
                );
            } else {
                text(
                    w,
                    cx,
                    left + 10.,
                    start + 5.,
                    &t!("timeline_audio", value = track.0),
                    false,
                );
                text(
                    w,
                    cx,
                    left + 10.,
                    start + 20.,
                    &if !lane.coverage.is_empty() {
                        t!("timeline_coverage")
                    } else {
                        t!("timeline_peak")
                    },
                    true,
                );
            }
            for &(a, b) in &lane.coverage {
                rect(
                    w,
                    x0 + a * width,
                    mid - 4.,
                    (b - a) * width,
                    8.,
                    colors::audio().opacity(0.6),
                );
            }
            for bar in &overlay.audio[lane.points.clone()] {
                let p = bar.point;
                let l = x(p.at);
                let r = x(p.end());
                if p.duration == 0 || bar.peaks.is_none() {
                    let color = if bar.measured {
                        colors::text_muted()
                    } else {
                        colors::border_bright()
                    };
                    rect(w, l, start + 3., (r - l).max(1.), 2., color);
                    continue;
                }
                if let Some(peaks) = bar.peaks
                    && r > l
                {
                    let bins = ((r - l).ceil() as usize).clamp(1, peaks.len());
                    for i in 0..bins {
                        let Some(peak) = peaks
                            [i * peaks.len() / bins..(i + 1) * peaks.len() / bins]
                            .iter()
                            .flatten()
                            .copied()
                            .reduce(f32::max)
                        else {
                            continue;
                        };
                        let a = (amp * peak.min(1.)).max(0.6);
                        let dx = (r - l) / bins as f32;
                        rect(
                            w,
                            l + i as f32 * dx,
                            mid - a,
                            dx.max(0.85),
                            a * 2.,
                            colors::audio(),
                        );
                    }
                }
            }
        }
        if let Some((a, b)) = overlay.range {
            let (l, r) = (x(a.min(b)), x(a.max(b)));
            if r > l {
                rect(
                    w,
                    l,
                    baseline,
                    r - l,
                    h - RULER,
                    colors::field().opacity(0.16),
                );
                for at in [l, r] {
                    rect(w, at, baseline, 1., h - RULER, colors::field());
                }
            }
        }
        if let Some(t) = overlay.hover.filter(|&t| span.contains(t)) {
            rect(w, x(t), baseline, 1., h - RULER, colors::text_secondary());
        }
        if let Some(t) = overlay.playhead.filter(|&t| span.contains(t)) {
            let at = x(t);
            rect(
                w,
                at - 1.,
                baseline - 4.,
                1.5,
                h - RULER + 4.,
                colors::playhead(),
            );
            rect(w, at - 4., baseline - 5., 8., 3., colors::playhead());
            rect(w, at - 2.5, baseline - 2., 5., 1.5, colors::playhead());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_caption_does_not_round_up_the_last_partial_bin() {
        assert_eq!(interval_label(1_000_000), "1 s");
        assert_eq!(interval_label(966_000), "966 ms");
        assert_eq!(interval_label(900), "900 μs");
    }

    #[test]
    fn each_row_has_an_independent_hit_region() {
        for video in [false, true] {
            let rows = Rows { video, audio: 4 };
            let height = rows.min_height() + 80.;
            let start = rows.video_end(height);
            assert_eq!(rows.audio_at(start - 1., height), None);
            for lane in 0..4 {
                let y = start + (height - start) * (lane as f32 + 0.5) / 4.;
                assert_eq!(rows.audio_at(y, height), Some(lane));
            }
        }
    }

    #[test]
    fn compact_readout_shares_the_visible_frame_filter_with_its_columns() {
        use analyzer_inputs::demo;
        let session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let (tab, _) = SessionState::new(
            analyzer_app::SessionId(1),
            "demo".into(),
            None,
            false,
            session,
        );
        let lanes = tab.presentation_lanes();
        let track = lanes.video.unwrap();
        let span = Span::from(track.extent());
        let mut cache = None;
        let exact = Plot::cached(&mut cache, &tab, &lanes, span);
        assert!(exact.video.interval_us.is_none());
        assert!(exact.column_summary(span.start).is_none());
        let mut plot = Plot {
            key: exact.key.clone(),
            video: VideoHistogram::visible(&tab, track, span.start, span.end, 2),
            audio: Vec::new(),
            lanes: vec![AudioLane {
                points: 0..0,
                coverage: Vec::new(),
            }],
        };
        assert!(plot.description().contains("colored by frame type"));
        let col = plot.video.column_at(span.start).unwrap();
        let label = plot.column_summary(span.start).unwrap();
        assert!(label.contains(&format!("Frames: {} · {} B", col.count, col.total())));
        assert!(label.contains("I / Keyframe"));
        assert!(label.contains("Other"));
        assert!(!label.contains("P "));
        assert!(!plot.audio_coverage());
        plot.lanes[0].coverage.push((0., 1.));
        assert!(plot.description().contains("Audio coverage"));
    }
}
