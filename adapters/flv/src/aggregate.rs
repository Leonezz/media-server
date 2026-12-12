//! The FLV sub-tags in one RTMP Aggregate share a timestamp origin.

use flv_formats::{
    errors::FLVResult,
    tag::flv_tag_header::{FLVTagHeader, FLVTagType},
};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode};

/// Yield the type, rebased timestamp in milliseconds and body of each tag.
/// A malformed tag terminates the iterator after returning the first error.
/// The caller retains its normal per-stream decoder and any packet lineage.
pub fn aggregate_tags(
    timestamp_ms: u32,
    payload: Bytes,
) -> impl Iterator<Item = FLVResult<(FLVTagType, u32, Bytes)>> {
    let mut reader = ByteReader::from_bytes(payload);
    let mut offset = None;
    let mut failed = false;
    std::iter::from_fn(move || {
        if failed || !reader.has_remaining() {
            return None;
        }
        let tag = read_tag(&mut reader).map(|(header, body)| {
            let delta = *offset
                .get_or_insert_with(|| i64::from(timestamp_ms) - i64::from(header.timestamp));
            let timestamp = (i64::from(header.timestamp) + delta).clamp(0, i64::from(u32::MAX));
            (header.tag_type, timestamp as u32, body)
        });
        failed = tag.is_err();
        Some(tag)
    })
}

fn read_tag(reader: &mut ByteReader) -> FLVResult<(FLVTagHeader, Bytes)> {
    let header = FLVTagHeader::decode(reader)?;
    let body = reader.read_bytes(header.data_size as usize)?;
    reader.advance(4)?; // PreviousTagSize
    Ok((header, body))
}

#[cfg(test)]
mod tests {
    use tokio_util::bytes::BytesMut;
    use wire_codec::{ByteWriter, WireEncode};

    use super::*;

    fn aggregate() -> Bytes {
        let mut bytes = BytesMut::new();
        let mut writer = ByteWriter::new(&mut bytes);
        for timestamp in [50, 30, 70] {
            FLVTagHeader {
                tag_type: FLVTagType::Audio,
                data_size: 1,
                timestamp,
                filter_enabled: false,
            }
            .encode(&mut writer)
            .unwrap();
            writer.write_u8(0xaf);
            writer.write_u32_be(12);
        }
        bytes.freeze()
    }

    #[test]
    fn aggregate_timestamps_are_relative_to_the_first_sub_tag_and_saturate() {
        for (start, expected) in [
            (5, [5, 0, 25]),
            (u32::MAX, [u32::MAX, u32::MAX - 20, u32::MAX]),
        ] {
            let decoded: Vec<_> = aggregate_tags(start, aggregate())
                .map(|tag| {
                    let (kind, timestamp, payload) = tag.unwrap();
                    assert!(matches!(kind, FLVTagType::Audio));
                    assert_eq!(payload.as_ref(), &[0xaf]);
                    timestamp
                })
                .collect();
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn truncated_aggregate_preserves_complete_tags_then_stops_on_error() {
        let bytes = aggregate();
        for len in 1..16 {
            let mut tags = aggregate_tags(0, bytes.slice(..16 + len));
            assert!(tags.next().unwrap().is_ok());
            assert!(tags.next().unwrap().is_err());
            assert!(tags.next().is_none());
        }
    }
}
