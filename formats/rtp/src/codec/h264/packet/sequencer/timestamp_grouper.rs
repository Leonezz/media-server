use super::RtpH264BufferItem;

/// Access units finish on a marker. Complete NALs of a displaced unit can
/// still supply parameters, but its slices may never enter the decoder.
#[derive(Default)]
pub(super) struct TimestampGrouper {
    buffer: Option<RtpH264BufferItem>,
}

#[derive(Default)]
pub(super) struct Grouped {
    pub incomplete: Option<RtpH264BufferItem>,
    pub complete: Option<RtpH264BufferItem>,
}

impl TimestampGrouper {
    pub(super) fn enqueue(&mut self, packet: RtpH264BufferItem) -> Grouped {
        let mut out = Grouped::default();
        let marker = packet.rtp_header.marker;
        // A DON identifies one NAL, not an access unit. For MTAP the
        // per-NAL timestamp includes its offset from the packet timestamp.
        let timestamp = |item: &RtpH264BufferItem| {
            item.rtp_header
                .timestamp
                .wrapping_add(item.timestamp_offset.unwrap_or(0))
        };
        match self.buffer.take() {
            Some(mut head)
                if head.rtp_header.ssrc == packet.rtp_header.ssrc
                    && timestamp(&head) == timestamp(&packet) =>
            {
                head.merge(packet);
                head.rtp_header.marker = marker;
                self.buffer = Some(head);
            }
            previous => {
                out.incomplete = previous.filter(|p| p.rtp_header.ssrc == packet.rtp_header.ssrc);
                self.buffer = Some(packet);
            }
        }
        if marker {
            out.complete = self.buffer.take();
        }
        out
    }
}

#[test]
fn lost_marker_does_not_delay_following_single_packet_frames() {
    let mut grouper = TimestampGrouper::default();
    let item = |timestamp, marker| {
        RtpH264BufferItem::new(
            vec![],
            crate::header::RtpHeaderBuilder::new(Default::default())
                .timestamp(timestamp)
                .marker(marker)
                .build(),
            None,
            None,
        )
    };
    assert!(grouper.enqueue(item(10, false)).complete.is_none());
    for ts in [20, 30] {
        let group = grouper.enqueue(item(ts, true));
        assert_eq!(
            group.incomplete.map(|p| p.rtp_header.timestamp),
            (ts == 20).then_some(10)
        );
        let complete = group.complete.unwrap();
        assert_eq!(complete.rtp_header.timestamp, ts);
        assert!(complete.rtp_header.marker);
    }
}
