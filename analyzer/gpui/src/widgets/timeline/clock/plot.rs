//! Cache the screen-independent evidence separately from the playhead and
//! drag preview. A dense video column retains its peak and strongest issue.
use std::{collections::HashMap, rc::Rc};

use analyzer_app::{PresentationLanes, PresentationPoint, SessionState, frame_badge};
use analyzer_core::{DiagnosticSeverity, FrameId, TrackId};
use analyzer_runtime::waveforms::Envelope;
use gpui::{App, Bounds, Hsla, Pixels, TextAlign, Window, fill, point, px, size};

use super::axis::Span;
use crate::{design::colors, stores::ViewRevision};

const COLUMNS: usize = 1536;
const PCM_LIMIT: usize = 768;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    revision: ViewRevision,
    video: Option<TrackId>,
    audio: Option<TrackId>,
    span: Span,
}

#[derive(Default, Clone, Copy)]
struct Bucket {
    largest: Option<PresentationPoint>,
    bytes: usize,
    severity: Option<DiagnosticSeverity>,
    propagated: bool,
}

struct Bar {
    at: i64,
    height: f32,
    kind: &'static str,
    issue: Option<DiagnosticSeverity>,
    propagated: bool,
}

#[derive(Clone, Copy)]
pub(super) struct AudioBar {
    pub point: PresentationPoint,
    pub peaks: Option<Envelope>,
    pub measured: bool,
}

pub(super) struct Plot {
    key: Key,
    bars: Vec<Bar>,
    width: f32,
    pub audio: Vec<PresentationPoint>,
    coverage: Vec<(f32, f32)>,
}

