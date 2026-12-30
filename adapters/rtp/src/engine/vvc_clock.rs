//! RFC 9328 §4.1 timestamps are sampling (presentation) times. A DON
//! establishes decoding order, not a decoding clock. Build a local DTS
//! schedule only after depacketization, without sorting the pictures.
use super::{
    RtpBufferItem, RtpBufferVideoItem, RtpIngestFrame, RtpIngestOutput, RtpIngestTrackEngine,
};
use crate::RtpMediaClock;
use codec_common::video::VideoFrameUnit;
use codec_vvc::{
    VvcAccessUnit,
    access::{VvcHrdClock, VvcHrdTime},
};
use media_core::MediaFrame;
use rtp_formats::errors::RtpError;
use std::mem::size_of_val;

// The SPS bounds the *number* of outstanding pictures (§7.4.5), not
// their compressed size. Charge the shared configuration and provenance
// conservatively even when more than one picture refers to the same bytes.
const MAX_PREROLL_BYTES: usize = 32 * 1024 * 1024;

struct Picture {
    config: Option<RtpIngestFrame>,
    video: RtpIngestFrame,
}

impl Picture {
    fn unit(&self) -> Option<&VvcAccessUnit<()>> {
        match &self.video.frame {
            MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            } => Some(unit),
            _ => None,
        }
    }

    fn bytes(&self) -> usize {
        let mut n = size_of_val(self);
        for f in self.config.iter().chain([&self.video]) {
            n = n
                .saturating_add(f.frame.retained_bytes())
                .saturating_add(f.origins.retained_bytes())
                .saturating_add(f.packet_sequences.as_deref().map_or(0, size_of_val))
                .saturating_add(f.vvc_aps_sources.as_deref().map_or(0, size_of_val));
        }
        n
    }

    fn configure(&mut self, dts: u64, out: &mut RtpIngestOutput) {
        if let Some(mut config) = self.config.take() {
            config.frame.set_decode_timestamp_ns(dts);
            out.inband_config_updated = true;
            out.frames.push(config);
        }
    }

    fn emit(mut self, pts: u64, dts: u64, out: &mut RtpIngestOutput) {
        self.configure(dts, out);
        self.video.frame.set_presentation_timestamp_ns(pts);
        self.video.frame.set_decode_timestamp_ns(dts);
        out.frames.push(self.video);
    }
}

#[derive(Clone, Copy)]
struct Timeline {
    shift: i128,
    last: i128,
}

#[derive(Clone, Copy)]
enum Anchor {
    Initial,
    Replacement,
    Continuing(Timeline),
}

impl Anchor {
    /// The translation is immutable once we have released a picture.
    fn translation(self, times: &[i128], count: usize) -> Option<i128> {
        let lo = times[0];
        let span = times[times.len() - 1] - lo;
        match self {
            Self::Continuing(previous) => {
                // Growing the window uses only the unassigned decode ticks.
                (lo - previous.last >= count as i128).then_some(previous.shift)
            }
            // Successive SSRCs have no common RTP epoch. next_decode_ns
            // already reserves a tick. Use the new sampling interval once
            // known, keeping that minimum for a single-picture source.
            Self::Replacement if times.len() > 1 => Some(span - lo + (times[1] - lo - 1)),
            Self::Initial | Self::Replacement => Some(span - lo),
        }
    }
}

// The initial BP/PT pair fixes the offset between the first sampling
// timestamp and removal zero. Keep using the RTP epoch for *every* PTS,
// including when a later SEI disagrees with its sender (RFC 9328 §4.1).
struct Signalled {
    clock: VvcHrdClock,
    shift: i128,
    last: Option<i128>,
    released: Option<i128>,
}

impl Signalled {
    fn begin<T>(unit: &VvcAccessUnit<T>, rate: u64) -> Option<Box<Self>> {
        let mut clock = VvcHrdClock::default();
        let first = clock.observe(unit).ok()??;
        Some(Box::new(Self {
            clock,
            shift: Self::ticks(first, first.output, rate),
            last: None,
            released: None,
        }))
    }

