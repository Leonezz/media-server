//! IVF file syntax. Frame timestamps are presentation ticks. A record
//! carries no duration or independent decode timestamp.
use std::num::NonZeroU32;

use bytes::{Buf, Bytes};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, SyntaxValue, WireCodecError, WireCodecResult,
    WireDecode, WireEncode, WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

pub const IVF_HEADER_LEN: usize = 32;
pub const IVF_FRAME_HEADER_LEN: usize = 12;
/// AVM and SVT-AV2 experimental IVF streams.
pub const AV2_FOURCC: &[u8; 4] = b"AV02";

#[derive(Debug, thiserror::Error)]
pub enum IvfHeaderError {
    #[error("missing DKIF signature")]
    Signature,
    #[error("header_size {declared} is below the {IVF_HEADER_LEN}-byte minimum")]
    HeaderSize { declared: u16 },
    #[error("could not read IVF header fields")]
    Wire(#[from] WireCodecError),
}

impl Diagnostic for IvfHeaderError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Signature => reason!("ivf.signature", byte_offset = 0usize),
            Self::HeaderSize { declared } => reason!(
                "ivf.header_size",
                byte_offset = 6usize,
                declared = *declared,
                minimum = IVF_HEADER_LEN
            ),
            Self::Wire(error) => return error.diagnostic(),
        })
    }
}

/// The raw header can preserve an invalid time base. Only this checked
/// representation may be used for timestamp conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IvfTimeBase {
    pub numerator: NonZeroU32,
    pub denominator: NonZeroU32,
}

/// Little-endian IVF file header (32-byte standard prefix plus optional extension bytes).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "ivf_header",
    reference(spec = media_standards::LIBVPX_IVF, role = syntax)
)]
#[wire_transient(
    signature,
    doc = "4-byte ASCII magic signature identifying an IVF file.",
    note = "Must be the four ASCII bytes DKIF."
)]
#[wire_transient(
    header_size,
    unit = "bytes",
    doc = "16-bit little-endian total header byte length including any extension bytes.",
    note = "Must be at least 32 bytes; standard libvpx headers are 32 bytes."
)]
pub struct IvfHeader {
    /// 16-bit little-endian IVF format version (conventionally 0).
    #[wire(note = "Reference encoders write 0.")]
    pub version: u16,
    /// 4-byte ASCII codec FourCC identifying the elementary video stream (for example VP80, VP90, or AV01).
    pub fourcc: [u8; 4],
    /// 16-bit little-endian coded video frame width.
    #[wire(unit = "px")]
    pub width: u16,
    /// 16-bit little-endian coded video frame height.
    #[wire(unit = "px")]
    pub height: u16,
    /// 32-bit little-endian timebase denominator (ticks per second / frame-rate numerator).
    #[wire(note = "Must be nonzero to form a valid time base for timestamp conversion.")]
    pub timebase_denominator: u32,
    /// 32-bit little-endian timebase numerator (tick duration numerator / frame-rate denominator).
    #[wire(note = "Must be nonzero to form a valid time base for timestamp conversion.")]
    pub timebase_numerator: u32,
    /// 32-bit little-endian declared number of frames in the file (may be 0 when unknown).
    pub frame_count: u32,
    /// 32-bit little-endian unused header field, conventionally zero.
    pub reserved: u32,
    /// Optional trailing header bytes beyond the 32-byte base header when header_size exceeds 32.
    pub extension: Bytes,
}

impl IvfHeader {
    pub fn header_size(&self) -> usize {
        IVF_HEADER_LEN + self.extension.len()
    }

    pub fn time_base(&self) -> Option<IvfTimeBase> {
        Some(IvfTimeBase {
            numerator: NonZeroU32::new(self.timebase_numerator)?,
            denominator: NonZeroU32::new(self.timebase_denominator)?,
        })
    }
}