impl Plot {
    pub fn cached(
        cache: &mut Option<Rc<Self>>,
        tab: &SessionState,
        lanes: PresentationLanes<'_>,
        span: Span,
    ) -> Rc<Self> {
        let key = Key {
            revision: ViewRevision::new(tab),
            audio: lanes.audio.map(|t| t.id),
            video: lanes.video.map(|t| t.id),
            span,
        };
        if let Some(cached) = cache
            && cached.key == key
        {
            return cached.clone();
        }
        let mut buckets = vec![Bucket::default(); COLUMNS];
        let mut peak = 0;
        let mut count = 0;
        if let Some(track) = lanes.video {
            for &p in track.interval(span.start, span.end) {
                let Some(item) = tab.timeline_model.frame_items.get(p.id.0 as usize) else {
                    continue;
                };
                if !tab.timeline_item_visible(item) {
                    continue;
                }
                count += 1;
                let i = (span.fraction(p.at) * COLUMNS as f32) as usize;
                let bucket = &mut buckets[i.min(COLUMNS - 1)];
                if item.byte_len >= bucket.bytes {
                    bucket.bytes = item.byte_len;
                    bucket.largest = Some(p);
                    peak = peak.max(item.byte_len);
                }
                bucket.propagated |= item.is_error_propagated;
                bucket.severity = bucket.severity.into_iter().chain(item.severity).min();
            }
        }
        let bars = buckets
            .into_iter()
            .filter_map(|b| {
                let p = b.largest?;
                let kind = frame_badge(&tab.session, tab.session.frame(p.id)?);
                Some(Bar {
                    at: p.at,
                    height: b.bytes as f32 / peak.max(1) as f32,
                    kind,
                    issue: b.severity,
                    propagated: b.propagated,
                })
            })
            .collect();
        let mut audio = Vec::new();
        let mut coverage = Vec::new();
        if let Some(track) = lanes.audio {
            let rows = track.visible(span.start..span.end);
            if rows.len() <= PCM_LIMIT {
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
        }
        let plot = Rc::new(Self {
            key,
            bars,
            width: 0.68 / (count.max(1) as f32),
            audio,
            coverage,
        });
        *cache = Some(plot.clone());
        plot
    }

    pub fn dense(&self) -> bool {
        !self.coverage.is_empty()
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
    pub all: Span,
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
pub(super) fn split(height: f32, both: bool) -> f32 {
    if both {
        RULER + (height - RULER) * 0.55
    } else {
        height
    }
}

impl Plot {
    pub fn paint(&self, bounds: Bounds<Pixels>, overlay: &Overlay, w: &mut Window, cx: &mut App) {
        let left = f32::from(bounds.origin.x);
        let top = f32::from(bounds.origin.y);
        let x0 = left + LEGEND;
        let width = f32::from(bounds.size.width) - LEGEND - RIGHT;
        let height = f32::from(bounds.size.height);
        let span = self.key.span;
        let zoomed = span != overlay.all;
        let h = height - if zoomed { 10. } else { 0. };
        if width <= 4. || h <= RULER + 5. {
            return;
        }
        let x = |time| x0 + span.fraction(time).clamp(0., 1.) * width;
        let middle = top + split(h, self.key.video.is_some() && self.key.audio.is_some());
        let bottom = top + h;
        let baseline = top + RULER;
        rect(w, x0, baseline, width, h - RULER, colors::bg_canvas());
        text(w, cx, left + 10., top + 3., "PTS", true);
        for (frac, label) in span.ticks(width) {
            let at = x0 + frac * width;
            if at + label.len() as f32 * 6.5 < x0 + width + 4. {
                text(w, cx, at + 2., top + 3., &label, true);
            }
            rect(w, at, baseline - 4., 1., h - RULER + 4., colors::border());
        }
        rect(w, left, baseline, width + LEGEND, 1., colors::border());
        if let Some(track) = self.key.video {
            if middle - baseline < 39. {
                text(
                    w,
                    cx,
                    left + 9.,
                    baseline + 5.,
                    &format!("V{} Bytes", track.0),
                    false,
                );
            } else {
                text(
                    w,
                    cx,
                    left + 10.,
                    baseline + 6.,
                    &format!("Video {}", track.0),
                    false,
                );
                text(w, cx, left + 10., baseline + 21., "Bytes", true);
            }
            let bh = middle - baseline - 8.;
            let bar = (width * self.width).clamp(1., 42.);
            let mut prior = x0;
            for (i, b) in self.bars.iter().enumerate() {
                let center = x(b.at);
                let next = self.bars.get(i + 1).map_or(x0 + width, |p| x(p.at));
                let l = (center - bar / 2.)
                    .max((prior + center) * 0.5)
                    .min(x0 + width - 1.);
                let r = (center + bar / 2.).min((next + center) * 0.5).max(l + 1.);
                let h = (bh * b.height).max(2.);
                let col = match b.issue {
                    Some(DiagnosticSeverity::Error) => colors::danger(),
                    Some(DiagnosticSeverity::Warning) => colors::warning(),
                    _ => colors::picture(b.kind),
                };
                rect(w, l, middle - h - 3., r - l, h, col);
                if b.propagated {
                    rect(w, l, middle - 2., r - l, 2., colors::warning());
                }
                if b.issue.is_some() {
                    rect(w, l, baseline + 2., r - l, 2., col);
                }
                prior = center;
            }
        }
        if let Some(track) = self.key.audio {
            let start = if self.key.video.is_some() {
                middle
            } else {
                baseline
            };
            let amp = (bottom - start) * 0.5 - 4.;
            let mid = (start + bottom) * 0.5;
            rect(w, left, start, width + LEGEND, 1., colors::border());
            if bottom - start < 38. {
                let label = if self.dense() { "Span" } else { "PCM" };
                text(
                    w,
                    cx,
                    left + 9.,
                    start + 5.,
                    &format!("A{} {label}", track.0),
                    false,
                );
            } else {
                text(
                    w,
                    cx,
                    left + 10.,
                    start + 5.,
                    &format!("Audio {}", track.0),
                    false,
                );
                text(
                    w,
                    cx,
                    left + 10.,
                    start + 20.,
                    if self.dense() { "Coverage" } else { "PCM peak" },
                    true,
                );
            }
            for &(a, b) in &self.coverage {
                rect(
                    w,
                    x0 + a * width,
                    mid - 4.,
                    (b - a) * width,
                    8.,
                    colors::audio().opacity(0.6),
                );
            }
            for bar in &overlay.audio {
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
                        let peak = peaks[i * peaks.len() / bins..(i + 1) * peaks.len() / bins]
                            .iter()
                            .copied()
                            .fold(0., f32::max);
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
                baseline - 3.,
                2.,
                h - RULER + 3.,
                colors::text_primary(),
            );
            rect(w, at - 4., baseline - 4., 8., 4., colors::text_primary());
        }
        if zoomed {
            let tx = x0 + width * overlay.all.fraction(span.start);
            rect(w, x0, bottom + 3., width, 4., colors::border());
            let thumb = (width
                * (overlay.all.fraction(span.end) - overlay.all.fraction(span.start)))
            .max(3.)
            .min(width);
            rect(
                w,
                tx.min(x0 + width - thumb),
                bottom + 3.,
                thumb,
                4.,
                colors::accent(),
            );
        }
    }
}