    fn anchor(
        &self,
        mut source: RtpMediaClock,
        picture: &Picture,
        rate: u64,
        replacing: bool,
    ) -> Option<RtpMediaClock> {
        if replacing && let Some((num, den)) = picture.unit()?.fixed_frame_interval() {
            // As in Anchor::Replacement, next_decode_ns has already reserved
            // one tick. Here the new fixed cadence is known before the
            // second picture arrives.
            let step = (i128::from(num) * i128::from(rate) + i128::from(den) / 2) / i128::from(den);
            source.origin_ns = source.time_ns(step.max(1) - 1, rate)?;
        }
        source.time_ns(self.shift, rate)?;
        Some(source)
    }

    // Absolute distances from the BP origin avoid cumulative rounding.
    fn ticks(time: VvcHrdTime, delay: u64, rate: u64) -> i128 {
        let scale = i128::from(time.time_scale);
        (i128::from(delay) * i128::from(time.num_units_in_tick) * i128::from(rate) + scale / 2)
            / scale
    }

    fn decode_tick(&mut self, picture: &Picture, tick: i128, rate: u64) -> Option<i128> {
        let Some(last) = self.last else {
            // begin() has already observed this AU.
            return Some(-self.shift);
        };
        let time = self.clock.observe(picture.unit()?).ok()??;
        // Compare absolute offsets from the first sampling instant. A
        // mismatch in either direction would let the clocks drift apart.
        // Continue on RTP time alone instead of retiming this picture.
        if Self::ticks(time, time.output, rate).abs_diff(tick + self.shift) > 1 {
            return None;
        }
        let dt = Self::ticks(time, time.removal, rate) - self.shift;
        // Independently rounded RTP instants can precede removal by one
        // tick. Do not move a PTS to make an incompatible schedule fit.
        (dt <= tick + 1 && dt.min(tick) > last).then_some(dt.min(tick))
    }
}

enum Phase {
    Signalled(Box<Signalled>),
    Priming {
        anchor: Anchor,
        queued: Vec<(i128, Picture)>,
        bytes: usize,
    },
    Playing(Timeline),
    DiscardUntilRefresh,
}

impl Phase {
    fn priming(anchor: Anchor) -> Self {
        Self::Priming {
            anchor,
            queued: Vec::new(),
            bytes: 0,
        }
    }
}

pub(super) struct Clock {
    source: RtpMediaClock,
    rate: u64,
    // The K as-yet unconsumed sampling instants, in increasing order.
    instants: Vec<i128>,
    phase: Phase,
}

impl Clock {
    pub fn pending(&self) -> bool {
        matches!(&self.phase, Phase::Priming { queued, .. } if !queued.is_empty())
    }

    pub fn visit(&self, visit: &mut dyn FnMut(u32)) {
        if let Phase::Priming { queued, .. } = &self.phase {
            for (_, picture) in queued {
                for f in picture.config.iter().chain([&picture.video]) {
                    if let Some(ts) = f.packet_timestamp {
                        visit(ts);
                    }
                    for source in f.vvc_aps_sources.iter().flat_map(|s| s.iter()) {
                        visit(source.timestamp);
                    }
                }
            }
        }
    }

    fn discard(&mut self) {
        self.instants.clear();
        self.phase = Phase::DiscardUntilRefresh;
    }

