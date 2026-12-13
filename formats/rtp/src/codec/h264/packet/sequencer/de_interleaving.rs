use super::RtpH264BufferItem;
use crate::{
    codec::h264::{paramters::rfc6184::RtpH264Fmtp, util::don_diff},
    errors::RtpError,
};
use std::{collections::VecDeque, time};
use utils::traits::buffer::GenericSequencer;

#[derive(Debug, Default)]
pub struct RtpH264DeInterleavingParameters {
    pub sprop_interleaving_depth: Option<u64>,
    pub sprop_deint_buf_req: Option<u64>,
    pub sprop_init_buf_time: Option<u64>,
    pub sprop_max_don_diff: Option<u64>,
}

impl From<&RtpH264Fmtp> for RtpH264DeInterleavingParameters {
    fn from(value: &RtpH264Fmtp) -> Self {
        Self {
            sprop_interleaving_depth: value.sprop_interleaving_depth.map(|v| v.into()),
            sprop_deint_buf_req: value.sprop_deint_buf_req,
            sprop_init_buf_time: value.sprop_init_buf_time,
            sprop_max_don_diff: value.sprop_max_don_diff.map(|v| v.into()),
        }
    }
}

// TODO: make deinterleaving buffer also a sequencer
#[derive(Debug)]
pub struct DeInterleavingBuffer {
    parameters: RtpH264DeInterleavingParameters,

    initial_buffering_until: Option<time::Instant>,
    pdon: u64,
    buffer: VecDeque<(i64, RtpH264BufferItem)>,
}
impl DeInterleavingBuffer {
    pub fn new(parameters: RtpH264DeInterleavingParameters) -> Self {
        let initial_buf_time = parameters.sprop_init_buf_time;
        Self {
            parameters,
            initial_buffering_until: initial_buf_time.and_then(|ticks| {
                time::Instant::now().checked_add(time::Duration::from_millis(ticks / 90))
            }),
            pdon: 0,
            buffer: VecDeque::new(),
        }
    }
    fn calculate_abs_don(&mut self) {
        let Some((_, first)) = self.buffer.front() else {
            return;
        };
        let mut prev_don = first.decode_order_number.unwrap();
        let mut absolute = i64::from(prev_don);
        for (abs_don, item) in &mut self.buffer {
            let current = item.decode_order_number.unwrap();
            // A late packet from the previous cycle can precede DON zero.
            absolute += don_diff(prev_don, current);
            *abs_don = absolute;
            prev_don = current;
        }
    }

    fn try_pop_one(&mut self) -> Option<RtpH264BufferItem> {
        if self.buffer.is_empty() {
            return None;
        }

        let mut prev_index = 0;
        let mut prev_min_distance = u64::MAX;
        for (index, (_, item)) in self.buffer.iter().enumerate() {
            let distance = self.pdon_distance(item);
            if distance < prev_min_distance {
                prev_min_distance = distance;
                prev_index = index;
            }
        }

        let item = self.buffer.remove(prev_index).map(|(_, item)| item);
        self.calculate_abs_don();
        item
    }

    fn pdon_distance(&self, item: &RtpH264BufferItem) -> u64 {
        if self.pdon < item.decode_order_number.unwrap() as u64 {
            return item.decode_order_number.unwrap() as u64 - self.pdon;
        }
        65535 - self.pdon + item.decode_order_number.unwrap() as u64 + 1
    }

    fn max_abs_don_item(&self) -> Option<&RtpH264BufferItem> {
        if self.buffer.is_empty() {
            return None;
        }

        let mut prev_index = 0;
        let mut prev_abs_don = 0;
        for (index, (abs_don, _)) in self.buffer.iter().enumerate() {
            if *abs_don > prev_abs_don {
                prev_index = index;
                prev_abs_don = *abs_don;
            }
        }
        Some(&self.buffer[prev_index].1)
    }
}