impl WireInspect for IvfHeader {
    type Error = IvfHeaderError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = Self::F;
        c.try_map_array(f.signature, |signature| {
            if signature == *b"DKIF" {
                Ok(signature)
            } else {
                Err(IvfHeaderError::Signature)
            }
        })?;
        c.annotate_field(f.signature, || (SyntaxValue::Text("DKIF".into()), None));
        let version = c.u16_le(f.version)?;
        let header_size = usize::from(c.try_map_u16_le(f.header_size, |declared| {
            if usize::from(declared) < IVF_HEADER_LEN {
                Err(IvfHeaderError::HeaderSize { declared })
            } else {
                Ok(declared)
            }
        })?);
        let fourcc = c.array::<4>(f.fourcc)?;
        if let Ok(name) = std::str::from_utf8(&fourcc) {
            c.annotate_field(f.fourcc, || {
                (SyntaxValue::Text(name.to_owned().into()), None)
            });
        }
        let width = c.u16_le(f.width)?;
        let height = c.u16_le(f.height)?;
        let timebase_denominator = c.u32_le(f.timebase_denominator)?;
        let timebase_numerator = c.u32_le(f.timebase_numerator)?;
        let frame_count = c.u32_le(f.frame_count)?;
        let reserved = c.u32_le(f.reserved)?;
        let extension = if header_size > IVF_HEADER_LEN {
            c.bytes(f.extension, header_size - IVF_HEADER_LEN)?
        } else {
            Bytes::new()
        };
        Ok(Self {
            version,
            frame_count,
            reserved,
            extension,
            fourcc,
            width,
            height,
            timebase_denominator,
            timebase_numerator,
        })
    }
}

impl WireDecode for IvfHeader {
    type Error = IvfHeaderError;
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for IvfHeader {
    type Error = IvfHeaderError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let len =
            u16::try_from(self.header_size()).map_err(|_| WireCodecError::LengthOverflow {
                value: self.header_size(),
                max: u16::MAX as usize,
            })?;
        w.write_slice(b"DKIF");
        w.write_u16_le(self.version);
        w.write_u16_le(len);
        w.write_slice(&self.fourcc);
        w.write_u16_le(self.width);
        w.write_u16_le(self.height);
        w.write_u32_le(self.timebase_denominator);
        w.write_u32_le(self.timebase_numerator);
        w.write_u32_le(self.frame_count);
        w.write_u32_le(self.reserved);
        w.write_slice(&self.extension);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.header_size()
    }
}

/// 12-byte little-endian IVF frame prefix declaring payload length and presentation timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(
    name = "ivf_frame_header",
    reference(spec = media_standards::LIBVPX_IVF, role = syntax)
)]
pub struct IvfFrameHeader {
    /// 32-bit little-endian byte length of the compressed frame payload following this 12-byte header.
    #[wire(unit = "bytes")]
    pub frame_size: u32,
    /// 64-bit little-endian presentation timestamp measured in file-header timebase ticks.
    #[wire(unit = "ticks")]
    pub timestamp: u64,
}

impl WireInspect for IvfFrameHeader {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> WireCodecResult<Self> {
        Ok(Self {
            frame_size: c.u32_le(Self::F.frame_size)?,
            timestamp: c.u64_le(Self::F.timestamp)?,
        })
    }
}

impl WireDecode for IvfFrameHeader {
    type Error = WireCodecError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> WireCodecResult<Self> {
        Self::decode_wire(r)
    }
}

/// IVF frame record consisting of a 12-byte frame header followed by raw compressed video bytes.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(
    name = "ivf_frame",
    reference(spec = media_standards::LIBVPX_IVF, role = syntax)
)]
pub struct IvfFrame {
    #[wire(skip)]
    pub timestamp: u64,
    /// Raw compressed video bitstream payload of length frame_size immediately following the 12-byte frame header.
    pub payload: Bytes,
}

impl WireInspect for IvfFrame {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> WireCodecResult<Self> {
        let header = IvfFrameHeader::decode_wire(c)?;
        let payload = c.bytes(Self::F.payload, header.frame_size as usize)?;
        Ok(Self {
            timestamp: header.timestamp,
            payload,
        })
    }
}

impl WireDecode for IvfFrame {
    type Error = WireCodecError;
    fn decode<B: Buf + Clone>(r: &mut ByteReader<B>) -> WireCodecResult<Self> {
        Self::decode_wire(r)
    }
}

impl WireEncode for IvfFrame {
    type Error = WireCodecError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> WireCodecResult<()> {
        let size =
            u32::try_from(self.payload.len()).map_err(|_| WireCodecError::LengthOverflow {
                value: self.payload.len(),
                max: u32::MAX as usize,
            })?;
        w.write_u32_le(size);
        w.write_u64_le(self.timestamp);
        w.write_slice(&self.payload);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        IVF_FRAME_HEADER_LEN + self.payload.len()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use bytes::BytesMut;
    use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxTree};

