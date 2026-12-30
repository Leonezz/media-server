//! FLV file framing (Annex E.2–E.4). A standalone tag never includes its
//! back-pointer. File readers can keep a complete tag even if its pointer
//! is damaged, while streaming readers can wait for the entire record.

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, StructSchema, WireDecode, WireDecodeWith, WireInspect, WireInspectWith,
    WireSchema,
};

use crate::{
    errors::{FLVError, FLVResult},
    header::FLVHeader,
    tag::flv_tag_header::{FLVTagHeader, TagPrefix},
};

/// A fixed FLV header followed by the initial zero back-pointer.
pub const MIN_PREAMBLE_LEN: usize = FLVHeader::LEN + PreviousTagSize::LEN;

/// File header up to DataOffset, including any extension bytes.
#[derive(Debug, WireSchema)]
#[wire(name = "flv_header", id = "flv_file_header", spec = media_standards::FLV_10_1, syntax = "Annex E.2")]
pub struct FileHeader {
    #[wire(skip)]
    pub header: FLVHeader,
    /// Additional header bytes between the fixed nine-byte header and DataOffset.
    #[wire(domain = Opaque)]
    pub extension: Bytes,
}

impl WireInspect for FileHeader {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> FLVResult<Self> {
        let header = FLVHeader::decode_wire(c)?;
        let len = header.data_offset() as usize - FLVHeader::LEN;
        let extension = if len == 0 {
            Bytes::new()
        } else {
            c.bytes(Self::F.extension, len)?
        };
        Ok(Self { header, extension })
    }
}

impl WireDecode for FileHeader {
    type Error = FLVError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> FLVResult<Self> {
        Self::decode_wire(reader)
    }
}

/// Back-pointer after the file header or an individual tag.
#[derive(Debug, WireSchema)]
#[wire(name = "flv", spec = media_standards::FLV_10_1, syntax = "Annex E.3")]
pub struct PreviousTagSize {
    /// Byte length of the preceding tag including its header, or zero immediately after the file header.
    #[wire(domain = Numeric, unit = "bytes")]
    pub previous_tag_size: u32,
}

impl PreviousTagSize {
    pub const LEN: usize = size_of::<u32>();
}

impl WireInspectWith<u32> for PreviousTagSize {
    type Error = FLVError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, expected: u32) -> FLVResult<Self> {
        let previous_tag_size = c.try_map_u32_be(Self::F.previous_tag_size, |actual| {
            if actual != expected {
                return Err(FLVError::InvalidPreviousTagSize { expected, actual });
            }
            Ok(actual)
        })?;
        Ok(Self { previous_tag_size })
    }
}

impl WireDecodeWith<u32> for PreviousTagSize {
    type Error = FLVError;
    fn decode_with<B: Buf + Clone>(reader: &mut ByteReader<B>, expected: u32) -> FLVResult<Self> {
        Self::decode_wire_with(reader, expected)
    }
}

/// Status of a record whose fixed header has already been decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordEnd {
    /// The file header extension or the tag body is still incomplete.
    IncompleteContent,
    /// The content is complete. Only the back-pointer is short.
    IncompletePointer {
        available: usize,
    },
    Mismatch {
        expected: u32,
        actual: u32,
    },
    Complete,
}

#[derive(Debug)]
pub struct Record<H> {
    pub prefix: H,
    /// Declared length of the file header or tag, excluding its back-pointer.
    pub content_len: usize,
    pub end: RecordEnd,
}

impl<H> Record<H> {
    /// Required bytes including the back-pointer, even for a partial record.
    pub fn wire_len(&self) -> usize {
        self.content_len + PreviousTagSize::LEN
    }

