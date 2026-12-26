//! The FLV sub-tags in one RTMP Aggregate share a timestamp origin.

use flv_formats::{
    errors::FLVResult,
    file::PreviousTagSize,
    tag::flv_tag_header::{FLVTagHeader, FLVTagType},
};
use tokio_util::bytes::Bytes;
use wire_codec::{ByteReader, WireDecode, WireDecodeWith};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::errors::{FlvAdapterError, FlvAdapterResult};

/// One RTMP media message or a normalized Aggregate sub-message. The
/// timestamp exposed to diagnostics always retains its unsigned wire value.
#[derive(Debug)]
pub struct RtmpTag {
    pub kind: FLVTagType,
    pub timestamp_ms: u32,
    pub payload: Bytes,
    pub(super) initial_reference_ms: Option<u64>,
}

impl RtmpTag {
    pub fn new(kind: FLVTagType, timestamp_ms: u32, payload: Bytes) -> Self {
        Self {
            kind,
            timestamp_ms,
            payload,
            initial_reference_ms: None,
        }
    }
}

// Only the first Aggregate on an unanchored stream needs header lookahead.
// An interleaved track can precede the outer timestamp across zero. Give
// the first sub-message one cycle of headroom without changing its low bits.
// Never commit this hint to the decoder before a timed tag actually succeeds.
pub(super) fn initial_reference(timestamp_ms: u32, payload: &Bytes) -> Option<u64> {
    let mut previous = timestamp_ms;
    let mut elapsed = i64::from(timestamp_ms);
    for tag in aggregate_tags(timestamp_ms, payload.clone()) {
        // The delivery pass reports the actual error after its valid prefix.
        let Ok((_, time, _)) = tag else { break };
        let delta = time.wrapping_sub(previous) as i32;
        if delta == i32::MIN {
            break;
        }
        elapsed += i64::from(delta);
        if elapsed < 0 {
            return Some((1u64 << 32) + u64::from(timestamp_ms));
        }
        previous = time;
    }
    None
}

/// Yield the type, rebased timestamp in milliseconds and body of each tag.
/// A malformed or filtered tag terminates the iterator after the complete prefix.
/// The output body has no filter header, so a filtered tag cannot be forwarded.
/// The caller retains its normal per-stream decoder and any packet lineage.
pub(super) fn aggregate_tags(
    timestamp_ms: u32,
    payload: Bytes,
) -> impl Iterator<Item = FlvAdapterResult<(FLVTagType, u32, Bytes)>> + use<> {
    let payload_bytes = payload.len();
    let mut reader = ByteReader::from_bytes(payload);
    let mut time_offset = None;
    let mut failed = false;
    std::iter::from_fn(move || {
        if failed || !reader.has_remaining() {
            return None;
        }
        let offset = payload_bytes - reader.remaining();
        let tag = read_tag(&mut reader)
            .ctx(FlvAdapterError::DecodeAggregateTag, |error| {
                frame!("flv.aggregate_tag", offset).with_reason(error.diagnostic())
            })
            .and_then(|(header, body)| {
                if header.filter_enabled {
                    return Err(FlvAdapterError::FilteredAggregateTag {
                        tag_type: header.tag_type,
                        offset,
                    });
                }
                // RTMP §7.1.6 normalizes every sub-message to the outer
                // clock. Both sets of timestamps are 32-bit serial numbers.
                let delta =
                    *time_offset.get_or_insert_with(|| timestamp_ms.wrapping_sub(header.timestamp));
                let timestamp = header.timestamp.wrapping_add(delta);
                Ok((header.tag_type, timestamp, body))
            });
        failed = tag.is_err();
        Some(tag)
    })
}

fn read_tag(reader: &mut ByteReader) -> FLVResult<(FLVTagHeader, Bytes)> {
    let header = FLVTagHeader::decode(reader)?;
    let body = reader.read_bytes(header.data_size as usize)?;
    // RTMP §7.1.6 uses the same back-pointer as an FLV file, without a preamble.
    PreviousTagSize::decode_with(reader, FLVTagHeader::LEN as u32 + header.data_size)?;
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
    fn aggregate_timestamps_are_relative_to_the_first_sub_tag_and_wrap() {
        for (start, expected) in [
            (5, [5, 5u32.wrapping_sub(20), 25]),
            (u32::MAX, [u32::MAX, u32::MAX - 20, 19]),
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
    fn filtered_sub_tag_stops_before_exposing_its_body_or_any_following_tag() {
        let mut bytes = aggregate().to_vec();
        bytes[16] |= 0x20;
        let mut tags = aggregate_tags(100, bytes.into());
        assert_eq!(tags.next().unwrap().unwrap().1, 100);
        let error = tags.next().unwrap().unwrap_err();
        assert!(matches!(
            error,
            FlvAdapterError::FilteredAggregateTag {
                tag_type: FLVTagType::Audio,
                offset: 16,
            }
        ));
        assert_eq!(
            error.diagnostic().unwrap().code(),
            "flv.filtered_aggregate_tag"
        );
        assert!(tags.next().is_none());
    }

    #[test]
    fn a_wrong_back_pointer_commits_only_the_valid_aggregate_prefix() {
        let mut bytes = aggregate().to_vec();
        bytes[31] = 1;
        let mut tags = aggregate_tags(100, bytes.into());
        assert_eq!(tags.next().unwrap().unwrap().1, 100);
        let error = tags.next().unwrap().unwrap_err();
        assert!(matches!(
            yams_diagnostics::find_source::<flv_formats::errors::FLVError>(&error),
            Some(flv_formats::errors::FLVError::InvalidPreviousTagSize {
                expected: 12,
                actual: 1
            })
        ));
        assert!(tags.next().is_none());
    }

    #[test]
    fn truncated_aggregate_preserves_complete_tags_then_stops_on_error() {
        let bytes = aggregate();
        for len in 1..16 {
            let mut tags = aggregate_tags(0, bytes.slice(..16 + len));
            assert!(tags.next().unwrap().is_ok());
            let error = tags.next().unwrap().unwrap_err();
            assert!(matches!(
                yams_diagnostics::find_source::<wire_codec::WireCodecError>(&error),
                Some(wire_codec::WireCodecError::UnexpectedEof { .. })
            ));
            let report = yams_diagnostics::DiagnosticReport::capture(&error);
            assert_eq!(report.code(), "wire.unexpected_eof");
            assert!(report.to_string().contains("offset=16"));
            assert!(tags.next().is_none());
        }
    }
}
