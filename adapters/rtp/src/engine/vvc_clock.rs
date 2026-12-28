//! RFC 9328 §4.1 timestamps are sampling (presentation) times. A DON
//! establishes decoding order, not a decoding clock. Build a local DTS
//! schedule only after depacketization, without sorting the pictures.
use super::{
    RtpBufferItem, RtpBufferVideoItem, RtpIngestFrame, RtpIngestOutput, RtpIngestTrackEngine,
};
use crate::RtpMediaClock;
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
    fn bytes(&self) -> usize {
        let mut n = size_of_val(self);
        for f in self.config.iter().chain([&self.video]) {
            n = n
                .saturating_add(f.frame.retained_bytes())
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

enum Phase {
    Priming {
        depth: usize,
        queued: Vec<(i128, Picture)>,
        bytes: usize,
    },
    Playing {
        shift: i128,
        last: i128,
    },
    DiscardUntilRefresh,
}

pub(super) struct Clock {
    source: RtpMediaClock,
    rate: u64,
    // The K as-yet unconsumed sampling instants, in increasing order.
    instants: Vec<i128>,
    phase: Phase,
}

impl Clock {
    fn new(timestamp: u32, origin_ns: u64, rate: u64, depth: usize) -> Self {
        Self {
            source: RtpMediaClock::new(timestamp, origin_ns),
            rate,
            instants: Vec::new(),
            phase: Phase::Priming {
                depth,
                queued: Vec::new(),
                bytes: 0,
            },
        }
    }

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
        let mut next = self.source;
        if timestamp.wrapping_sub(next.previous) == 1 << 31 {
            return Err(RtpError::VvcPresentationTime);
        }
        let tick = next
            .extend(timestamp)
            .ok_or(RtpError::VvcPresentationTime)?;
        let pos = match self.instants.binary_search(&tick) {
            Ok(_) => return Err(RtpError::VvcPresentationTime),
            Err(pos) => pos,
        };
        match &mut self.phase {
            Phase::Priming {
                depth: k,
                queued,
                bytes,
            } => {
                let total = bytes.saturating_add(picture.bytes());
                if total > MAX_PREROLL_BYTES {
                    return Err(RtpError::ReorderCapacity);
                }
                // Validate the entire presentation and decode range before
                // admitting an AU. A BYE may follow any prefix, even at an
                // origin close to the end of the nanosecond clock.
                let lo = tick.min(self.instants.first().copied().unwrap_or(tick));
                let hi = tick.max(self.instants.last().copied().unwrap_or(tick));
                next.time_ns(2 * (hi - lo), self.rate)
                    .ok_or(RtpError::VvcPresentationTime)?;
                *bytes = total;
                *k = (*k).max(depth);
                if queued.is_empty() {
                    // Publish the first valid configuration immediately: the
                    // sender may wait for DESCRIBE before sending more AUs.
                    picture.configure(self.source.origin_ns, out);
                }
                self.instants.insert(pos, tick);
                queued.push((tick, picture));
                self.source = next;
                if queued.len() > *k {
                    self.start(out);
                }
            }
            Phase::Playing { shift, last } => {
                let first = tick.min(self.instants.first().copied().unwrap_or(tick));
                if first <= *last {
                    return Err(RtpError::VvcPresentationTime);
                }
                let pts = next
                    .time_ns(tick + *shift, self.rate)
                    .ok_or(RtpError::VvcPresentationTime)?;
                let dts = next
                    .time_ns(first + *shift, self.rate)
                    .ok_or(RtpError::VvcPresentationTime)?;
                self.source = next;
                self.instants.insert(pos, tick);
                self.instants.remove(0);
                *last = first;
                picture.emit(pts, dts, out);
            }
            Phase::DiscardUntilRefresh => unreachable!(),
        }
        Ok(())
    }

    // After K+1 AUs their earliest sampling instant cannot be preceded
    // by any future picture: that picture would overtake K+1 predecessors.
    // Reserve the span of these K+1 instants before presentation. Use the
    // first K instants for decode priming, then consume one minimum per AU.
    // At EOF a short sequence supplies its entire set of instants instead.
    pub fn start(&mut self, out: &mut RtpIngestOutput) {
        if !self.pending() {
            return;
        }
        let lo = self.instants[0];
        let hi = *self.instants.last().expect("nonempty preroll");
        let shift = (hi - lo) - lo;
        let time = |t| self.source.time_ns(t, self.rate);
        let Phase::Priming { queued, .. } =
            std::mem::replace(&mut self.phase, Phase::Playing { shift, last: lo })
        else {
            unreachable!()
        };
        for ((tick, picture), dt) in queued.into_iter().zip(&self.instants) {
            picture.emit(
                time(tick + shift).expect("checked preroll"),
                time(*dt - lo).expect("checked preroll"),
                out,
            );
        }
        self.instants.remove(0);
    }
}

pub(super) struct Stamp {
    timestamp: u32,
    sequence: u16,
    ssrc: u32,
    pt: u8,
    depth: usize,
}

impl RtpIngestTrackEngine {
    pub(super) fn source_end_ns(&self) -> u64 {
        // Account for one RTP tick between successive decode epochs. Keep
        // the existing shared anchor policy on non-reordered tracks.
        let offset = if self.video_schedule.is_some() {
            self.latest_pts_ns
                .saturating_add(1_000_000_000_u64.div_ceil(self.clock_rate))
        } else {
            self.latest_pts_ns
        };
        self.timestamp_offset_ns.max(offset)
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
        (depth > 0 || self.video_schedule.is_some()).then_some(Stamp {
            timestamp: h.timestamp,
            sequence: h.sequence_number,
            ssrc: h.ssrc,
            pt: h.payload_type(),
            depth,
        })
    }

    pub(super) fn schedule_picture(
        &mut self,
        stamp: Stamp,
        config: Option<RtpIngestFrame>,
        video: RtpIngestFrame,
        out: &mut RtpIngestOutput,
    ) {
        let start = out.frames.len();
        if let Err(error) = self.admit_picture(&stamp, Picture { config, video }, out) {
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
        stamp: &Stamp,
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
        let mut origin = self.timestamp_offset_ns;
        if origin == u64::MAX && self.retired_source.is_some() {
            return Err(RtpError::VvcPresentationTime);
        }
        if self.clock.is_some() || self.video_schedule.is_some() {
            origin = origin.max(
                self.latest_pts_ns
                    .checked_add(1_000_000_000_u64.div_ceil(self.clock_rate))
                    .ok_or(RtpError::VvcPresentationTime)?,
            );
        }
        let clock = self.video_schedule.insert(Box::new(Clock::new(
            stamp.timestamp,
            origin,
            self.clock_rate,
            stamp.depth,
        )));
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
