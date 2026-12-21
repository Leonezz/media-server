//! All time arithmetic is relative to the visible origin. Large media times
//! must not pass through f32 before subtraction (or adjacent frames coalesce).
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Span {
    pub start: i64,
    pub end: i64,
}

impl From<Range<i64>> for Span {
    fn from(value: Range<i64>) -> Self {
        let start = value.start.min(i64::MAX - 1);
        Self {
            start,
            end: value.end.max(start + 1),
        }
    }
}

impl Span {
    pub fn duration(self) -> i128 {
        i128::from(self.end) - i128::from(self.start)
    }
    pub fn contains(self, t: i64) -> bool {
        (self.start..=self.end).contains(&t)
    }
    pub fn fraction(self, t: i64) -> f32 {
        ((i128::from(t) - i128::from(self.start)) as f64 / self.duration() as f64) as f32
    }
    pub fn at(self, fraction: f32) -> i64 {
        let offset = (f64::from(fraction.clamp(0., 1.)) * self.duration() as f64).round() as i128;
        (i128::from(self.start) + offset).min(self.end.into()) as i64
    }
    pub fn within(self, total: Self) -> Self {
        total.place(self.start.into(), self.duration())
    }
    fn place(self, origin: i128, duration: i128) -> Self {
        let duration = duration.clamp(1, self.duration());
        let start = origin.clamp(self.start.into(), i128::from(self.end) - duration);
        Self {
            start: start as i64,
            end: (start + duration) as i64,
        }
    }
    pub fn center(self, total: Self, time: i64) -> Self {
        total.place(i128::from(time) - self.duration() / 2, self.duration())
    }
    pub fn scroll_position(self, total: Self) -> f32 {
        let travel = (total.duration() - self.duration()).max(1);
        ((i128::from(self.start) - i128::from(total.start)) as f64 / travel as f64) as f32
    }
    pub fn scroll_to(self, total: Self, fraction: f32) -> Self {
        let travel = (total.duration() - self.duration()).max(0);
        let offset = if fraction >= 1. {
            travel
        } else {
            (travel as f64 * f64::from(fraction.max(0.))).round() as i128
        };
        total.place(i128::from(total.start) + offset, self.duration())
    }
    pub fn pan(self, total: Self, delta: f32) -> Self {
        total.place(
            i128::from(self.start) + (self.duration() as f64 * f64::from(delta)).round() as i128,
            self.duration(),
        )
    }
    pub fn zoom(self, total: Self, ratio: f32, focus: f32) -> Self {
        let span = ((self.duration() as f64 / f64::from(ratio.max(0.01))).round() as i128)
            .clamp(total.duration().min(1_000), total.duration());
        let focus = focus.clamp(0., 1.);
        total.place(
            i128::from(self.at(focus)) - (span as f64 * f64::from(focus)).round() as i128,
            span,
        )
    }
    pub fn ticks(self, width: f32) -> Vec<(f32, String)> {
        const STEPS: [i64; 33] = [
            100,
            200,
            500,
            1_000,
            2_000,
            5_000,
            10_000,
            20_000,
            25_000,
            50_000,
            100_000,
            200_000,
            250_000,
            500_000,
            1_000_000,
            2_000_000,
            5_000_000,
            10_000_000,
            15_000_000,
            30_000_000,
            60_000_000,
            120_000_000,
            300_000_000,
            600_000_000,
            900_000_000,
            1_800_000_000,
            3_600_000_000,
            7_200_000_000,
            21_600_000_000,
            43_200_000_000,
            86_400_000_000,
            172_800_000_000,
            604_800_000_000,
        ];
        let count = (width / 103.).floor().clamp(2., 80.) as i128;
        let step = STEPS
            .into_iter()
            .map(i128::from)
            .find(|&s| s * count >= self.duration())
            .unwrap_or(self.duration() / count + 1);
        let first = -(-i128::from(self.start)).div_euclid(step) * step;
        (0..=count)
            .map(|i| first + i * step)
            .take_while(|&v| v <= i128::from(self.end))
            .map(|value| {
                let value = value as i64;
                let label = if step < 1_000_000 && value.unsigned_abs() < 1_000_000 {
                    if value % 1_000 == 0 {
                        format!("{} ms", value / 1000)
                    } else {
                        format!("{:.1} ms", value as f64 / 1000.)
                    }
                } else if step >= 1_000_000 {
                    let seconds = value.unsigned_abs() / 1_000_000;
                    let sign = if value < 0 { "−" } else { "" };
                    if seconds < 60 {
                        format!("{sign}{seconds} s")
                    } else if seconds < 3600 {
                        format!("{sign}{}:{:02}", seconds / 60, seconds % 60)
                    } else {
                        format!(
                            "{sign}{}:{:02}:{:02}",
                            seconds / 3600,
                            seconds / 60 % 60,
                            seconds % 60
                        )
                    }
                } else {
                    formatted_time(value, step < 1_000)
                };
                (self.fraction(value), label)
            })
            .collect()
    }
}

