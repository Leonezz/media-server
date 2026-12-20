use crate::*;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::{build_demo_flv_bytes, http_flv_demo};

    #[test]
    fn captured_directions_and_split_length_are_reversible() {
        let bytes = build_demo_flv_bytes();
        let start = bytes
            .windows(8)
            .position(|p| p == [0, 0, 0, 64, 65, 154, 238, 255])
            .unwrap();
        let session = http_flv_demo(bytes.clone()).unwrap();
        let rx = session.wire_stream(WireDirection::Rx).unwrap();
        let tx = session.wire_stream(WireDirection::Tx).unwrap();
        assert_eq!(tx.slice(0..3).unwrap(), b"GET");
        assert_eq!(rx.slice(0..4).unwrap(), b"HTTP");
        assert!(
            session
                .wire_record_at(WireDirection::Tx, tx.len())
                .is_none()
        );
        assert!(
            session
                .wire_record_at(WireDirection::Rx, rx.len())
                .is_none()
        );
        let parts = session.wire_media_spans(start..start + 4);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].media, start..start + 2);
        assert_eq!(parts[1].media, start + 2..start + 4);
        assert!(parts[0].wire.end < parts[1].wire.start);
        assert!(session.wire_media_spans(0..13).is_empty());
        for part in parts {
            let (dir, record) = session.wire_record_span(part.record).unwrap();
            assert_eq!(dir, WireDirection::Rx);
            assert_eq!(
                rx.slice_bytes(part.wire.clone()).unwrap(),
                bytes.slice(part.media.clone())
            );
            let (id, local) = session.wire_record_at(dir, part.wire.start).unwrap();
            assert_eq!(id, part.record);
            assert_eq!(record.start + local, part.wire.start);
            assert!(session.transport_packet_at(id, local).is_some());
            assert!(session.transport_packet_at(id, 0).is_none());
        }
        assert!(!format!("{:?}", session.navigation()).contains("example.invalid"));
    }

    #[test]
    fn mismatched_packet_cannot_be_identified_by_a_coincidental_byte() {
        let mut session = http_flv_demo(build_demo_flv_bytes()).unwrap();
        let tag = session.packets[0].byte_range.clone();
        let mut data = session.source.as_slice().to_vec();
        data[tag.start + 1] ^= 1;
        session.source = ByteSource::from_bytes("rejected", data.into());
        assert!(
            session
                .wire_media_spans(tag.start..tag.start + 1)
                .is_empty()
        );
    }
}
