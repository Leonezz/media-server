use std::collections::VecDeque;

use bytes::Bytes;

use crate::{Mp3Frame, MpegVersion};

use super::{DecodeError, SourceSegment};

#[derive(Clone)]
struct Slot {
    /// A bounded copy so that a slice cannot pin an entire input file.
    bytes: Bytes,
    offset: usize,
    age: usize,
}

#[derive(Default, Clone)]
pub(super) struct Reservoir {
    slots: VecDeque<Slot>,
    size: usize,
}

fn limit(frame: &Mp3Frame) -> usize {
    if frame.config().version() == MpegVersion::Mpeg1 {
        511
    } else {
        255
    }
}

impl Reservoir {
    pub(super) fn prime(&mut self, frame: &Mp3Frame) {
        self.push(frame, limit(frame));
    }

    /// Back-pointers always address whole bytes. After decoding, neither
    /// the part2_3 data already used nor its partial last byte may be reused.
    pub(super) fn commit(&mut self, frame: &Mp3Frame, used: usize) {
        let available =
            usize::from(frame.side_info.main_data_begin) + frame.main_data_and_ancillary.len();
        self.push(frame, limit(frame).min(available - used));
    }

    fn push(&mut self, frame: &Mp3Frame, cap: usize) {
        let tail = &frame.main_data_and_ancillary;
        let keep = tail.len().min(cap);
        let mut drop = (self.size + keep).saturating_sub(cap);
        self.size = (self.size + keep).min(cap);
        while drop > 0 {
            let first = self
                .slots
                .front_mut()
                .expect("drop is bounded by reservoir size");
            if first.bytes.len() <= drop {
                drop -= first.bytes.len();
                self.slots.pop_front();
            } else {
                first.bytes = first.bytes.slice(drop..);
                first.offset += drop;
                break;
            }
        }
        for slot in &mut self.slots {
            slot.age += 1;
        }
        if keep > 0 {
            self.slots.push_back(Slot {
                bytes: Bytes::copy_from_slice(&tail[tail.len() - keep..]),
                offset: frame.frame_len() - keep,
                age: 1,
            });
        }
    }

    pub(super) fn gather(
        &self,
        frame: &Mp3Frame,
    ) -> Result<(Bytes, Vec<SourceSegment>), DecodeError> {
        let required = usize::from(frame.side_info.main_data_begin);
        if required > limit(frame) {
            return Err(DecodeError::InvalidFrame);
        }
        if required > self.size {
            return Err(DecodeError::MissingReservoir {
                required,
                available: self.size,
            });
        }
        let bits: usize = frame
            .side_info
            .granules
            .iter()
            .flatten()
            .flatten()
            .map(|g| usize::from(g.part2_3_length))
            .sum();
        let count = bits.div_ceil(8);
        let tail = &frame.main_data_and_ancillary;
        if count > required + tail.len() {
            return Err(DecodeError::InvalidFrame);
        }
        let mut out = Vec::with_capacity(count);
        let mut segments = Vec::new();
        let mut skip = self.size - required;
        for slot in &self.slots {
            if out.len() == count {
                break;
            }
            if skip >= slot.bytes.len() {
                skip -= slot.bytes.len();
                continue;
            }
            let start = slot.offset + skip;
            let take = (slot.bytes.len() - skip).min(count - out.len());
            segments.push(SourceSegment {
                frames_back: slot.age,
                frame_bytes: start..start + take,
                main_data_bytes: out.len()..out.len() + take,
            });
            out.extend_from_slice(&slot.bytes[skip..skip + take]);
            skip = 0;
        }
        if out.len() < count {
            let start = frame.frame_len() - tail.len();
            let take = count - out.len();
            segments.push(SourceSegment {
                frames_back: 0,
                frame_bytes: start..start + take,
                main_data_bytes: out.len()..count,
            });
            out.extend_from_slice(&tail[..take]);
        }
        Ok((out.into(), segments))
    }
}
