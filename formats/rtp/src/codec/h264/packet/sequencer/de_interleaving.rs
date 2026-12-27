use super::RtpH264BufferItem;
use crate::{
    codec::h264::{paramters::rfc6184::RtpH264Fmtp, util::don_diff},
    errors::RtpError,
};
use std::{
    collections::{BTreeMap, VecDeque},
    ops::Bound::{Excluded, Unbounded},
};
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

/// RFC 6184 §7.2.2. Absolute DON is computed in *arrival* order. Keep a
/// separate circular index for delivery relative to the last batch's PDON.
/// Releasing an item never changes another item's absolute DON.
#[derive(Debug)]
pub struct DeInterleavingBuffer {
    parameters: RtpH264DeInterleavingParameters,
    previous: Option<(u16, i64)>,
    pdon: Option<u16>,
    by_don: BTreeMap<u16, VecDeque<Buffered>>,
    absolute: BTreeMap<i64, usize>,
    bytes: u64,
    count: usize,
    vcl: u64,
}

#[derive(Debug)]
struct Buffered {
    abs: i64,
    bytes: u64,
    vcl: u64,
    item: RtpH264BufferItem,
}

impl DeInterleavingBuffer {
    const MAX_ITEMS: usize = 8192;
    #[cfg(test)]
    pub(super) fn last_delivered(&self) -> Option<u16> {
        self.pdon
    }

    pub fn new(parameters: RtpH264DeInterleavingParameters) -> Self {
        Self {
            parameters,
            previous: None,
            pdon: None,
            by_don: BTreeMap::new(),
            absolute: BTreeMap::new(),
            bytes: 0,
            count: 0,
            vcl: 0,
        }
    }

    /// Equal DONs have distance 65536, following all distinct DONs.
    fn successor(&self, after: u16) -> Option<u16> {
        self.by_don
            .range((Excluded(after), Unbounded))
            .next()
            .or_else(|| self.by_don.first_key_value())
            .map(|(&don, _)| don)
    }

    fn first_pending(&self) -> Option<u16> {
        match self.pdon {
            Some(last) => self.successor(last),
            // RFC 6184 §5.5 permits any initial DON. Before the first
            // delivery, anchor the window at its smallest unwrapped DON.
            // Treating zero as already delivered puts DON 1 ahead of DON 0
            // and can release a STAP-B marker before the first slice.
            None => self.absolute.first_key_value().map(|(&abs, _)| abs as u16),
        }
    }

    fn next_ready(&self) -> Option<u16> {
        let first = self.first_pending()?;
        if self.vcl > self.parameters.sprop_interleaving_depth.unwrap_or(0) {
            return Some(first);
        }
        let limit = self.parameters.sprop_max_don_diff?;
        let (&greatest, _) = self.absolute.last_key_value()?;
        let n = greatest as u16;
        let eligible = |&m: &u16| don_diff(m, n) > 0 && don_diff(m, n) as u64 > limit;
        if eligible(&first) {
            return Some(first);
        }
        // The remaining eligible DONs form one circular interval ending just
        // before n - limit. §5.5 assigns the exact half-cycle tie by raw DON.
        let half = 1_u16 << 15;
        let start = n.wrapping_sub(half).wrapping_add(u16::from(n >= half));
        self.successor(start.wrapping_sub(1)).filter(eligible)
    }

    /// An ordered EOF closes the reordering window, including any
    /// non-VCL suffix which carries the marker of an earlier picture.
    pub(super) fn finish(&mut self) -> Vec<RtpH264BufferItem> {
        let mut tail = Vec::with_capacity(self.count);
        while let Some(don) = self.first_pending() {
            tail.push(self.remove(don));
        }
        self.previous = None;
        self.pdon = None;
        tail
    }

    fn remove(&mut self, don: u16) -> RtpH264BufferItem {
        let entries = self.by_don.get_mut(&don).expect("indexed DON");
        let entry = entries.pop_front().expect("non-empty DON queue");
        if entries.is_empty() {
            self.by_don.remove(&don);
        }
        let count = self
            .absolute
            .get_mut(&entry.abs)
            .expect("indexed absolute DON");
        *count -= 1;
        if *count == 0 {
            self.absolute.remove(&entry.abs);
        }
        self.count -= 1;
        self.bytes -= entry.bytes;
        self.vcl -= entry.vcl;
        entry.item
    }
}

impl GenericSequencer for DeInterleavingBuffer {
    type In = RtpH264BufferItem;
    type Out = RtpH264BufferItem;
    type Error = RtpError;