impl GenericSequencer for DeInterleavingBuffer {
    type In = RtpH264BufferItem;
    type Out = RtpH264BufferItem;
    type Error = RtpError;
    fn enqueue(&mut self, packet: Self::In) -> Result<(), Self::Error> {
        if packet.decode_order_number.is_none() {
            return Err(RtpError::H264SequenceFailed(
                "missing interleaved decoding order number".into(),
            ));
        }
        let limit = self
            .parameters
            .sprop_deint_buf_req
            .unwrap_or(u64::MAX)
            .min(crate::packet::sequencer::ReassemblyBudget::MAX_BYTES as u64);
        let bytes = self
            .buffer
            .iter()
            .map(|(_, item)| item)
            .chain(std::iter::once(&packet))
            .flat_map(|item| item.nal_units.iter())
            .fold(0u64, |total, nal| {
                total.saturating_add(nal.encoded_len() as u64)
            });
        if bytes > limit || self.buffer.len() >= 8192 {
            return Err(RtpError::ReorderCapacity);
        }
        self.buffer.push_back((0, packet));
        self.calculate_abs_don();
        Ok(())
    }

    fn try_dump(&mut self) -> Vec<Self::Out> {
        let mut result = vec![];
        if self.buffer.is_empty() {
            return result;
        }

        if self.initial_buffering_until.is_some()
            && self.buffer.len() as u64 > self.parameters.sprop_interleaving_depth.unwrap_or(1)
        {
            self.initial_buffering_until = None;
        }

        if let Some(max_diff) = self.parameters.sprop_max_don_diff
            && self.initial_buffering_until.is_some()
        {
            let max_abs_don_item = self.max_abs_don_item().unwrap();
            for (_, item) in &self.buffer {
                if don_diff(
                    item.decode_order_number.unwrap(),
                    max_abs_don_item.decode_order_number.unwrap(),
                ) <= max_diff as i64
                {
                    continue;
                }
                self.initial_buffering_until = None;
                break;
            }
        }

        if let Some(initial_buffering_until) = self.initial_buffering_until {
            if time::Instant::now() < initial_buffering_until {
                return result;
            } else {
                self.initial_buffering_until = None;
            }
        }
        while !self.buffer.is_empty() {
            if let Some(max_diff) = self.parameters.sprop_max_don_diff {
                let max_abs_don_item = self.max_abs_don_item().unwrap();
                let mut prev_index = None;
                let mut prev_distance = u64::MAX;
                for (index, (_, item)) in self.buffer.iter().enumerate() {
                    if don_diff(
                        item.decode_order_number.unwrap(),
                        max_abs_don_item.decode_order_number.unwrap(),
                    ) <= max_diff as i64
                    {
                        continue;
                    }
                    let distance = self.pdon_distance(item);
                    if distance < prev_distance {
                        prev_distance = distance;
                        prev_index = Some(index);
                    }
                }

                if let Some(index) = prev_index {
                    let pop_item = self.buffer.remove(index).unwrap().1;
                    result.push(pop_item);
                    self.calculate_abs_don();
                    continue;
                }
            }
            break;
        }
        while self.buffer.len() as u64 > self.parameters.sprop_interleaving_depth.unwrap_or(1) {
            let pop_item = self.try_pop_one().unwrap();
            result.push(pop_item);
            continue;
        }
        if let Some(item) = result.last() {
            self.pdon = item.decode_order_number.unwrap() as u64;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec_h264::nalu::NalUnit;
    use wire_codec::WireDecode;

    #[test]
    fn interleaved_nal_rejects_over_budget_and_wraps_in_both_directions() {
        let mut buffer = DeInterleavingBuffer::new(RtpH264DeInterleavingParameters {
            sprop_deint_buf_req: Some(4),
            sprop_interleaving_depth: Some(1),
            ..Default::default()
        });
        let item = |don| {
            RtpH264BufferItem::new(
                vec![NalUnit::decode_exact(&[0x61, 0x80][..]).unwrap()],
                Default::default(),
                don,
                None,
                None,
                None,
            )
        };
        assert!(buffer.enqueue(item(None)).is_err());
        buffer.enqueue(item(Some(0))).unwrap();
        buffer.enqueue(item(Some(u16::MAX))).unwrap();
        assert_eq!(buffer.buffer[1].0, -1);
        assert!(matches!(
            buffer.enqueue(item(Some(1))),
            Err(RtpError::ReorderCapacity)
        ));
        assert_eq!(buffer.try_dump().len(), 1);
        buffer.enqueue(item(Some(1))).unwrap();
        assert_eq!(buffer.try_dump().len(), 1);
    }
}