    fn read(bytes: &[u8], prefix: H, content_len: usize, expected: u32) -> FLVResult<Self> {
        let end = match bytes.get(content_len..) {
            None => RecordEnd::IncompleteContent,
            Some(tail) if tail.len() < PreviousTagSize::LEN => RecordEnd::IncompletePointer {
                available: tail.len(),
            },
            Some(tail) => match PreviousTagSize::decode_with_prefix(tail, expected) {
                Ok(_) => RecordEnd::Complete,
                Err(FLVError::InvalidPreviousTagSize { expected, actual }) => {
                    RecordEnd::Mismatch { expected, actual }
                }
                Err(err) => return Err(err),
            },
        };
        Ok(Self {
            prefix,
            content_len,
            end,
        })
    }
}

/// Returns None until the fixed header is available. The caller can enforce
/// its DataOffset limit before waiting for any extension bytes.
pub fn preamble(bytes: &[u8]) -> FLVResult<Option<Record<FLVHeader>>> {
    let Some(fixed) = bytes.get(..FLVHeader::LEN) else {
        return Ok(None);
    };
    let header = FLVHeader::decode_exact(fixed)?;
    Record::read(bytes, header, header.data_offset() as usize, 0).map(Some)
}

/// An empty slice at a tag boundary is clean EOF. A nonempty slice returning
/// None is a partial tag header. The declared UI24 size bounds the content.
pub fn tag(bytes: &[u8]) -> FLVResult<Option<Record<TagPrefix>>> {
    let Some(prefix) = FLVTagHeader::peek(bytes)? else {
        return Ok(None);
    };
    let len = prefix.tag_len();
    Record::read(bytes, prefix, len as usize, len).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, ValueDomain, WireEncode, WireFrame};

    const HEADER: &[u8] = b"FLV\x01\x01\0\0\0\x0bXY\0\0\0\0";
    const RECORD: &[u8] = b"\x09\0\0\x05\0\0\x16\0\0\0\0\x17\x02\0\0\0\0\0\0\x10";

    #[test]
    fn version_table_leaves_unknown_and_incomplete_headers_unlabelled() {
        for (version, label) in [(0, None), (1, Some("FLV1")), (2, None)] {
            let mut raw = *b"FLV\x01\x04\0\0\0\x09";
            raw[3] = version;
            let report = FLVHeader::inspect_slice(&raw);
            let header = report.parsed.unwrap();
            assert_eq!(header, FLVHeader::decode_exact(&raw[..]).unwrap());
            assert_eq!(header.version(), version);
            assert_eq!(header.encode_to_vec().unwrap(), raw);
            let node = report.tree.find_by_path("flv_version").unwrap();
            assert_eq!(node.value, SyntaxValue::UInt(version.into()));
            assert_eq!(node.span.byte_range(), 3..4);
            assert_eq!(node.value_info().map(|info| info.label), label);
            for (path, domain) in [
                ("flv_marker", ValueDomain::Fixed),
                (
                    "type_flags.type_flags_reserved_5bits",
                    ValueDomain::Reserved,
                ),
                ("type_flags.has_audio", ValueDomain::Flag),
                ("type_flags.has_video", ValueDomain::Flag),
                ("data_offset", ValueDomain::Numeric),
            ] {
                let field = report.tree.find_by_path(path).unwrap();
                assert_eq!(field.desc.semantics.domain, Some(domain));
            }
        }
        let report = FLVHeader::inspect_slice(b"FLV");
        assert!(report.parsed.is_err());
        let missing = report.tree.find_by_path("flv_version").unwrap();
        assert_eq!(missing.status, NodeStatus::Truncated);
        assert!(missing.value_info().is_none());
    }

    #[test]
    fn every_split_preserves_the_declared_boundary_and_standalone_tag_length() {
        for (data, fixed, content) in [(HEADER, 9, 11), (RECORD, 11, 16)] {
            let bytes = [data, b"suffix"].concat();
            for n in 0..=bytes.len() {
                let prefix = &bytes[..n];
                let state = if fixed == 9 {
                    preamble(prefix).unwrap().map(|r| (r.wire_len(), r.end))
                } else {
                    assert_eq!(
                        crate::tag::FLVTag::peek_frame_len(prefix).unwrap(),
                        (n >= fixed).then_some(content)
                    );
                    tag(prefix).unwrap().map(|r| (r.wire_len(), r.end))
                };
                let expected = match n {
                    n if n < fixed => None,
                    n if n < content => Some(RecordEnd::IncompleteContent),
                    n if n < data.len() => Some(RecordEnd::IncompletePointer {
                        available: n - content,
                    }),
                    _ => Some(RecordEnd::Complete),
                };
                assert_eq!(state, expected.map(|end| (data.len(), end)), "prefix {n}");
            }
        }
        let mut tapped = RECORD.to_vec();
        tapped[8..11].copy_from_slice(&[0x12, 0x34, 0x56]);
        let observed = tag(&tapped).unwrap().unwrap();
        assert_eq!(observed.prefix.stream_id, 0x123456);
        assert_eq!(observed.end, RecordEnd::Complete);
        let mut bad = RECORD.to_vec();
        bad[19] = 1;
        assert_eq!(
            tag(&bad).unwrap().unwrap().end,
            RecordEnd::Mismatch {
                expected: 16,
                actual: 1
            }
        );
        assert_eq!(
            crate::tag::FLVTag::decode_prefix(RECORD).unwrap().1,
            &RECORD[16..]
        );
    }

    #[test]
    fn header_extension_and_pointer_have_the_same_plain_and_inspected_boundaries() {
        let bytes = Bytes::from_static(HEADER);
        let (header, tail) = FileHeader::decode_prefix(bytes.clone()).unwrap();
        let (report, rest) = FileHeader::inspect_prefix(bytes.clone());
        assert_eq!(header.header, report.parsed.unwrap().header);
        assert_eq!(header.extension.as_ref(), b"XY");
        assert_eq!(header.extension.as_ptr(), bytes[9..].as_ptr());
        assert_eq!(rest, tail);
        assert_eq!(rest, bytes.slice(11..));
        let extension = report.tree.find_by_path("extension").unwrap();
        assert_eq!(extension.span.byte_range(), 9..11);
        assert!(extension.is_opaque());
        assert!(
            matches!(report.tree.node_at_bit(BitPos::from_byte(10)), BitHit::Node(id) if id == extension.id)
        );
        for n in 0..11 {
            let prefix = bytes.slice(..n);
            let plain = FileHeader::decode_exact(prefix.clone()).unwrap_err();
            let traced = FileHeader::inspect_bytes(prefix);
            assert_eq!(plain.to_string(), traced.parsed.unwrap_err().to_string());
        }
        let mut invalid = HEADER.to_vec();
        invalid[8] = 8;
        assert!(matches!(
            preamble(&invalid),
            Err(FLVError::InvalidDataOffset(8))
        ));
        let report = FileHeader::inspect_bytes(invalid.into());
        assert_eq!(
            report.tree.find_by_path("data_offset").unwrap().status,
            NodeStatus::Invalid
        );
        let mut segmented = std::collections::VecDeque::from([0u8; 4]);
        segmented.drain(..2);
        segmented.extend(&tail[2..]);
        assert_eq!(segmented.as_slices().0.len(), 2);
        assert_eq!(
            PreviousTagSize::decode_with_exact(segmented, 0)
                .unwrap()
                .previous_tag_size,
            0
        );
        for n in 0..=4 {
            let prefix = tail.slice(..n);
            let plain = PreviousTagSize::decode_with_exact(prefix.clone(), 16).unwrap_err();
            let traced = PreviousTagSize::inspect_bytes_with(prefix, 16);
            assert_eq!(plain.to_string(), traced.parsed.unwrap_err().to_string());
            let node = traced.tree.find_by_path("previous_tag_size").unwrap();
            assert_eq!(node.span.byte_range(), 0..n);
            if n == 4 {
                assert_eq!(node.value, SyntaxValue::UInt(0));
                assert_eq!(node.status, NodeStatus::Invalid);
            } else {
                assert_eq!(node.status, NodeStatus::Truncated);
            }
        }
    }
}