    fn push(
        &mut self,
        timestamp: u32,
        depth: usize,
        mut picture: Picture,
        out: &mut RtpIngestOutput,
    ) -> Result<(), RtpError> {
        if self.pending() && self.instants.len() > depth {
            // A shorter window may close an unfinished priming period.
            self.start(out);
        }
        let mut next = self.source;
        if timestamp.wrapping_sub(next.previous) == 1 << 31 {
            return Err(RtpError::VvcPresentationTime);
        }
        let tick = next
            .extend(timestamp)
            .ok_or(RtpError::VvcPresentationTime)?;
        let mut pos = match self.instants.binary_search(&tick) {
            Ok(_) => return Err(RtpError::VvcPresentationTime),
            Err(pos) => pos,
        };
        // Apply the new bound to this AU. It can overtake at most
        // `depth` of the previous unconsumed presentation instants.
        let mut skip = self.instants.len().saturating_sub(depth);
        if pos < skip {
            return Err(RtpError::VvcPresentationTime);
        }
        if let Phase::Signalled(hrd) = &mut self.phase {
            if hrd.released.is_some_and(|old| tick <= old) {
                return Err(RtpError::VvcPresentationTime);
            }
            if let Some(dt) = hrd.decode_tick(&picture, tick, self.rate) {
                let pts = next
                    .time_ns(tick + hrd.shift, self.rate)
                    .ok_or(RtpError::VvcPresentationTime)?;
                let dts = next
                    .time_ns(dt + hrd.shift, self.rate)
                    .ok_or(RtpError::VvcPresentationTime)?;
                self.instants.insert(pos, tick);
                if self.instants.len() > depth {
                    let count = self.instants.len() - depth;
                    hrd.released = Some(self.instants[count - 1]);
                    self.instants.drain(..count);
                }
                hrd.last = Some(dt);
                self.source = next;
                picture.emit(pts, dts, out);
                return Ok(());
            }
            // Lost or inapplicable timing cannot be extrapolated. Continue
            // from the original RTP translation, retaining only instants
            // still available for assigning strictly increasing DTS.
            let last = hrd.last.expect("first removal is always available");
            let last = last.max(hrd.released.unwrap_or(last));
            self.phase = Phase::Playing(Timeline {
                shift: hrd.shift,
                last,
            });
            let expired = self.instants.partition_point(|&t| t <= last);
            self.instants.drain(..expired);
            pos = pos
                .checked_sub(expired)
                .ok_or(RtpError::VvcPresentationTime)?;
            skip = self.instants.len().saturating_sub(depth);
        }
        if let Phase::Playing(previous) = self.phase
            && depth > self.instants.len()
        {
            // Grow the window without resetting the RTP epoch. Retain the
            // unused instants, but queue only the newly arrived pictures.
            self.phase = Phase::priming(Anchor::Continuing(previous));
        }
        match &mut self.phase {
            Phase::Priming {
                anchor,
                queued,
                bytes,
            } => {
                let total = bytes.saturating_add(picture.bytes());
                if total > MAX_PREROLL_BYTES {
                    return Err(RtpError::ReorderCapacity);
                }
                // BYE may terminate any prefix. Check both ends before
                // committing, including the ticks needed to grow a window.
                self.instants.insert(pos, tick);
                let hi = self.instants[self.instants.len() - 1];
                if anchor
                    .translation(&self.instants, queued.len() + 1)
                    .and_then(|shift| next.time_ns(hi + shift, self.rate))
                    .is_none()
                {
                    self.instants.remove(pos);
                    return Err(RtpError::VvcPresentationTime);
                }
                *bytes = total;
                if queued.is_empty() && !matches!(anchor, Anchor::Continuing(_)) {
                    // Publish the first valid configuration immediately: the
                    // sender may wait for DESCRIBE before sending more AUs.
                    picture.configure(self.source.origin_ns, out);
                }
                queued.push((tick, picture));
                self.source = next;
                if self.instants.len() > depth {
                    self.start(out);
                }
            }
            Phase::Playing(timeline) => {
                // Discard surplus decode instants on a depth reduction.
                // Keep the PTS translation constant for the entire SSRC.
                let first = tick.min(self.instants.get(skip).copied().unwrap_or(tick));
                if first <= timeline.last {
                    return Err(RtpError::VvcPresentationTime);
                }
                let pts = next
                    .time_ns(tick + timeline.shift, self.rate)
                    .ok_or(RtpError::VvcPresentationTime)?;
                let dts = next
                    .time_ns(first + timeline.shift, self.rate)
                    .ok_or(RtpError::VvcPresentationTime)?;
                self.source = next;
                self.instants.insert(pos, tick);
                self.instants.drain(..=skip);
                timeline.last = first;
                picture.emit(pts, dts, out);
            }
            Phase::DiscardUntilRefresh | Phase::Signalled(_) => unreachable!(),
        }
        Ok(())
    }

