//! RFC 9559 §§10.3 and 11. The cluster is in segment ticks, only
//! the relative offset and BlockDuration are in track ticks. Keep PTS
//! signed through the final conversion. Never synthesize a decode clock.
use matroska_formats::{Frames, Track};

use crate::{ClockDomain, FrameTime, audio::recorded::Audible};

use super::{Fault, Result};

fn samples(ns: u64, rate: u32) -> u64 {
    let count = (u128::from(ns) * u128::from(rate) + u128::from(NS / 2)) / u128::from(NS);
    u64::try_from(count).unwrap_or(u64::MAX)
}

/// CodecDelay establishes the presentation origin. An equivalent Opus
/// pre-skip describes the same priming region and cannot be added to it.
#[derive(Default)]
pub(super) struct Priming {
    remaining: Option<u64>,
}

impl Priming {
    pub fn apply(
        &mut self,
        span: &mut Audible,
        delay_ns: u64,
        opus_skip: u16,
        stamp: Option<FrameTime>,
    ) {
        let skip = self
            .remaining
            .get_or_insert_with(|| samples(delay_ns, span.rate()).max(u64::from(opus_skip)));
        let negative = stamp.filter(|t| t.elapsed_ticks < 0).map_or(0, |t| {
            samples(t.elapsed_ticks.unsigned_abs() as u64, span.rate())
        });
        span.skip(negative.max(*skip));
        *skip = skip.saturating_sub(u64::from(span.count()));
    }
}

/// Positive padding belongs to the tail of the entire block. Negative
/// padding starts at the first frame. A lace boundary may fall inside it.
pub(super) fn discard(records: &mut super::Records, count: usize, ns: i64) {
    if ns == 0 {
        return;
    }
    let last = records.samples.len();
    let mut left = None;
    for n in 0..count {
        let index = if ns > 0 {
            last - 1 - n
        } else {
            last - count + n
        };
        let Some(span) = records.samples[index]
            .as_mut()
            .and_then(|s| s.audible.as_mut())
        else {
            break;
        };
        let available = left.unwrap_or_else(|| samples(ns.unsigned_abs(), span.rate()));
        if ns > 0 {
            span.trim_end(available);
        } else {
            span.skip(available);
        }
        if available <= u64::from(span.count()) {
            break;
        }
        left = Some(available - u64::from(span.count()));
    }
}

pub(super) const NS: u32 = 1_000_000_000;

fn scale(ticks: i128, segment: u64, track: f64) -> Result<i128> {
    let ns = ticks
        .checked_mul(i128::from(segment))
        .ok_or(Fault::Timestamp)?;
    if track == 1. {
        return Ok(ns);
    }
    let scaled = (ns as f64 * track).round();
    if !scaled.is_finite() || scaled.abs() >= i64::MAX as f64 {
        return Err(Fault::Timestamp);
    }
    Ok(scaled as i128)
}

/// RFC 9559 §10.3.5 requires contiguous decoded samples within a lace.
/// Carry the fractional nanoseconds across packet boundaries, rounding
/// the cumulative sample count only once at each timestamp.
#[derive(Default)]
struct SampleClock {
    rate: u32,
    remainder: u64,
}

impl SampleClock {
    fn advance(&mut self, span: Audible) -> u64 {
        if self.rate != span.rate() {
            self.rate = span.rate();
            self.remainder = u64::from(self.rate / 2);
        }
        // Audible has a nonzero rate. Even u32::MAX samples scaled by
        // 10^9, plus a fraction smaller than the rate, fit in u64.
        let rate = u64::from(self.rate);
        let scaled = u64::from(span.count()) * u64::from(NS) + self.remainder;
        self.remainder = scaled % rate;
        scaled / rate
    }
}

pub(super) struct BlockClock {
    first: i128,
    declared: Option<u64>,
    default_ns: Option<u64>,
    count: u64,
    elapsed: Option<u64>,
    samples: SampleClock,
}

#[derive(Clone, Copy)]
pub(super) struct Stamp {
    pub time: Option<FrameTime>,
    pub duration_ns: Option<u64>,
}

impl BlockClock {
    pub fn new(cluster: u64, segment: u64, track: &Track, data: &Frames) -> Result<Self> {
        let base = i128::from(cluster)
            .checked_mul(i128::from(segment))
            .ok_or(Fault::Timestamp)?;
        let delta = scale(
            i128::from(data.block.timestamp),
            segment,
            track.timestamp_scale,
        )?;
        let first = base
            .checked_add(delta)
            .and_then(|n| n.checked_sub(i128::from(track.codec_delay_ns)))
            .ok_or(Fault::Timestamp)?;
        let declared = data
            .duration_ticks
            .map(|n| {
                let v = scale(i128::from(n), segment, track.timestamp_scale)?;
                u64::try_from(v).map_err(|_| Fault::Timestamp)
            })
            .transpose()?;
        Ok(Self {
            first,
            declared,
            default_ns: track.default_duration_ns,
            count: data.block.frames.len() as u64,
            elapsed: Some(0),
            samples: SampleClock::default(),
        })
    }

    fn duration(&mut self, index: usize, packet: Option<Audible>) -> Option<u64> {
        // The container specifies the end of the entire block. It cannot
        // place an intermediate packet with a known sample clock.
        if index + 1 == self.count as usize
            && let (Some(total), Some(elapsed)) = (self.declared, self.elapsed)
            && let Some(remaining) = total.checked_sub(elapsed)
        {
            return Some(remaining);
        }
        if let Some(span) = packet {
            return Some(self.samples.advance(span));
        }
        self.samples = SampleClock::default();
        if let Some(total) = self.declared {
            let bound = |i: usize| (u128::from(total) * i as u128 / u128::from(self.count)) as u64;
            return Some(bound(index + 1) - bound(index));
        }
        self.default_ns
    }

    /// An absent duration makes the start of following frames unknown.
    /// Never repeat the block PTS for all frames.
    pub fn next(&mut self, index: usize, packet: Option<Audible>) -> Result<Stamp> {
        let duration_ns = self.duration(index, packet);
        let time = self
            .elapsed
            .map(|offset| {
                let ns = self
                    .first
                    .checked_add(i128::from(offset))
                    .ok_or(Fault::Timestamp)?;
                let signed = i64::try_from(ns).map_err(|_| Fault::Timestamp)?;
                Ok(FrameTime {
                    domain: ClockDomain::MediaPts { timescale: NS },
                    // Unsigned clock labels begin at zero. elapsed_ticks carries
                    // the complete signed PTS including negative preroll.
                    ticks: signed.max(0) as u64,
                    elapsed_ticks: ns,
                    numerator: 1,
                    denominator: NS,
                })
            })
            .transpose()?;
        self.elapsed = match (self.elapsed, duration_ns) {
            (Some(t), Some(d)) => Some(t.checked_add(d).ok_or(Fault::Timestamp)?),
            _ => None,
        };
        Ok(Stamp { time, duration_ns })
    }
}