    fn enqueue(&mut self, item: Self::In) -> Result<(), Self::Error> {
        let don = item
            .decode_order_number
            .ok_or(RtpError::MissingDecodeOrderNumber)?;
        let limit = self
            .parameters
            .sprop_deint_buf_req
            .unwrap_or(u64::MAX)
            .min(crate::packet::sequencer::ReassemblyBudget::MAX_BYTES as u64);
        let bytes = item.nal_units.iter().fold(0u64, |total, nal| {
            total.saturating_add(nal.encoded_len() as u64)
        });
        if self.count >= Self::MAX_ITEMS || self.bytes.saturating_add(bytes) > limit {
            return Err(RtpError::ReorderCapacity);
        }
        let vcl = item
            .nal_units
            .iter()
            .filter(|nal| nal.header.nal_unit_type.is_vcl())
            .count() as u64;
        let abs = self
            .previous
            .map_or(i64::from(don), |(last, abs)| abs + don_diff(last, don));
        self.previous = Some((don, abs));
        self.by_don.entry(don).or_default().push_back(Buffered {
            abs,
            bytes,
            vcl,
            item,
        });
        *self.absolute.entry(abs).or_default() += 1;
        self.count += 1;
        self.bytes += bytes;
        self.vcl += vcl;
        Ok(())
    }

    fn try_dump(&mut self) -> Vec<Self::Out> {
        // Expiry of sprop-init-buf-time only ends initial buffering. It cannot
        // authorize a removal on its own: both removal conditions (§7.2.2)
        // already end initial buffering. No wall clock is needed here.
        let mut result = Vec::new();
        while let Some(don) = self.next_ready() {
            result.push(self.remove(don));
        }
        if let Some(last) = result.last() {
            self.pdon = last.decode_order_number;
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
            )
        };
        assert!(buffer.enqueue(item(None)).is_err());
        buffer.enqueue(item(Some(0))).unwrap();
        buffer.enqueue(item(Some(u16::MAX))).unwrap();
        assert_eq!(buffer.previous, Some((u16::MAX, -1)));
        assert!(matches!(
            buffer.enqueue(item(Some(1))),
            Err(RtpError::ReorderCapacity)
        ));
        assert_eq!(buffer.try_dump()[0].decode_order_number, Some(u16::MAX));
        assert_eq!(buffer.pdon, Some(u16::MAX));
        buffer.enqueue(item(Some(1))).unwrap();
        assert_eq!(buffer.previous, Some((1, 1)));
        assert_eq!(buffer.try_dump()[0].decode_order_number, Some(0));
        assert_eq!(buffer.bytes, 2);
    }

    fn item(don: u16, header: u8) -> RtpH264BufferItem {
        RtpH264BufferItem::new(
            vec![NalUnit::decode_exact(&[header, 0x80][..]).unwrap()],
            Default::default(),
            Some(don),
            None,
        )
    }

    #[test]
    fn max_difference_selects_only_old_dons_across_wrap_and_updates_pdon() {
        let mut buffer = DeInterleavingBuffer::new(RtpH264DeInterleavingParameters {
            sprop_interleaving_depth: Some(12),
            sprop_max_don_diff: Some(2),
            sprop_init_buf_time: Some(u64::MAX),
            ..Default::default()
        });
        for don in [0, 65534, 65535, 0, 1, 2] {
            buffer.enqueue(item(don, 0x61)).unwrap();
        }
        let ready = buffer.try_dump();
        assert_eq!(
            ready
                .iter()
                .map(|p| p.decode_order_number.unwrap())
                .collect::<Vec<_>>(),
            [65534, 65535]
        );
        assert_eq!(buffer.pdon, Some(65535));
        assert_eq!(buffer.count, 4);
        assert!(buffer.try_dump().is_empty());
        buffer.enqueue(item(3, 0x61)).unwrap();
        assert_eq!(buffer.try_dump().len(), 2);
        assert_eq!(buffer.pdon, Some(0));
        assert_eq!(buffer.bytes, 6);
    }

    #[test]
    fn only_vcl_units_count_toward_depth_and_equal_dons_stay_fifo() {
        let mut buffer = DeInterleavingBuffer::new(RtpH264DeInterleavingParameters {
            sprop_interleaving_depth: Some(1),
            ..Default::default()
        });
        for (don, header) in [(1, 0x09), (1, 0x61), (2, 0x09)] {
            buffer.enqueue(item(don, header)).unwrap();
        }
        assert!(buffer.try_dump().is_empty());
        buffer.enqueue(item(3, 0x61)).unwrap();
        let ready = buffer.try_dump();
        assert_eq!(ready.len(), 2);
        assert!(!ready[0].nal_units[0].header.nal_unit_type.is_vcl());
        assert!(ready[1].nal_units[0].header.nal_unit_type.is_vcl());
        assert_eq!(buffer.vcl, 1);
    }
}
