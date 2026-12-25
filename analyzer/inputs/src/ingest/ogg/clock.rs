//! RFC 7845 §§4.2–4.5. Page granules are the end of the last
//! completed packet. The first page can have a nonzero origin, and
//! the final page can end inside a packet. Neither trims decoder input.
use codec_opus::OPUS_SAMPLE_RATE_HZ as RATE;

use crate::{ClockDomain, FrameTime, audio::recorded::Audible};

use super::Fault;

pub(super) struct Clock {
    next: Option<u64>,
    pre_skip: u16,
    remaining: u32,
}

impl Clock {
    pub fn new(pre_skip: u16) -> Self {
        Self {
            next: None,
            pre_skip,
            remaining: pre_skip.into(),
        }
    }

    pub fn page(&mut self, granule: u64, end: bool, samples: u64) -> Result<Timeline, Fault> {
        let invalid = || Fault::Granule { granule, samples };
        let first = self.next.is_none();
        let start = self.next.unwrap_or_else(|| granule.saturating_sub(samples));
        let decoded_end = start.checked_add(samples).ok_or_else(invalid)?;
        // A cropped stream with no preceding page may start above zero.
        // Later granules must agree exactly with the packet clock, except
        // for a backwards trim on the EOS page.
        if granule > i64::MAX as u64
            || granule < start
            || granule > decoded_end
            || (!end && granule != decoded_end)
            || (first && end && granule < u64::from(self.pre_skip))
        {
            return Err(invalid());
        }
        let skip = self.remaining;
        self.remaining = self
            .remaining
            .saturating_sub(samples.min(u32::MAX.into()) as u32);
        self.next = Some(granule);
        Ok(Timeline {
            offset: start,
            end: granule,
            pre_skip: self.pre_skip,
            remaining: skip,
        })
    }
}

pub(super) struct Timeline {
    offset: u64,
    end: u64,
    pre_skip: u16,
    remaining: u32,
}

impl Timeline {
    pub fn take(&mut self, span: &mut Audible) -> Result<FrameTime, Fault> {
        let start = self.offset;
        self.offset += u64::from(span.count());
        let elapsed_ticks = i128::from(start) - i128::from(self.pre_skip);
        let t = FrameTime {
            domain: ClockDomain::MediaPts { timescale: RATE },
            ticks: start.saturating_sub(u64::from(self.pre_skip)),
            elapsed_ticks,
            numerator: 1,
            denominator: RATE,
        };
        if t.checked_micros().is_none() {
            return Err(Fault::Granule {
                granule: start,
                samples: span.count().into(),
            });
        }
        span.skip(u64::from(self.remaining));
        self.remaining = self.remaining.saturating_sub(span.count());
        span.trim_end(self.offset.saturating_sub(self.end));
        Ok(t)
    }
}