    // After K+1 AUs their earliest sampling instant cannot be preceded
    // by any future picture: that picture would overtake K+1 predecessors.
    // Reserve the span of these K+1 instants before presentation. Use the
    // first K instants for decode priming, then consume one minimum per AU.
    // At EOF a short sequence supplies its entire set of instants instead.
    pub fn start(&mut self, out: &mut RtpIngestOutput) {
        let Phase::Priming { anchor, queued, .. } = &mut self.phase else {
            return;
        };
        if queued.is_empty() {
            return;
        }
        let lo = self.instants[0];
        let count = queued.len();
        let shift = anchor
            .translation(&self.instants, count)
            .expect("checked preroll");
        let time = |t| self.source.time_ns(t, self.rate).expect("checked preroll");
        let span = self.instants[self.instants.len() - 1] - lo;
        for (i, (tick, picture)) in queued.drain(..).enumerate() {
            let dt = match *anchor {
                // The last DTS must not pass the earliest sampling instant.
                // Divide the gap once, from fixed endpoints, without drift.
                Anchor::Continuing(previous) => {
                    previous.last + (lo - previous.last) * (i as i128 + 1) / count as i128
                }
                Anchor::Initial | Anchor::Replacement => self.instants[i] - span,
            };
            picture.emit(time(tick + shift), time(dt + shift), out);
        }
        self.phase = Phase::Playing(Timeline { shift, last: lo });
        self.instants.remove(0);
    }
}

pub(super) struct Stamp {
    timestamp: u32,
    sequence: u16,
    ssrc: u32,
    pt: u8,
    depth: usize,
    initial: Option<Box<Signalled>>,
}

impl RtpIngestTrackEngine {
    fn next_decode_ns(&self) -> u64 {
        self.timestamp_offset_ns.max(
            self.latest_pts_ns
                .saturating_add(1_000_000_000_u64.div_ceil(self.clock_rate)),
        )
    }

    /// Return the presentation anchor and the earliest new decode epoch.
    /// Only two unscheduled sources may share their boundary instant. The
    /// first AU of the new SSRC decides which anchor applies.
    pub(super) fn source_boundary_ns(&self) -> (u64, Option<u64>) {
        let dts = self.primary_ssrc().map(|_| self.next_decode_ns());
        let offset = if self.video_schedule.is_some() {
            self.next_decode_ns()
        } else {
            self.timestamp_offset_ns.max(self.latest_pts_ns)
        };
        (offset, dts)
    }

    pub(super) fn flush_video_schedule(&mut self, out: &mut RtpIngestOutput) {
        if let Some(clock) = &mut self.video_schedule {
            let start = out.frames.len();
            clock.start(out);
            self.observe_output(&out.frames[start..]);
        }
    }

