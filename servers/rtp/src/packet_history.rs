use rtp_formats::packet::RtpTrivialPacket;

/// Fixed-capacity ring buffer storing recently sent RTP packets for NACK retransmission.
#[derive(Debug)]
pub struct PacketHistory {
    slots: Vec<Option<(u16, RtpTrivialPacket)>>,
    capacity: usize,
    buffered: usize,
}

impl PacketHistory {
    pub fn new(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            slots: vec![None; capacity],
            capacity,
            buffered: 0,
        }
    }

    pub fn record(&mut self, packet: RtpTrivialPacket) {
        let seq = packet.header.sequence_number;
        let idx = (seq as usize) % self.capacity;
        if self.slots[idx].is_none() {
            self.buffered += 1;
        }
        self.slots[idx] = Some((seq, packet));
    }

    #[inline]
    pub fn buffered_count(&self) -> usize {
        self.buffered
    }

    pub fn get(&self, seq: u16) -> Option<&RtpTrivialPacket> {
        let idx = (seq as usize) % self.capacity;
        self.slots[idx]
            .as_ref()
            .and_then(|(stored_seq, pkt)| (*stored_seq == seq).then_some(pkt))
    }

    pub fn get_many(&self, seqs: &[u16]) -> Vec<RtpTrivialPacket> {
        seqs.iter()
            .filter_map(|&seq| self.get(seq).cloned())
            .collect()
    }

    pub fn clear(&mut self) {
        for slot in &mut self.slots {
            *slot = None;
        }
        self.buffered = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp_formats::header::RtpHeaderBuilder;
    use tokio_util::bytes::Bytes;

    fn make_pkt(seq: u16) -> RtpTrivialPacket {
        let hdr = RtpHeaderBuilder::new(Default::default())
            .sequence_number(seq)
            .build();
        RtpTrivialPacket::new(hdr, Bytes::from_static(&[1, 2, 3]))
    }

    #[test]
    fn test_packet_history_record_and_wrap() {
        let mut hist = PacketHistory::new(4);
        hist.record(make_pkt(10));
        hist.record(make_pkt(11));
        assert_eq!(hist.get(10).unwrap().header.sequence_number, 10);
        assert!(hist.get(12).is_none());

        // Overwrite slot for 10 with 14 (14 % 4 == 10 % 4)
        hist.record(make_pkt(14));
        assert!(hist.get(10).is_none());
        assert_eq!(hist.get(14).unwrap().header.sequence_number, 14);
        assert_eq!(hist.get_many(&[10, 11, 14]).len(), 2);
    }
}