    const HEADER: &[u8] = &[
        68, 75, 73, 70, 0, 0, 34, 0, 86, 80, 57, 48, 0, 1, 144, 0, 48, 117, 0, 0, 233, 3, 0, 0, 1,
        0, 0, 0, 3, 2, 1, 0, 170, 187,
    ];
    const FRAME: &[u8] = &[3, 0, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1, 10, 11, 12];

    fn coverage(tree: &SyntaxTree, len: usize) {
        let mut end = 0;
        for field in tree.nodes.iter().skip(1) {
            let range = field.span.byte_range();
            assert_eq!(range.start, end);
            assert_eq!(field.status, NodeStatus::Ok);
            assert_eq!(tree.find_by_path(field.name()).unwrap().id, field.id);
            for byte in range.clone() {
                assert_eq!(
                    tree.node_at_bit(BitPos::from_byte(byte)),
                    BitHit::Node(field.id)
                );
            }
            end = range.end;
        }
        assert_eq!(end, len);
    }

    #[test]
    fn header_extension_and_timestamp_preserve_exact_bytes_and_fields() {
        let header = IvfHeader::inspect_slice(HEADER);
        let parsed = header.parsed.unwrap();
        assert_eq!(parsed, IvfHeader::decode_exact(HEADER).unwrap());
        assert_eq!(parsed.header_size(), 34);
        assert_eq!(parsed.fourcc, *b"VP90");
        assert_eq!(parsed.reserved, 0x010203);
        assert_eq!(parsed.time_base().unwrap().numerator.get(), 1001);
        assert_eq!(parsed.time_base().unwrap().denominator.get(), 30000);
        assert_eq!(parsed.encode_to_bytes().unwrap(), HEADER);
        coverage(&header.tree, HEADER.len());
        let ext = header.tree.find_by_path("extension").unwrap();
        assert_eq!(ext.span.byte_range(), 32..34);
        assert_eq!(parsed.extension, &HEADER[ext.span.byte_range()]);

        let report = IvfFrame::inspect_slice(FRAME);
        let frame = report.parsed.unwrap();
        assert_eq!(frame.timestamp, 0x0102030405060708);
        assert_eq!(frame.payload, &FRAME[12..]);
        assert_eq!(frame, IvfFrame::decode_exact(FRAME).unwrap());
        assert_eq!(frame.encode_to_bytes().unwrap(), FRAME);
        coverage(&report.tree, FRAME.len());
        let ticks = report.tree.find_by_path("timestamp").unwrap();
        assert_eq!(ticks.value, SyntaxValue::UInt(frame.timestamp));
        assert_eq!(ticks.span.byte_range(), 4..12);
    }

    fn split_at(input: &[u8], split: usize) -> VecDeque<u8> {
        let mut buf = VecDeque::with_capacity(input.len());
        buf.resize(input.len() - split, 0);
        buf.extend(&input[..split]);
        buf.drain(..input.len() - split);
        buf.extend(&input[split..]);
        buf
    }

    #[test]
    fn every_cut_and_split_retains_committed_prefix_and_attempted_field() {
        for cut in 0..=HEADER.len() {
            let bytes = &HEADER[..cut];
            let (report, rest) = IvfHeader::inspect_prefix(Bytes::from_static(bytes));
            for split in 0..=cut {
                let mut r = ByteReader::new(split_at(bytes, split));
                match (IvfHeader::decode(&mut r), &report.parsed) {
                    (Ok(a), Ok(b)) => assert_eq!(&a, b),
                    (
                        Err(IvfHeaderError::Wire(WireCodecError::UnexpectedEof { .. })),
                        Err(IvfHeaderError::Wire(WireCodecError::UnexpectedEof { .. })),
                    ) => {
                        let last = report.tree.nodes.last().unwrap();
                        assert_eq!(last.status, NodeStatus::Truncated);
                        assert_eq!(last.span.byte_range(), cut - rest.len()..cut);
                    }
                    pair => panic!("cut {cut}, split {split}: {pair:?}"),
                }
                assert_eq!(r.remaining(), rest.len());
                assert_eq!(rest, &bytes[cut - rest.len()..]);
            }
        }
        for cut in 0..=FRAME.len() {
            let bytes = &FRAME[..cut];
            let (report, rest) = IvfFrame::inspect_prefix(Bytes::from_static(bytes));
            for split in 0..=cut {
                let mut r = ByteReader::new(split_at(bytes, split));
                match (IvfFrame::decode(&mut r), &report.parsed) {
                    (Ok(a), Ok(b)) => assert_eq!(&a, b),
                    (
                        Err(WireCodecError::UnexpectedEof { .. }),
                        Err(WireCodecError::UnexpectedEof { .. }),
                    ) => {
                        let field = match cut {
                            0..4 => "frame_size",
                            4..12 => "timestamp",
                            _ => "payload",
                        };
                        let last = report.tree.find_by_path(field).unwrap();
                        assert_eq!(last.status, NodeStatus::Truncated);
                        assert_eq!(last.span.byte_range(), cut - rest.len()..cut);
                    }
                    pair => panic!("cut {cut}, split {split}: {pair:?}"),
                }
                assert_eq!(r.remaining(), rest.len());
                assert_eq!(rest, &bytes[cut - rest.len()..]);
            }
        }
    }