pub(super) fn display_time(us: i64) -> String {
    formatted_time(us, us % 1_000 != 0)
}
fn formatted_time(us: i64, micros: bool) -> String {
    let sign = if us < 0 { "−" } else { "" };
    let ms = us.unsigned_abs() / 1000;
    let seconds = ms / 1000;
    let sub = if micros {
        format!("{:06}", us.unsigned_abs() % 1_000_000)
    } else {
        format!("{:03}", ms % 1000)
    };
    if seconds < 60 {
        format!("{sign}{seconds}.{sub} s")
    } else if seconds < 3600 {
        format!("{sign}{}:{:02}.{sub}", seconds / 60, seconds % 60)
    } else {
        format!(
            "{sign}{}:{:02}:{:02}.{sub}",
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scrollbar_preserves_zoom_and_reaches_both_ends_of_extreme_clocks() {
        for total in [
            Span::from(-900_000..7_500_000),
            Span::from(i64::MIN..i64::MAX),
        ] {
            let zoomed = total.zoom(total, 1_000_000., 0.3);
            assert_eq!(zoomed.scroll_to(total, 0.).start, total.start);
            assert_eq!(zoomed.scroll_to(total, 1.).end, total.end);
            let middle = zoomed.scroll_to(total, 0.5);
            assert_eq!(middle.duration(), zoomed.duration());
            assert_eq!(middle.scroll_position(total), 0.5);
            assert_eq!(total.scroll_to(total, 1.), total);
        }
    }
    #[test]
    fn zoom_keeps_pointer_at_the_same_time_and_pan_stays_in_source() {
        let all = Span::from(-5_000..1_800_000_000);
        let zoomed = all.zoom(all, 4., 0.25);
        assert!(zoomed.at(0.25).abs_diff(all.at(0.25)) <= 1);
        assert_eq!(zoomed.pan(all, -100.).start, all.start);
        assert_eq!(zoomed.pan(all, 100.).end, all.end);
        assert_eq!(zoomed.zoom(all, 0.1, 0.), all);
        assert_eq!(display_time(1_795_000_000), "29:55.000");
    }
    #[test]
    fn ticks_fit_extremes_and_submillisecond_intervals() {
        let all = Span::from(i64::MIN..i64::MAX);
        assert_eq!(all.at(0.), i64::MIN);
        assert_eq!(all.at(1.), i64::MAX);
        for span in [
            all,
            Span::from(-250..750),
            Span::from(1_795_000_000..1_795_001_000),
            Span::from(0..1_800_000_000),
        ] {
            let ticks = span.ticks(1200.);
            assert!(ticks.len() <= 13);
            assert!(
                ticks
                    .windows(2)
                    .all(|p| p[0].0 < p[1].0 && p[0].1 != p[1].1)
            );
        }
    }
}