    pub(super) fn reorder_stamp(&self, item: &RtpBufferItem) -> Option<Stamp> {
        let RtpBufferItem::Video(RtpBufferVideoItem::Vvc(vvc)) = item else {
            return None;
        };
        let tid = vvc.unit.operating_point().highest_tid();
        let depth = vvc
            .unit
            .config()
            .sequence()
            .dpb_for_tid(tid)
            .map_or(0, |p| usize::from(p.dpb_max_num_reorder_pics));
        let h = &vvc.rtp_header;
        let fresh = self.clock.is_none()
            && self
                .video_schedule
                .as_ref()
                .is_none_or(|s| matches!(s.phase, Phase::DiscardUntilRefresh));
        let initial = if fresh && vvc.unit.config().sequence().timing_hrd.is_some() {
            Signalled::begin(&vvc.unit, self.clock_rate)
        } else {
            None
        };
        (depth > 0 || self.video_schedule.is_some() || initial.is_some()).then_some(Stamp {
            initial,
            timestamp: h.timestamp,
            sequence: h.sequence_number,
            ssrc: h.ssrc,
            pt: h.payload_type(),
            depth,
        })
    }

    pub(super) fn schedule_picture(
        &mut self,
        mut stamp: Stamp,
        config: Option<RtpIngestFrame>,
        video: RtpIngestFrame,
        out: &mut RtpIngestOutput,
    ) {
        let start = out.frames.len();
        if let Err(error) = self.admit_picture(&mut stamp, Picture { config, video }, out) {
            // Preserve the valid earlier prefix. Do not expose a dependent
            // picture or a buffered configuration from the failed epoch.
            if let Some(clock) = &mut self.video_schedule {
                clock.start(out);
                clock.discard();
            }
            self.last_inband_config_sig = None;
            self.reject_packet(
                out,
                stamp.ssrc,
                stamp.pt,
                stamp.timestamp,
                stamp.sequence,
                error,
            );
        }
        self.observe_output(&out.frames[start..]);
    }

    fn admit_picture(
        &mut self,
        stamp: &mut Stamp,
        picture: Picture,
        out: &mut RtpIngestOutput,
    ) -> Result<(), RtpError> {
        if let Some(clock) = &mut self.video_schedule {
            if !matches!(clock.phase, Phase::DiscardUntilRefresh) {
                return clock.push(stamp.timestamp, stamp.depth, picture, out);
            }
            if !picture.video.frame.is_video_key_frame() {
                return Err(RtpError::VvcClockNeedsRefresh);
            }
        }
        let (source, phase) = if self.video_schedule.is_none()
            && let Some(source) = self.clock.take()
        {
            // A previous low-delay picture was timestamped directly from
            // this same RTP clock. Its PTS and DTS were equal.
            (
                source,
                Phase::Playing(Timeline {
                    shift: 0,
                    last: source.ticks,
                }),
            )
        } else {
            let replacement = if self.video_schedule.is_some() {
                Some(self.next_decode_ns())
            } else {
                self.source_config.replacement_dts_ns
            };
            let replacing = replacement.is_some();
            let origin = replacement
                .unwrap_or(self.timestamp_offset_ns)
                .max(self.timestamp_offset_ns);
            if origin == u64::MAX && replacing {
                return Err(RtpError::VvcPresentationTime);
            }
            let source = RtpMediaClock::new(stamp.timestamp, origin);
            if let Some(hrd) = stamp.initial.take()
                && let Some(bound) = hrd.anchor(source, &picture, self.clock_rate, replacing)
            {
                (bound, Phase::Signalled(hrd))
            } else {
                let anchor = if replacing {
                    Anchor::Replacement
                } else {
                    Anchor::Initial
                };
                (source, Phase::priming(anchor))
            }
        };
        let clock = self.video_schedule.insert(Box::new(Clock {
            source,
            rate: self.clock_rate,
            instants: Vec::new(),
            phase,
        }));
        clock.push(stamp.timestamp, stamp.depth, picture, out)
    }

    fn observe_output(&mut self, frames: &[RtpIngestFrame]) {
        for f in frames {
            if let MediaFrame::VideoConfig { config, .. } = &f.frame
                && let Some(dims) = config.dimensions()
            {
                self.last_dimensions = Some(dims);
            }
            self.latest_pts_ns = self
                .latest_pts_ns
                .max(f.frame.get_presentation_timestamp_ns());
        }
    }
}