    #[test]
    fn invalid_headers_and_oversized_extensions_do_not_commit_a_record() {
        let mut invalid = HEADER.to_vec();
        invalid[6] = 31;
        let (report, rest) = IvfHeader::inspect_prefix(invalid.into());
        assert!(matches!(
            report.parsed,
            Err(IvfHeaderError::HeaderSize { declared: 31 })
        ));
        assert_eq!(rest, &HEADER[8..]);
        assert_eq!(
            report.tree.find_by_path("header_size").unwrap().status,
            NodeStatus::Invalid
        );

        let mut parsed = IvfHeader::decode_exact(HEADER).unwrap();
        parsed.timebase_denominator = 0;
        assert_eq!(parsed.time_base(), None);
        parsed.extension = Bytes::from(vec![0; 65536 - IVF_HEADER_LEN]);
        let mut bytes = BytesMut::from(&b"prefix"[..]);
        assert!(matches!(
            parsed.encode(&mut ByteWriter::new(&mut bytes)),
            Err(IvfHeaderError::Wire(WireCodecError::LengthOverflow { .. }))
        ));
        assert_eq!(bytes, &b"prefix"[..]);

        let concatenated = [FRAME, FRAME].concat();
        let (first, rest) = IvfFrame::decode_prefix(concatenated.as_slice()).unwrap();
        assert_eq!(first.encode_to_bytes().unwrap(), FRAME);
        assert_eq!(rest, FRAME);
        assert!(matches!(
            IvfFrame::inspect_slice(&concatenated).parsed,
            Err(WireCodecError::TrailingBytes(15))
        ));
    }

    #[test]
    fn semantics_cite_libvpx_reference_for_header_and_frame_fields() {
        use wire_codec::RefRole;

        let header = IvfHeader::inspect_slice(HEADER);
        assert!(header.is_ok(), "{}", header.tree);
        for (path, range, unit) in [
            ("signature", 0..4, None),
            ("header_size", 6..8, Some("bytes")),
            ("fourcc", 8..12, None),
            ("width", 12..14, Some("px")),
            ("height", 14..16, Some("px")),
            ("timebase_denominator", 16..20, None),
            ("extension", 32..34, None),
        ] {
            let node = header.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.desc.unit, unit);
            assert_eq!(
                header.tree.node_at_bit(BitPos::from_byte(range.start)),
                BitHit::Node(node.id)
            );
            assert_eq!(
                node.semantics()
                    .refs()
                    .map(|r| (r.spec, r.clause, r.role))
                    .collect::<Vec<_>>(),
                vec![(&media_standards::LIBVPX_IVF, None, RefRole::Syntax)]
            );
        }

        let frame = IvfFrame::inspect_slice(FRAME);
        assert!(frame.is_ok(), "{}", frame.tree);
        for (path, range, unit) in [
            ("frame_size", 0..4, Some("bytes")),
            ("timestamp", 4..12, Some("ticks")),
            ("payload", 12..15, None),
        ] {
            let node = frame.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), range);
            assert_eq!(node.desc.unit, unit);
            assert_eq!(
                frame.tree.node_at_bit(BitPos::from_byte(range.start)),
                BitHit::Node(node.id)
            );
            assert_eq!(
                node.semantics()
                    .refs()
                    .map(|r| (r.spec, r.clause, r.role))
                    .collect::<Vec<_>>(),
                vec![(&media_standards::LIBVPX_IVF, None, RefRole::Syntax)]
            );
        }
    }
}
